//! The encoder program: its command line, frames to its standard input and
//! its byte stream from its standard output (`docs/design/transcode.md`,
//! "The encoder program" and "Frames to the encoder").
//!
//! The program is an operator-provided `x264` or `ffmpeg` with libx264
//! ([`EncoderProgram`], found by [`find_encoder`]). It gets raw planes on
//! standard input and writes an H.264 Annex B byte stream on standard
//! output; nothing else of CoreAV's reaches it. [`Encoder`] runs it,
//! through the sandbox launcher ([`ExecLauncher`]) when one is given, with
//! these threads:
//!
//! - a writer, which writes the frames [`Encoder::send_frame`] queued (at
//!   most [`QUEUED_FRAMES`]; with FFmpeg and the frames' times, the first
//!   frame is held until the second or the end of the input, which decide
//!   the stream's header) to its standard input;
//! - a reader, which hands every byte of its standard output to the
//!   [`Sink`], so the encoder never blocks on a full output pipe;
//! - a standard-error reader, which keeps the last [`KEPT_STDERR`] bytes
//!   for an error message and discards the rest;
//! - a keeper, which owns the process and kills its process group at its
//!   [`Limit`], on an error, or when the encoder is dropped.
//!
//! Every wait of the caller ends at the limit. A sink that refuses
//! bytes ends the encode with its error and kills the encoder.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use coreav_decode::{Error, ErrorKind};
use coreav_frame::{Chroma, ColorInfo, Picture, PixelFormat, Pixels};
use coreav_worker::exec;
use coreav_worker::{ExecLauncher, HugePages, SandboxLimits};

use crate::progress::{Progress, TimeLimit};

/// The encoder program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncoderProgram {
    /// An `x264` command-line program.
    X264(PathBuf),
    /// An `ffmpeg` program built with libx264, run as `ffmpeg -c:v
    /// libx264`.
    Ffmpeg(PathBuf),
}

impl EncoderProgram {
    /// The program's path.
    pub fn path(&self) -> &Path {
        match self {
            Self::X264(path) | Self::Ffmpeg(path) => path,
        }
    }

    /// `x264` or `ffmpeg`, for messages and summaries.
    pub fn name(&self) -> &'static str {
        match self {
            Self::X264(_) => "x264",
            Self::Ffmpeg(_) => "ffmpeg",
        }
    }

    /// The program's arguments for `settings` ([`x264_args`] or
    /// [`ffmpeg_args`]).
    pub fn args(&self, settings: &EncoderSettings) -> Result<Vec<String>, Error> {
        match self {
            Self::X264(_) => x264_args(settings),
            Self::Ffmpeg(_) => ffmpeg_args(settings),
        }
    }

    /// Whether the program may use transparent huge pages on frames of
    /// `format`: not x264 on samples of more than 8 bits, whose conversion
    /// of its input stalls on them
    /// (`docs/measurements/transcode-x264-10bit.md`, "Huge pages").
    pub fn huge_pages(&self, format: PixelFormat) -> HugePages {
        match (self, format) {
            (Self::X264(_), PixelFormat::Yuv { depth, .. }) if depth > 8 => HugePages::Off,
            _ => HugePages::Kept,
        }
    }
}

/// Which program `--encoder` asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// An `x264` program when one is named or on `PATH`, else `ffmpeg`.
    #[default]
    Auto,
    /// `x264` only.
    X264,
    /// `ffmpeg` only.
    Ffmpeg,
}

/// The program for `choice` (`docs/design/transcode.md`, "The encoder
/// program"): `x264` is the path `x264` names (`--x264`), else the file
/// `COREAV_X264` names, else `x264` on `PATH`; `ffmpeg` is the path
/// `ffmpeg` names (`--ffmpeg`), else the file `COREAV_FFMPEG` names, else
/// `ffmpeg` on `PATH`, as for the decode fallback
/// ([`coreav_worker::find_ffmpeg`]). A variable set to something that is not
/// a file finds nothing, not the `PATH` program. `Auto` takes `x264` when
/// there is one and `ffmpeg` otherwise. A named path (with a `/`, or on
/// Windows a `/` or `\`) is taken as given, and a wrong one fails when
/// the encoder starts, with its path in the message; a bare name is looked
/// for on `PATH`, and finds nothing when it is not there.
pub fn find_encoder(
    choice: EncoderChoice,
    x264: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
) -> Option<EncoderProgram> {
    find_encoder_in(choice, x264, ffmpeg, &|name| std::env::var_os(name))
}

/// The `x264` program: `COREAV_X264` when it names a file, else `x264` on
/// `PATH`.
pub fn find_x264() -> Option<PathBuf> {
    find_program("COREAV_X264", "x264", &|name| std::env::var_os(name))
}

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn find_encoder_in(
    choice: EncoderChoice,
    x264: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    env: Env<'_>,
) -> Option<EncoderProgram> {
    let pick = |named: &Option<PathBuf>, variable: &str, name: &str| match named {
        Some(path) if is_path(path) => Some(path.clone()),
        Some(bare) => on_path(&bare.to_string_lossy(), env),
        None => find_program(variable, name, env),
    };
    let x264 = || pick(&x264, "COREAV_X264", "x264").map(EncoderProgram::X264);
    let ffmpeg = || pick(&ffmpeg, "COREAV_FFMPEG", "ffmpeg").map(EncoderProgram::Ffmpeg);
    match choice {
        EncoderChoice::Auto => x264().or_else(ffmpeg),
        EncoderChoice::X264 => x264(),
        EncoderChoice::Ffmpeg => ffmpeg(),
    }
}

/// The file `variable` names, else `name` in a directory of `PATH`.
fn find_program(variable: &str, name: &str, env: Env<'_>) -> Option<PathBuf> {
    if let Some(named) = env(variable) {
        let path = PathBuf::from(named);
        return path.is_file().then_some(path);
    }
    on_path(name, env)
}

/// `name` in a directory of `PATH`.
fn on_path(name: &str, env: Env<'_>) -> Option<PathBuf> {
    let path = env("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// A frame rate, `num / den` frames a second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameRate {
    /// Numerator.
    pub num: u32,
    /// Denominator.
    pub den: u32,
}

/// The encoder's rate control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RateControl {
    /// Constant rate factor, 0 to 51 (`--crf`, `-crf`).
    Crf(f32),
    /// Average bit rate in kbit/s, one pass (`--bitrate`, `-b:v`), 1 to
    /// [`MAX_BITRATE`].
    Bitrate(u32),
}

/// The highest bit rate asked for, in kbit/s (2 Gbit/s, far above any
/// H.264 level's maximum).
pub const MAX_BITRATE: u32 = 2_000_000;

/// x264's presets, fastest first.
pub const PRESETS: [&str; 10] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

/// An H.264 profile for 8-bit 4:2:0 video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Baseline.
    Baseline,
    /// Main.
    Main,
    /// High.
    High,
}

impl Profile {
    /// Its name for x264 and FFmpeg's libx264.
    pub fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Main => "main",
            Self::High => "high",
        }
    }
}

/// The H.264 levels as ten times their number, without 1b.
pub const LEVELS: [u8; 19] = [
    10, 11, 12, 13, 20, 21, 22, 30, 31, 32, 40, 41, 42, 50, 51, 52, 60, 61, 62,
];

/// Where the pixel shape is stated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixelShape {
    /// In the file, as the source's container states it. FFmpeg's libx264
    /// states square pixels in the stream.
    #[default]
    File,
    /// In the H.264 stream too, as FFmpeg's libx264 states it: the source's
    /// shape, or none where the source has none.
    Stream(Option<(u32, u32)>),
}

/// What the H.264 stream is held to; the encoder chooses what is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Constraints {
    /// The profile the stream may not go beyond.
    pub profile: Option<Profile>,
    /// One of [`LEVELS`].
    pub level: Option<u8>,
    /// Where the pixel shape is stated.
    pub shape: PixelShape,
    /// Whether FFmpeg times the frames by the source's rate
    /// ([`EncoderSettings::even_rate`]).
    pub exact_rate: bool,
    /// Whether the rates are those of FFmpeg's libx264 in a file: evenly
    /// spaced frames have the source's rate, and the parameter sets don't
    /// count in a [`RateControl::Bitrate`]. No stream states a fixed frame
    /// rate then.
    pub ffmpeg_rates: bool,
}

/// The largest width and height (`docs/design/transcode.md`, "Limits").
pub const MAX_SIZE: u32 = 16_384;

/// The most encoder threads asked for (x264's own maximum).
pub const MAX_THREADS: u32 = 128;

/// How the encoder learns when each frame is presented
/// (`docs/design/transcode.md`, "Rate control and timestamps").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Timing {
    /// A constant rate, [`EncoderSettings::frame_rate`]: raw frames
    /// (`-f rawvideo`, x264's `--fps`).
    Constant,
    /// Each frame's own time, in ticks of `num / den` seconds: x264 reads
    /// them from a timecode file (format v2, milliseconds) the caller has
    /// written, `--tcfile-in`; FFmpeg from the frames' Matroska blocks
    /// ([`crate::rawmkv`]), which [`Encoder::send_frame_at`] gives the
    /// frames' times.
    Timestamps {
        /// Seconds per tick, numerator.
        num: u64,
        /// Seconds per tick, denominator.
        den: u64,
        /// The ticks from each frame to the next when they are all equal.
        interval: Option<u64>,
        /// The x264 timecode file ([`write_timecodes`]); unused by FFmpeg.
        timecodes: Option<PathBuf>,
    },
}

/// What the encoder is told about the frames and how to encode them.
#[derive(Clone, Debug, PartialEq)]
pub struct EncoderSettings {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The frames' format: [`PixelFormat::Yuv`] at 4:2:0, 4:2:2 or 4:4:4,
    /// 8 or 10 bits.
    pub format: PixelFormat,
    /// The constant rate the encoder is told with [`Timing::Constant`];
    /// with [`Timing::Timestamps`], the rate FFmpeg is told when it gets
    /// one frame, whose time gives it none ([`crate::rawmkv`]); of evenly
    /// spaced frames it can be told the `interval`.
    pub frame_rate: FrameRate,
    /// The rate that FFmpeg times the frames by with [`Timing::Timestamps`],
    /// in place of their times. They must then be evenly spaced. Without it,
    /// FFmpeg finds a rate from the times, a wrong one for some rates and few
    /// frames. x264 is told it only with [`Constraints::ffmpeg_rates`]:
    /// beside frame times it takes 25 frames a second.
    pub even_rate: Option<FrameRate>,
    /// The source's rate, for frames with [`Timing::Timestamps`] that keep
    /// their own, uneven times. FFmpeg finds another one from the times.
    pub uneven_rate: Option<FrameRate>,
    /// Constant rate or each frame's own time.
    pub timing: Timing,
    /// The colour description for the stream's VUI: H.273 code points and
    /// the range. Unknown fields are not signalled; the chroma location is
    /// not passed.
    pub color: ColorInfo,
    /// The sample aspect ratio, when it is signalled.
    pub sample_aspect: Option<(u32, u32)>,
    /// One of [`PRESETS`].
    pub preset: String,
    /// The profile and level.
    pub constraints: Constraints,
    /// The rate control.
    pub rate: RateControl,
    /// Encoder threads; `None` for the encoder's own choice.
    pub threads: Option<u32>,
    /// x264's maximum GOP length (`--keyint`, `-g`), 1 to [`MAX_KEYINT`];
    /// `None` for x264's own, [`DEFAULT_KEYINT`].
    pub keyint: Option<u32>,
    /// x264's minimum GOP length (`--min-keyint`, `-keyint_min`), 1 to a
    /// tenth of the maximum; `None` for x264's own, which follows the rate
    /// it is told ([`min_keyint`]).
    pub min_keyint: Option<u32>,
}

/// The maximum GOP length x264 and FFmpeg's libx264 choose.
pub const DEFAULT_KEYINT: u32 = 250;

/// The longest maximum GOP length FFmpeg's `-g` takes, `i32::MAX`.
pub const MAX_KEYINT: u32 = 2_147_483_647;

/// The longest minimum GOP length x264 chooses itself beside a maximum of
/// `keyint`: a tenth of it, rounded down, and at least 1.
fn longest_min_keyint(keyint: Option<u32>) -> u32 {
    (keyint.unwrap_or(DEFAULT_KEYINT) / 10).max(1)
}

/// The minimum GOP length x264 chooses for frames at `rate` beside a
/// maximum of `keyint`, or of [`DEFAULT_KEYINT`]: a second of frames,
/// rounded down, from 1 to a tenth of the maximum (checked as a black box:
/// 1 at 1.5 frames a second, 9 at 9.99, 23 at 24000/1001, 25 from 25 up;
/// at 60 frames a second 1 beside a maximum of 19, 4 beside 48 and 30
/// beside 300). Given explicitly, it keeps the choice FFmpeg's libx264 makes at the
/// source's rate where x264 is told no rate: with `--tcfile-in` x264
/// takes 25 frames a second whatever the times, and refuses `--fps`.
pub fn min_keyint(rate: FrameRate, keyint: Option<u32>) -> u32 {
    (rate.num / rate.den.max(1)).clamp(1, longest_min_keyint(keyint))
}

impl EncoderSettings {
    /// Settings for frames of `width` × `height` in `format` at
    /// `frame_rate`: preset `medium`, CRF 23 (x264's and FFmpeg's
    /// defaults), no colour description, no sample aspect ratio, the
    /// encoder's threads.
    pub fn new(width: u32, height: u32, format: PixelFormat, frame_rate: FrameRate) -> Self {
        Self {
            width,
            height,
            format,
            frame_rate,
            even_rate: None,
            uneven_rate: None,
            timing: Timing::Constant,
            color: ColorInfo::default(),
            sample_aspect: None,
            preset: "medium".into(),
            constraints: Constraints::default(),
            rate: RateControl::Crf(23.0),
            threads: None,
            keyint: None,
            min_keyint: None,
        }
    }

    /// Whether FFmpeg keeps the parameter sets out of the stream whose bits
    /// it counts, as x264's Matroska output does.
    fn sets_apart(&self) -> bool {
        self.constraints.ffmpeg_rates && matches!(self.rate, RateControl::Bitrate(_))
    }

    /// The sample aspect ratio that the H.264 stream states.
    pub(crate) fn stream_aspect(&self) -> Result<Option<(u32, u32)>, Error> {
        match self.constraints.shape {
            PixelShape::File => self.sample_aspect.map(sample_aspect).transpose(),
            PixelShape::Stream(_) => Ok(self.sample_aspect.and_then(shortened)),
        }
    }

    /// Checks every field: a format of the list above (`Unsupported`
    /// otherwise), a size within [`MAX_SIZE`] that the subsampling divides,
    /// a positive frame rate, a known preset, a CRF of 0 to 51 or a
    /// positive bit rate, threads up to [`MAX_THREADS`], GOP lengths in
    /// the ranges of their fields, and a sample aspect ratio whose reduced terms fit H.264's 16 bits.
    pub fn validate(&self) -> Result<(), Error> {
        let (chroma, depth) = input_format(self.format)?;
        let invalid = |what: &str| Err(Error::new(ErrorKind::InvalidData, what));
        if self.width == 0 || self.height == 0 || self.width > MAX_SIZE || self.height > MAX_SIZE {
            return Err(Error::new(
                ErrorKind::Limit,
                format!(
                    "output size {}x{} outside 1 to {MAX_SIZE}",
                    self.width, self.height
                ),
            ));
        }
        let (sx, sy) = chroma.shifts();
        if (sx == 1 && self.width % 2 != 0) || (sy == 1 && self.height % 2 != 0) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "{}x{} is not divisible by the chroma subsampling",
                    self.width, self.height
                ),
            ));
        }
        match &self.timing {
            Timing::Constant if self.frame_rate.num == 0 || self.frame_rate.den == 0 => {
                return invalid("frame rate of 0");
            }
            Timing::Timestamps { num, den, .. } if *num == 0 || *den == 0 => {
                return invalid("time base of 0");
            }
            _ => {}
        }
        if !PRESETS.contains(&self.preset.as_str()) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("unknown preset {:?}", self.preset),
            ));
        }
        if self.constraints.profile.is_some() && (chroma, depth) != (Chroma::Cs420, 8) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "this H.264 profile for other than 8-bit 4:2:0 frames",
            ));
        }
        if self
            .constraints
            .level
            .is_some_and(|level| !LEVELS.contains(&level))
        {
            return invalid("unknown H.264 level");
        }
        match self.rate {
            RateControl::Crf(q) if !(0.0..=51.0).contains(&q) => {
                return invalid("CRF outside 0 to 51");
            }
            RateControl::Bitrate(k) if k == 0 || k > MAX_BITRATE => {
                return invalid("bit rate outside 1 to 2,000,000 kbit/s");
            }
            _ => {}
        }
        if self.threads.is_some_and(|t| t == 0 || t > MAX_THREADS) {
            return invalid("encoder threads outside 1 to 128");
        }
        if self.keyint.is_some_and(|k| k == 0 || k > MAX_KEYINT) {
            return invalid("maximum GOP length outside 1 to 2147483647");
        }
        if self
            .min_keyint
            .is_some_and(|k| k == 0 || k > longest_min_keyint(self.keyint))
        {
            return invalid("minimum GOP length outside 1 to a tenth of the maximum");
        }
        self.stream_aspect()?;
        Ok(())
    }

    /// Bytes of one frame with its rows packed, as the encoder reads it.
    pub fn frame_bytes(&self) -> Result<usize, Error> {
        let too_large = || Error::new(ErrorKind::Limit, "frame size overflows");
        (0..self.format.plane_count()).try_fold(0usize, |sum, plane| {
            let (_, rows) = self
                .format
                .plane_size(plane, self.width, self.height)
                .ok_or_else(too_large)?;
            let row = self
                .format
                .row_bytes(plane, self.width, self.height)
                .ok_or_else(too_large)?;
            usize::try_from(rows)
                .ok()
                .and_then(|rows| rows.checked_mul(row))
                .and_then(|bytes| sum.checked_add(bytes))
                .ok_or_else(too_large)
        })
    }
}

/// The chroma and depth of a format the encoder takes.
fn input_format(format: PixelFormat) -> Result<(Chroma, u8), Error> {
    match format {
        PixelFormat::Yuv {
            chroma: chroma @ (Chroma::Cs420 | Chroma::Cs422 | Chroma::Cs444),
            depth: depth @ (8 | 10),
        } => Ok((chroma, depth)),
        other => Err(Error::new(
            ErrorKind::Unsupported,
            format!(
                "the encoder takes planar 4:2:0, 4:2:2 or 4:4:4 at 8 or 10 bits, not {other:?}"
            ),
        )),
    }
}

/// The largest term of a pixel shape that FFmpeg's libx264 states.
const MAX_SHAPE_TERM: u64 = 4096;

/// `num`:`den` as the closest ratio with terms of at most
/// [`MAX_SHAPE_TERM`]. Neither term is 0 in a shape that
/// [`crate::pipeline`] passes on.
fn shortened((num, den): (u32, u32)) -> Option<(u32, u32)> {
    let shared = gcd(num, den).max(1);
    let (num, den) = (u64::from(num / shared), u64::from(den / shared));
    let mut best = (num, den);
    if num > MAX_SHAPE_TERM || den > MAX_SHAPE_TERM {
        let off = |(n, d): (u64, u64)| u128::from((n * den).abs_diff(num * d));
        best = (0, 1);
        for d in 1..=MAX_SHAPE_TERM {
            let below = (num * d).checked_div(den)?;
            for n in [below, below + 1].map(|n| n.min(MAX_SHAPE_TERM)) {
                if off((n, d)) * u128::from(best.1) < off(best) * u128::from(d) {
                    best = (n, d);
                }
            }
        }
    }
    let term = |term: u64| u32::try_from(term).ok().filter(|term| *term > 0);
    term(best.0).zip(term(best.1))
}

/// The sample aspect ratio reduced, refused when a term is 0 or does not
/// fit H.264's 16-bit `sar_width` and `sar_height`.
fn sample_aspect((num, den): (u32, u32)) -> Result<(u32, u32), Error> {
    let g = gcd(num, den);
    let (n, d) = (
        num.checked_div(g).unwrap_or(0),
        den.checked_div(g).unwrap_or(0),
    );
    if n == 0 || d == 0 || n > 65_535 || d > 65_535 {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("sample aspect ratio {num}:{den} cannot be signalled in H.264"),
        ));
    }
    Ok((n, d))
}

pub(crate) fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// One H.273 code point: its value, x264's name and FFmpeg's name.
type CodePoint = (u8, &'static str, &'static str);

/// `colour_primaries` (ITU-T H.273 table 2). Not 22 (EBU Tech. 3213):
/// x264 has no name for it, and libx264 drops it when FFmpeg passes it
/// (checked as a black box: the stream's VUI says unspecified), so neither
/// program signals it.
const PRIMARIES: [CodePoint; 10] = [
    (1, "bt709", "bt709"),
    (4, "bt470m", "bt470m"),
    (5, "bt470bg", "bt470bg"),
    (6, "smpte170m", "smpte170m"),
    (7, "smpte240m", "smpte240m"),
    (8, "film", "film"),
    (9, "bt2020", "bt2020"),
    (10, "smpte428", "smpte428"),
    (11, "smpte431", "smpte431"),
    (12, "smpte432", "smpte432"),
];

/// `transfer_characteristics` (ITU-T H.273 table 3).
const TRANSFER: [CodePoint; 16] = [
    (1, "bt709", "bt709"),
    (4, "bt470m", "gamma22"),
    (5, "bt470bg", "gamma28"),
    (6, "smpte170m", "smpte170m"),
    (7, "smpte240m", "smpte240m"),
    (8, "linear", "linear"),
    (9, "log100", "log100"),
    (10, "log316", "log316"),
    (11, "iec61966-2-4", "iec61966-2-4"),
    (12, "bt1361e", "bt1361e"),
    (13, "iec61966-2-1", "iec61966-2-1"),
    (14, "bt2020-10", "bt2020-10"),
    (15, "bt2020-12", "bt2020-12"),
    (16, "smpte2084", "smpte2084"),
    (17, "smpte428", "smpte428"),
    (18, "arib-std-b67", "arib-std-b67"),
];

/// `matrix_coefficients` (ITU-T H.273 table 4).
const MATRIX: [CodePoint; 13] = [
    (0, "GBR", "rgb"),
    (1, "bt709", "bt709"),
    (4, "fcc", "fcc"),
    (5, "bt470bg", "bt470bg"),
    (6, "smpte170m", "smpte170m"),
    (7, "smpte240m", "smpte240m"),
    (8, "YCgCo", "ycgco"),
    (9, "bt2020nc", "bt2020nc"),
    (10, "bt2020c", "bt2020c"),
    (11, "smpte2085", "smpte2085"),
    (12, "chroma-derived-nc", "chroma-derived-nc"),
    (13, "chroma-derived-c", "chroma-derived-c"),
    (14, "ICtCp", "ictcp"),
];

/// The colour options of one program: for each of the three tables, its
/// flag and the name of the code point, where both exist.
fn color_options(
    color: &ColorInfo,
    flags: [&'static str; 3],
    pick: fn(&CodePoint) -> &'static str,
) -> Vec<String> {
    let fields = [
        (color.primaries, &PRIMARIES[..]),
        (color.transfer, &TRANSFER[..]),
        (color.matrix, &MATRIX[..]),
    ];
    flags
        .iter()
        .zip(fields)
        .filter_map(|(flag, (code, table))| {
            let code = code?;
            let name = table.iter().find(|c| c.0 == code).map(pick)?;
            Some([(*flag).to_owned(), name.to_owned()])
        })
        .flatten()
        .collect()
}

/// x264's arguments for `settings` (`docs/design/transcode.md`, "The
/// encoder program"): raw frames on standard input, an Annex B stream or,
/// with [`Constraints::ffmpeg_rates`], Matroska ([`crate::x264mkv`]) on
/// standard output.
pub fn x264_args(settings: &EncoderSettings) -> Result<Vec<String>, Error> {
    settings.validate()?;
    let (chroma, depth) = input_format(settings.format)?;
    let csp = match chroma {
        Chroma::Cs422 => "i422",
        Chroma::Cs444 => "i444",
        Chroma::Cs420 | Chroma::Mono => "i420",
    };
    let s = |v: &str| v.to_owned();
    let mut args = vec![
        s("--demuxer"),
        s("raw"),
        s("--input-csp"),
        s(csp),
        // x264 converts to its default output, 4:2:0, otherwise.
        s("--output-csp"),
        s(csp),
        s("--input-depth"),
        depth.to_string(),
        s("--output-depth"),
        depth.to_string(),
        s("--input-res"),
        format!("{}x{}", settings.width, settings.height),
    ];
    let even_rate = settings
        .even_rate
        .filter(|_| settings.constraints.ffmpeg_rates);
    match (&settings.timing, even_rate) {
        (Timing::Constant, _) => args.extend([
            s("--fps"),
            format!("{}/{}", settings.frame_rate.num, settings.frame_rate.den),
        ]),
        (Timing::Timestamps { .. }, Some(rate)) => {
            args.extend([s("--fps"), format!("{}/{}", rate.num, rate.den)]);
        }
        // x264 takes its time base from the timecodes: `--timebase` set to
        // the source's changed the encode on `vfr.mp4`, and without it the
        // frames decode as those of `ffmpeg -c:v libx264` on the source.
        (
            Timing::Timestamps {
                timecodes: Some(path),
                ..
            },
            None,
        ) => args.extend([s("--tcfile-in"), path.to_string_lossy().into_owned()]),
        (
            Timing::Timestamps {
                timecodes: None, ..
            },
            None,
        ) => {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "x264 needs a timecode file for the frames' times",
            ));
        }
    }
    args.extend(color_options(
        &settings.color,
        ["--colorprim", "--transfer", "--colormatrix"],
        |c| c.1,
    ));
    if let Some(full) = settings.color.full_range {
        let range = if full { "pc" } else { "tv" };
        // The same range in and out: x264 converts the levels otherwise.
        args.extend([s("--input-range"), s(range), s("--range"), s(range)]);
    }
    if let Some((n, d)) = settings.stream_aspect()? {
        args.extend([s("--sar"), format!("{n}:{d}")]);
    }
    args.extend([s("--preset"), settings.preset.clone()]);
    args.extend(constraints(settings.constraints, ["--profile", "--level"]));
    match settings.rate {
        RateControl::Crf(q) => args.extend([s("--crf"), q.to_string()]),
        RateControl::Bitrate(k) => args.extend([s("--bitrate"), k.to_string()]),
    }
    if let Some(t) = settings.threads {
        args.extend([s("--threads"), t.to_string()]);
    }
    if let Some(k) = settings.keyint {
        args.extend([s("--keyint"), k.to_string()]);
    }
    if let Some(k) = settings.min_keyint {
        args.extend([s("--min-keyint"), k.to_string()]);
    }
    // `--quiet` would also hide the errors of x264's filters (an
    // unsupported conversion says why only at `--log-level error`).
    args.extend(
        ["--log-level", "error", "--no-progress", "--muxer"]
            .into_iter()
            .map(s),
    );
    // The reader of the Matroska output also clears the fixed frame rate that
    // x264 states when it is told a rate and FFmpeg does not.
    args.push(s(if settings.constraints.ffmpeg_rates {
        "mkv"
    } else {
        "raw"
    }));
    args.extend([s("--output"), s("-"), s("-")]);
    Ok(args)
}

fn constraints(constraints: Constraints, [profile, level]: [&str; 2]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(value) = constraints.profile {
        args.extend([profile.to_owned(), value.name().to_owned()]);
    }
    if let Some(value) = constraints.level {
        args.extend([level.to_owned(), value.to_string()]);
    }
    args
}

/// FFmpeg's arguments for `settings` (`docs/design/transcode.md`, "The
/// encoder program"): raw video on standard input, libx264, an Annex B
/// stream on standard output.
pub fn ffmpeg_args(settings: &EncoderSettings) -> Result<Vec<String>, Error> {
    settings.validate()?;
    let (chroma, depth) = input_format(settings.format)?;
    let pix_fmt = match (chroma, depth) {
        (Chroma::Cs422, 8) => "yuv422p",
        (Chroma::Cs444, 8) => "yuv444p",
        (Chroma::Cs420, 10) => "yuv420p10le",
        (Chroma::Cs422, 10) => "yuv422p10le",
        (Chroma::Cs444, 10) => "yuv444p10le",
        _ => "yuv420p",
    };
    let s = |v: &str| v.to_owned();
    let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats"]
        .into_iter()
        .map(s)
        .collect();
    match settings.timing {
        Timing::Constant => args.extend([
            s("-f"),
            s("rawvideo"),
            s("-pix_fmt"),
            s(pix_fmt),
            s("-video_size"),
            format!("{}x{}", settings.width, settings.height),
            s("-framerate"),
            format!("{}/{}", settings.frame_rate.num, settings.frame_rate.den),
        ]),
        // The frames with their times, in Matroska: the size, format and
        // time base come from the stream (`crate::rawmkv`).
        Timing::Timestamps { .. } => {
            args.extend([s("-f"), s("matroska")]);
            if let Some(rate) = settings.even_rate {
                args.extend([s("-r"), format!("{}/{}", rate.num, rate.den)]);
            }
        }
    }
    // Input options: they describe the raw frames, as a decoder's frames
    // carry their description to libx264.
    args.extend(color_options(
        &settings.color,
        ["-color_primaries", "-color_trc", "-colorspace"],
        |c| c.2,
    ));
    if let Some(full) = settings.color.full_range {
        args.extend([s("-color_range"), s(if full { "pc" } else { "tv" })]);
    }
    args.extend(
        [
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
        ]
        .into_iter()
        .map(s),
    );
    args.push(settings.preset.clone());
    args.extend(constraints(
        settings.constraints,
        ["-profile:v", "-level:v"],
    ));
    match settings.rate {
        RateControl::Crf(q) => args.extend([s("-crf"), q.to_string()]),
        RateControl::Bitrate(k) => args.extend([s("-b:v"), format!("{k}k")]),
    }
    // The frames in Matroska are square where only the file states the shape.
    let shape = match (&settings.timing, settings.constraints.shape) {
        (Timing::Timestamps { .. }, PixelShape::File) => None,
        _ => settings.stream_aspect()?,
    };
    if let Some((n, d)) = shape {
        // The frames state it, not `-x264-params sar=`: where the two differ,
        // the pinned FFmpeg's `-crf 0` is not lossless. `-aspect` goes
        // through a display aspect ratio as a double and comes back rounded
        // (4095:4096 at 720x480 became 8:9).
        args.extend([s("-vf"), format!("setsar={n}/{d}:max={}", u16::MAX)]);
    }
    if let Some(t) = settings.threads {
        args.extend([s("-threads"), t.to_string()]);
    }
    if let Some(k) = settings.keyint {
        args.extend([s("-g"), k.to_string()]);
    }
    if let Some(k) = settings.min_keyint {
        args.extend([s("-keyint_min"), k.to_string()]);
    }
    if settings.sets_apart() {
        // libx264 counts no parameter sets that go to the file's header; the
        // filter puts them back before each keyframe.
        args.extend(
            [
                "-flags:v",
                "+global_header",
                "-bsf:v",
                "dump_extra=freq=keyframe",
            ]
            .into_iter()
            .map(s),
        );
    }
    args.extend(["-f", "h264", "pipe:1"].into_iter().map(s));
    Ok(args)
}

/// Where the encoder's output goes: every byte of its standard output, in
/// order, on the reader thread. An error stops the encode: the encoder is
/// killed and [`Encoder::finish`] (or the next [`Encoder::send_frame`])
/// returns that error.
pub trait Sink: Send + 'static {
    /// Takes the next bytes of the stream. Returns whether they completed a
    /// packet or started a picture, which is progress; other bytes are not.
    fn write(&mut self, bytes: &[u8]) -> Result<bool, Error>;
}

impl<F> Sink for F
where
    F: FnMut(&[u8]) -> Result<bool, Error> + Send + 'static,
{
    fn write(&mut self, bytes: &[u8]) -> Result<bool, Error> {
        self(bytes)
    }
}

/// The [`Sink`] of a video encoder's output as an Annex B stream.
struct ByteStream<S> {
    sink: S,
    /// Reads x264's Matroska output; `None` for an Annex B stream.
    matroska: Option<crate::x264mkv::Reader>,
    units: Vec<u8>,
}

impl<S: Sink> Sink for ByteStream<S> {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, Error> {
        let Some(matroska) = &mut self.matroska else {
            return self.sink.write(bytes);
        };
        self.units.clear();
        matroska.push(bytes, &mut self.units)?;
        if self.units.is_empty() {
            return Ok(false);
        }
        self.sink.write(&self.units)
    }
}

/// The encoder process's resource limits, set by the sandbox launcher
/// (`docs/design/transcode.md`, "Sandbox"). The CPU time is bounded by the
/// time left to the deadline times the CPU count, where there is a deadline;
/// no core files and no regular-file writes always.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderLimits {
    /// Address space in bytes (`RLIMIT_AS`).
    pub address_space: Option<u64>,
    /// Open file descriptors (`RLIMIT_NOFILE`).
    pub open_files: Option<u64>,
}

impl EncoderLimits {
    /// `max_memory_bytes` of address space (`Limits::max_memory_bytes`)
    /// and 64 open files.
    pub fn new(max_memory_bytes: u64) -> Self {
        Self {
            address_space: Some(max_memory_bytes),
            open_files: Some(64),
        }
    }
}

/// Frames queued for the writer thread, at most.
pub const QUEUED_FRAMES: usize = 2;

/// Bytes of the encoder's standard error kept for an error message.
pub const KEPT_STDERR: usize = 64 << 10;

/// Bytes read from the encoder's standard output at a time.
const READ_CHUNK: usize = 64 << 10;

/// How long a failure waits for the rest of the encoder's messages, and
/// for the keeper to reap a killed encoder.
const REPORT_PATIENCE: Duration = Duration::from_secs(1);

/// How often the keeper looks whether the encoder has exited, at most.
const EXIT_POLL: Duration = Duration::from_millis(20);

/// How long a failure waits for the keeper to see the encoder's exit before
/// it kills it (a few of the keeper's polls).
const EXIT_SETTLE: Duration = Duration::from_millis(250);

/// How long the writer and the caller wait on each other before they
/// look at the deadline again.
const QUEUE_POLL: Duration = Duration::from_millis(50);

/// The most bytes one write to a watched encoder's input has
/// ([`Limit::Stall`]). A pipe takes a write of at most `PIPE_BUF` whole, so
/// what waits in it changes with every byte the encoder takes, not only once a
/// long write has gone in.
const WATCHED_WRITE: usize = if cfg!(target_os = "macos") { 512 } else { 4096 };

/// How often the writer looks whether the encoder has taken the last of its
/// input, before it closes it.
const DRAIN_POLL: Duration = Duration::from_millis(5);

/// When the encoder is killed and every wait on it ends.
#[derive(Clone, Debug)]
pub(crate) enum Limit {
    /// At this time.
    Deadline(Instant),
    /// Once the encoder has neither taken any of its input nor given output
    /// for this long, while a chunk waits for it or after the input has
    /// ended. Time without input, time the sink takes and time in which this
    /// process does not run do not count.
    Stall(Duration),
    /// Once no step of the output has finished anything for a while. Input
    /// that the encoder takes and output that it gives are such steps.
    Progress(Progress),
}

impl From<Instant> for Limit {
    fn from(deadline: Instant) -> Self {
        Self::Deadline(deadline)
    }
}

impl From<&TimeLimit> for Limit {
    fn from(limit: &TimeLimit) -> Self {
        limit.clone().into()
    }
}

impl From<TimeLimit> for Limit {
    fn from(limit: TimeLimit) -> Self {
        match limit {
            TimeLimit::Deadline(at) => Self::Deadline(at),
            TimeLimit::Progress(progress) => Self::Progress(progress),
        }
    }
}

/// The CPU time of an encoder without a deadline. An encoder that loops would
/// otherwise go on for ever when nothing is left to watch it, because the
/// process that started it was killed.
const WATCHED_CPU_SECONDS: u64 = 24 * 60 * 60;

/// The CPU time of an encoder that goes on while the output makes progress,
/// for each CPU it may use: a week with all of them busy.
const PROGRESS_CPU_SECONDS: u64 = 7 * 24 * 60 * 60;

impl Limit {
    /// The CPU time the encoder may take: what is left to the deadline times
    /// the CPU count, [`WATCHED_CPU_SECONDS`], or [`PROGRESS_CPU_SECONDS`]
    /// times the CPU count.
    fn cpu_seconds(&self) -> u64 {
        let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
        self.cpu_seconds_on(u64::try_from(parallelism).unwrap_or(1))
    }

    fn cpu_seconds_on(&self, parallelism: u64) -> u64 {
        match self {
            Self::Deadline(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .saturating_add(1)
                .saturating_mul(parallelism)
                .saturating_add(10),
            Self::Stall(_) => WATCHED_CPU_SECONDS,
            Self::Progress(_) => PROGRESS_CPU_SECONDS.saturating_mul(parallelism),
        }
    }

    /// The time left when the encode is in the state of `queue`.
    fn left(&self, queue: &mut Queue) -> Duration {
        // The keeper looks every [`EXIT_POLL`]. A long gap is time in which
        // this process did not run (stopped, or its container frozen).
        let now = Instant::now();
        let gap = queue
            .looked
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        queue.looked = Some(now);
        if gap > REPORT_PATIENCE {
            queue.moved = queue.moved.map(|at| at + gap);
        }
        match self {
            Self::Deadline(at) => at.saturating_duration_since(Instant::now()),
            Self::Stall(patience) if queue.delivering || !queue.waiting() => *patience,
            Self::Stall(patience) => patience.saturating_sub(
                queue
                    .moved
                    .map_or(Duration::ZERO, |at| now.saturating_duration_since(at)),
            ),
            Self::Progress(progress) => progress.left(),
        }
    }

    /// The error of an encode by the encoder `name` that this ended.
    fn error(&self, name: &str) -> Error {
        match self {
            Self::Deadline(_) => timeout(),
            Self::Stall(patience) => Error::new(
                ErrorKind::Timeout,
                format!(
                    "{name} took no input and gave no output for {} seconds",
                    patience.as_secs()
                ),
            ),
            Self::Progress(progress) => progress.error(),
        }
    }
}

/// How the encoder process ended, as its keeper saw it.
#[derive(Clone, Copy, Debug)]
struct Exit {
    /// Its status (`None` when it could not be read).
    status: Option<ExitStatus>,
    /// It exited by itself, before any kill; otherwise the keeper killed it
    /// (the deadline, an error, a drop).
    by_itself: bool,
}

/// State the caller and the threads share.
#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when a frame is queued or taken, the queue stops, or the
    /// encoder's exit is known.
    changed: Condvar,
    /// Why the encode ends: the sink's error or the limit, whichever came
    /// first.
    failure: Mutex<Option<Error>>,
    /// The tail of the encoder's standard error.
    stderr: Mutex<Vec<u8>>,
    /// How the encoder ended, once its keeper has reaped it.
    exit: Mutex<Option<Exit>>,
    /// A watched encoder's input, until the writer closes it.
    #[cfg(unix)]
    input: Mutex<Option<std::fs::File>>,
    _keep_alive: Option<Arc<dyn Send + Sync>>,
    /// The output's clock, which starts again with each step of the encoder.
    progress: Option<Progress>,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Chunk>,
    /// No more frames will come: the writer closes the encoder's input
    /// once the queue is empty.
    input_done: bool,
    /// The writer is gone (a failed write) or must stop (an error, a
    /// drop, the encoder's exit): frames are no longer taken.
    stopped: bool,
    /// Frames written whole to the encoder's input.
    written: u64,
    /// The writer is writing a frame.
    writing: bool,
    /// The sink is taking output.
    delivering: bool,
    /// When the encoder last took input or gave output, or began to have
    /// something to do.
    moved: Option<Instant>,
    /// When the time left was last looked at.
    looked: Option<Instant>,
    /// The bytes a watched encoder's input held when last looked at.
    unread: Option<u64>,
}

impl Queue {
    /// Whether the encoder has something to do.
    fn waiting(&self) -> bool {
        self.writing || self.input_done || !self.frames.is_empty()
    }
}

impl Shared {
    /// Records why the encode ends. The first cause stays: what a killed encoder
    /// or its output does later says nothing about the source.
    fn record(&self, error: Error) {
        if let Ok(mut failure) = self.failure.lock() {
            failure.get_or_insert(error);
        }
    }

    fn failure(&self) -> Option<Error> {
        self.failure.lock().ok().and_then(|f| f.clone())
    }

    fn stop(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.stopped = true;
        }
        self.changed.notify_all();
    }

    /// The time `limit` leaves the encoder.
    fn left(&self, limit: &Limit) -> Duration {
        let unread = match limit {
            Limit::Stall(_) => self.unread(),
            // A whole chunk that the encoder took is enough to see.
            Limit::Deadline(_) | Limit::Progress(_) => None,
        };
        let Ok(mut queue) = self.queue.lock() else {
            return Duration::ZERO;
        };
        // The end of a stopped encoder empties its input too.
        if unread.is_some() && unread != queue.unread && !queue.stopped {
            queue.unread = unread;
            self.moved(&mut queue);
        }
        limit.left(&mut queue)
    }

    /// The bytes in a watched encoder's input that it has not taken, where
    /// the system says.
    fn unread(&self) -> Option<u64> {
        #[cfg(unix)]
        return exec::unread(self.input.lock().ok()?.as_ref()?);
        #[cfg(not(unix))]
        None
    }

    /// Records that the encoder's input took bytes, or the encoder the last of
    /// them.
    fn fed(&self) {
        if let Ok(mut queue) = self.queue.lock()
            && !queue.stopped
        {
            self.moved(&mut queue);
        }
    }

    /// Records output from the encoder: the sink begins to take it, or has.
    fn output(&self, delivering: bool) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.delivering = delivering;
            queue.moved = Some(Instant::now());
        }
    }

    fn moved(&self, queue: &mut Queue) {
        queue.moved = Some(Instant::now());
        self.progressed();
    }

    /// Starts the time without progress again.
    fn progressed(&self) {
        if let Some(progress) = &self.progress {
            progress.moved();
        }
    }

    /// Records how the encoder ended and stops the session, which wakes a
    /// caller waiting for room in the queue.
    fn ended(&self, exit: Exit) {
        let queued = {
            let mut queue = self.queue.lock().ok();
            if let Ok(mut slot) = self.exit.lock() {
                *slot = Some(exit);
            }
            match queue.as_mut() {
                Some(queue) => {
                    queue.stopped = true;
                    std::mem::take(&mut queue.frames)
                }
                None => VecDeque::new(),
            }
        };
        self.changed.notify_all();
        drop(queued);
    }

    /// How the encoder ended, waiting for it at most `patience`.
    fn wait_exit(&self, patience: Duration) -> Option<Exit> {
        let until = Instant::now() + patience;
        let mut queue = self.queue.lock().ok()?;
        loop {
            if let Some(exit) = self.exit.lock().ok().and_then(|e| *e) {
                return Some(exit);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            queue = self
                .changed
                .wait_timeout(queue, left.min(EXIT_POLL))
                .ok()?
                .0;
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|kept| {
                let start = kept.len().saturating_sub(KEPT_STDERR);
                String::from_utf8_lossy(kept.get(start..).unwrap_or_default())
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default()
    }
}

/// A running encoder process, with the threads the module describes: the
/// video encoder program's ([`Encoder`]) or the Opus encoder's
/// (`crate::audio`). Its input is a sequence of byte chunks; its output
/// goes to a [`Sink`].
pub(crate) struct Process<S: Sink> {
    shared: Arc<Shared>,
    /// Tells the keeper to kill the encoder (a message, or every sender
    /// gone); `None` once it was told.
    keeper: Option<Sender<()>>,
    writer_done: Receiver<()>,
    reader_done: Receiver<(S, Result<(), Error>)>,
    stderr_done: Receiver<()>,
    name: &'static str,
    /// What a chunk of the input is, for messages (`frames`).
    unit: &'static str,
    limit: Limit,
    /// Chunks queued so far.
    queued: u64,
    /// The error the encode already ended with.
    error: Option<Error>,
}

/// A running encoder program.
pub struct Encoder<S: Sink> {
    process: Process<ByteStream<S>>,
    settings: EncoderSettings,
    frame_bytes: usize,
    frames: u64,
    /// FFmpeg with the frames' times: the Matroska stream's time scale, and
    /// the first frame's time and the last one's.
    blocks: Option<Blocks>,
}

/// The frames' times in the Matroska stream to FFmpeg.
#[derive(Debug)]
struct Blocks {
    timescale: crate::rawmkv::Timescale,
    /// The stream's header for more than one frame, and for one frame, whose
    /// time gives FFmpeg no frame rate ([`crate::rawmkv`]), until one goes
    /// out before the first frame.
    headers: Option<(Vec<u8>, Vec<u8>)>,
    /// The first frame, held until a second one or the end of the input
    /// says which header goes before it.
    held: Option<Chunk>,
    first: Option<i64>,
    last: Option<i64>,
}

/// Writes `times` (frame times in ticks of `num / den` seconds, in the
/// order the frames are sent) to `out` as an x264 timecode file of format
/// v2: one time a line in milliseconds from the first, with six decimals
/// (rounded to the nanosecond), so that x264's time base is exact for any
/// source time base. Fails when the times do not increase or a term is 0.
/// The caller writes through the handle of the file it created, never by
/// path again.
pub fn write_timecodes(
    out: &mut impl Write,
    times: &[i64],
    num: u64,
    den: u64,
) -> Result<(), Error> {
    if num == 0 || den == 0 {
        return Err(Error::new(ErrorKind::InvalidData, "time base of 0"));
    }
    let first = times.first().copied().unwrap_or(0);
    let mut text = String::from("# timecode format v2\n");
    let mut previous: Option<i64> = None;
    for &t in times {
        if previous.is_some_and(|p| p >= t) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "frame times must increase",
            ));
        }
        previous = Some(t);
        // Nanoseconds from the first frame, rounded.
        let ns = u128::try_from(i128::from(t) - i128::from(first))
            .ok()
            .and_then(|d| d.checked_mul(u128::from(num))?.checked_mul(1_000_000_000))
            .map(|n| (n + u128::from(den) / 2) / u128::from(den))
            .ok_or_else(|| Error::new(ErrorKind::Limit, "a frame time is out of range"))?;
        text.push_str(&format!("{}.{:06}\n", ns / 1_000_000, ns % 1_000_000));
    }
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| Error::new(ErrorKind::Io, format!("timecode file: {}", e.kind())))
}

/// The command that runs `program` with `args`: through `launcher` with
/// `limits`, `huge_pages` and the CPU time that `limit` allows (the sandbox),
/// or directly when `launcher` is `None` (no limits; for tests).
pub(crate) fn command(
    program: &Path,
    args: &[OsString],
    huge_pages: HugePages,
    launcher: Option<&ExecLauncher>,
    limits: &EncoderLimits,
    limit: impl Into<Limit>,
) -> std::process::Command {
    match launcher {
        Some(launcher) => {
            let sandbox = SandboxLimits {
                address_space: limits.address_space,
                cpu_seconds: Some(limit.into().cpu_seconds()),
                open_files: limits.open_files,
            };
            launcher.command(&sandbox, huge_pages, program, args)
        }
        None => exec::direct_command(program, args),
    }
}

/// Starts a thread, or reports why it could not.
fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), Error> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map(|_| ())
        .map_err(|e| Error::new(ErrorKind::Backend, format!("cannot start a thread: {e}")))
}

impl<S: Sink> Encoder<S> {
    /// Starts `program` for `settings`, its output going to `sink`:
    /// through `launcher` with `limits` (the sandbox), or directly when
    /// `launcher` is `None` (no limits; for tests). Every wait ends at
    /// `limit`, when the encoder is killed. The program must be a path
    /// ([`find_encoder`] returns one).
    pub fn spawn(
        program: &EncoderProgram,
        settings: &EncoderSettings,
        launcher: Option<&ExecLauncher>,
        limits: &EncoderLimits,
        limit: impl Into<TimeLimit>,
        sink: S,
    ) -> Result<Self, Error> {
        let limit = Limit::from(limit.into());
        let name = program.name();
        if !is_path(program.path()) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "the {name} program must be a path, not a name: {}",
                    program.path().display()
                ),
            ));
        }
        let args: Vec<OsString> = program
            .args(settings)?
            .into_iter()
            .map(OsString::from)
            .collect();
        let frame_bytes = settings.frame_bytes()?;
        // Checked before the encoder starts: an error after it would leave
        // the process to no keeper.
        let blocks = match (program, &settings.timing) {
            (
                EncoderProgram::Ffmpeg(_),
                Timing::Timestamps {
                    num, den, interval, ..
                },
            ) => {
                let timescale = crate::rawmkv::Timescale::new(*num, *den)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidData, "time base of 0"))?;
                let fourcc = crate::rawmkv::fourcc(settings.format).ok_or_else(|| {
                    Error::new(ErrorKind::Unsupported, "no Matroska layout for the format")
                })?;
                if frame_bytes > crate::rawmkv::MAX_FRAME_BYTES {
                    return Err(Error::new(
                        ErrorKind::Unsupported,
                        format!(
                            "a {}x{} frame is more than FFmpeg reads in one Matroska block",
                            settings.width, settings.height
                        ),
                    ));
                }
                let header = |frame_ns| {
                    crate::rawmkv::header(
                        settings.width,
                        settings.height,
                        fourcc,
                        &timescale,
                        frame_ns,
                        settings.constraints.shape == PixelShape::File,
                    )
                };
                let frame_ns = crate::rawmkv::frame_duration_ns(
                    settings.frame_rate.num,
                    settings.frame_rate.den,
                );
                let source_ns = match settings.uneven_rate {
                    Some(rate) => crate::rawmkv::frame_duration_ns(rate.num, rate.den),
                    None => interval.and_then(|ticks| timescale.interval_ns(ticks)),
                };
                let headers = (header(source_ns), header(frame_ns));
                Some(Blocks {
                    timescale,
                    headers: Some(headers),
                    held: None,
                    first: None,
                    last: None,
                })
            }
            _ => None,
        };
        let command = command(
            program.path(),
            &args,
            program.huge_pages(settings.format),
            launcher,
            limits,
            limit.clone(),
        );
        let apart = matches!(program, EncoderProgram::X264(_)) && settings.constraints.ffmpeg_rates;
        let sink = ByteStream {
            sink,
            // More than a coded picture and its headers take.
            matroska: apart.then(|| {
                crate::x264mkv::Reader::new(frame_bytes.saturating_mul(2).saturating_add(1 << 20))
            }),
            units: Vec::new(),
        };
        let process = Process::spawn(name, "frames", command, program.path(), limit, sink)?;
        Ok(Self {
            process,
            settings: settings.clone(),
            frame_bytes,
            frames: 0,
            blocks,
        })
    }

    /// Frames sent so far.
    pub fn frames_sent(&self) -> u64 {
        self.frames
    }

    /// Queues a frame for the encoder, in CPU or shared memory: its format
    /// and size must be the settings'. The writer writes its planes from
    /// where they are and drops them after. Waits while [`QUEUED_FRAMES`]
    /// are queued, at most until the deadline; an encoder that exits
    /// meanwhile ends the wait at once. With FFmpeg and
    /// [`Timing::Timestamps`], use [`Encoder::send_frame_at`].
    pub fn send_frame(&mut self, frame: impl Into<Pixels>) -> Result<(), Error> {
        self.send(frame.into(), None)
    }

    /// [`Encoder::send_frame`] for a frame presented at `time`, in ticks of
    /// the [`Timing::Timestamps`] time base; times must increase. With
    /// x264 and with [`Timing::Constant`] the time is not passed (x264 has
    /// the timecode file).
    pub fn send_frame_at(&mut self, frame: impl Into<Pixels>, time: i64) -> Result<(), Error> {
        self.send(frame.into(), Some(time))
    }

    fn send(&mut self, pixels: Pixels, time: Option<i64>) -> Result<(), Error> {
        if let Some(e) = &self.process.error {
            return Err(e.clone());
        }
        let (width, height, format, packed_len) = match &pixels {
            Pixels::Cpu(p) => (p.width(), p.height(), p.format(), Some(p.packed_len())),
            Pixels::Shared(p) => (p.width, p.height, p.format, p.packed_len()),
            Pixels::Cuda(_) => {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "a frame in device memory, which the encoder does not read",
                ));
            }
        };
        if format != self.settings.format
            || width != self.settings.width
            || height != self.settings.height
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "frame {width}x{height} {format:?} differs from the encoder's {}x{} {:?}",
                    self.settings.width, self.settings.height, self.settings.format
                ),
            ));
        }
        if packed_len != Some(self.frame_bytes) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "frame of the wrong size",
            ));
        }
        let head = match self.blocks.as_mut() {
            Some(blocks) => {
                let Some(time) = time else {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "a frame without its time for an encoder told the frames' times",
                    ));
                };
                if blocks.last.is_some_and(|last| time <= last) {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "frame times must increase",
                    ));
                }
                let first = *blocks.first.get_or_insert(time);
                let ticks = i64::try_from(i128::from(time) - i128::from(first))
                    .ok()
                    .and_then(|t| blocks.timescale.ticks(t))
                    .ok_or_else(|| Error::new(ErrorKind::Limit, "a frame time is out of range"))?;
                blocks.last = Some(time);
                crate::rawmkv::cluster_head(ticks, self.frame_bytes as u64)
            }
            None => Vec::new(),
        };
        let chunk = Chunk::Frame { head, pixels };
        if let Some(blocks) = self.blocks.as_mut() {
            match blocks.held.take() {
                None if blocks.headers.is_some() => {
                    blocks.held = Some(chunk);
                    self.frames += 1;
                    return Ok(());
                }
                Some(held) => {
                    let (many, _) = blocks.headers.take().unwrap_or_default();
                    self.process.enqueue(held.after(many))?;
                }
                None => {}
            }
        }
        self.process.enqueue(chunk)?;
        self.frames += 1;
        Ok(())
    }

    /// The failure of an encoder that has exited although more frames can
    /// follow.
    pub fn check(&mut self) -> Result<(), Error> {
        if self.process.shared.wait_exit(Duration::ZERO).is_none() {
            return Ok(());
        }
        let name = self.process.name;
        Err(self.process.fail(stopped_reading(name)))
    }

    /// Closes the encoder's input once every queued frame is written, takes
    /// the rest of its output, and waits for it to exit, at most until the
    /// deadline. Returns the sink; an encoder that exited with an error, was
    /// killed or did not read every frame is an error carrying the end of
    /// its standard error.
    pub fn finish(mut self) -> Result<S, Error> {
        if let Some(e) = self.process.error.take() {
            return Err(e);
        }
        let held = self
            .blocks
            .as_mut()
            .and_then(|b| Some((b.headers.take()?.1, b.held.take()?)));
        if let Some((one, held)) = held {
            self.process.enqueue(held.after(one))?;
        }
        let output = self.process.finish()?;
        if let Some(matroska) = &output.matroska {
            matroska.finish()?;
        }
        Ok(output.sink)
    }
}

struct Start<'a, S> {
    command: std::process::Command,
    program: &'a Path,
    limit: Limit,
    sink: S,
    keep_alive: Option<Arc<dyn Send + Sync>>,
}

impl<S: Sink> Process<S> {
    /// Starts `command` (running `program`), its output going to `sink`;
    /// every wait ends at `limit`, when the process is killed.
    pub(crate) fn spawn(
        name: &'static str,
        unit: &'static str,
        command: std::process::Command,
        program: &Path,
        limit: impl Into<Limit>,
        sink: S,
    ) -> Result<Self, Error> {
        Self::spawn_retaining(name, unit, command, program, limit, sink, None)
    }

    pub(crate) fn spawn_retaining(
        name: &'static str,
        unit: &'static str,
        command: std::process::Command,
        program: &Path,
        limit: impl Into<Limit>,
        sink: S,
        keep_alive: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self, Error> {
        let limit = limit.into();
        let watched = matches!(limit, Limit::Stall(_));
        Self::spawn_using(
            name,
            unit,
            Start {
                command,
                program,
                limit,
                sink,
                keep_alive,
            },
            move |stdin, shared| {
                if watched {
                    return write_watched(stdin, shared);
                }
                #[cfg(unix)]
                let pipe = stdin.as_fd().try_clone_to_owned().ok();
                #[cfg(not(unix))]
                let pipe = None;
                let _ = write_frames(stdin, shared, pipe);
            },
        )
    }

    #[cfg(feature = "input-capture")]
    pub(crate) fn spawn_captured(
        name: &'static str,
        command: std::process::Command,
        program: &Path,
        limit: impl Into<Limit>,
        sink: S,
        recording: crate::capture::Recording,
    ) -> Result<Self, Error> {
        Self::spawn_using(
            name,
            "sample blocks",
            Start {
                command,
                program,
                limit: limit.into(),
                sink,
                keep_alive: None,
            },
            move |stdin, shared| {
                let mut recorded = recording.attach(stdin);
                if write_frames(&mut recorded, shared, None)
                    && let Err(e) = recorded.complete()
                {
                    shared.record(Error::new(
                        ErrorKind::Io,
                        format!("completing encoder input capture: {}", e.kind()),
                    ));
                    shared.stop();
                }
            },
        )
    }

    fn spawn_using(
        name: &'static str,
        unit: &'static str,
        start: Start<'_, S>,
        write: impl FnOnce(ChildStdin, &Shared) + Send + 'static,
    ) -> Result<Self, Error> {
        let Start {
            mut command,
            program,
            limit,
            sink,
            keep_alive,
        } = start;
        let mut child = command.spawn().map_err(|e| {
            Error::new(
                ErrorKind::Backend,
                format!("cannot start {name} {}: {e}", program.display()),
            )
        })?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let shared = Arc::new(Shared {
            _keep_alive: keep_alive,
            progress: match &limit {
                Limit::Progress(progress) => Some(progress.clone()),
                _ => None,
            },
            ..Shared::default()
        });
        // From here on the keeper owns the process: every path that gives up
        // tells it to kill.
        let (keeper, orders) = mpsc::channel();
        let slot = Arc::new(Mutex::new(Some(child)));
        {
            let kept = Arc::clone(&slot);
            let shared = Arc::clone(&shared);
            let limit = limit.clone();
            let started = spawn_thread("coreav-encoder-keeper", move || {
                if let Some(child) = kept.lock().ok().and_then(|mut c| c.take()) {
                    keep(child, name, &limit, &orders, &shared);
                }
            });
            if let Err(e) = started {
                if let Some(mut child) = slot.lock().ok().and_then(|mut c| c.take()) {
                    exec::kill_group(&child);
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(e);
            }
        }
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            let _ = keeper.send(());
            return Err(Error::new(ErrorKind::Backend, "encoder pipes missing"));
        };
        let (writer_tx, writer_done) = mpsc::channel();
        let (reader_tx, reader_done) = mpsc::channel();
        let (stderr_tx, stderr_done) = mpsc::channel();
        let started = {
            let shared = Arc::clone(&shared);
            spawn_thread("coreav-encoder-stderr", move || {
                keep_stderr(stderr, &shared);
                let _ = stderr_tx.send(());
            })
        }
        .and_then(|()| {
            let shared = Arc::clone(&shared);
            let writing = coreav_worker::Writing::start();
            spawn_thread("coreav-encoder-writer", move || {
                write(stdin, &shared);
                drop(writing);
                let _ = writer_tx.send(());
            })
        })
        .and_then(|()| {
            let shared = Arc::clone(&shared);
            let keeper = keeper.clone();
            spawn_thread("coreav-encoder-reader", move || {
                let outcome = read_output(stdout, sink, &shared, &keeper);
                let _ = reader_tx.send(outcome);
            })
        });
        if let Err(e) = started {
            shared.stop();
            let _ = keeper.send(());
            return Err(e);
        }
        Ok(Self {
            shared,
            keeper: Some(keeper),
            writer_done,
            reader_done,
            stderr_done,
            name,
            unit,
            limit,
            queued: 0,
            error: None,
        })
    }

    /// Queues one chunk of the input for the writer, waiting while
    /// [`QUEUED_FRAMES`] are queued, at most until the limit.
    pub(crate) fn enqueue(&mut self, chunk: impl Into<Chunk>) -> Result<(), Error> {
        let chunk = chunk.into();
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let outcome = {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(self.fail(Error::new(ErrorKind::Backend, "encoder state lost")));
            };
            loop {
                if queue.stopped {
                    break Err(stopped_reading(self.name));
                }
                if queue.frames.len() < QUEUED_FRAMES {
                    if !queue.waiting() {
                        queue.moved = Some(Instant::now());
                    }
                    queue.frames.push_back(chunk);
                    break Ok(());
                }
                let remaining = self.limit.left(&mut queue);
                if remaining.is_zero() {
                    break Err(self.limit.error(self.name));
                }
                match self
                    .shared
                    .changed
                    .wait_timeout(queue, remaining.min(QUEUE_POLL))
                {
                    Ok((guard, _)) => queue = guard,
                    Err(_) => break Err(Error::new(ErrorKind::Backend, "encoder state lost")),
                }
            }
        };
        match outcome {
            Ok(()) => {
                self.queued += 1;
                self.shared.changed.notify_all();
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// The encode's error once it has stopped, for a caller that waits for
    /// its next chunk.
    pub(crate) fn check(&mut self) -> Result<(), Error> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        if self.shared.queue.lock().is_ok_and(|queue| !queue.stopped) {
            return Ok(());
        }
        Err(self.fail(stopped_reading(self.name)))
    }

    /// Closes the input once every queued chunk is written, takes the rest
    /// of the output, and waits for the process to exit, at most until the
    /// limit. Returns the sink; a process that exited with an error, was
    /// killed or did not read every chunk is an error carrying the end of
    /// its standard error.
    pub(crate) fn finish(self) -> Result<S, Error> {
        self.finish_inner(false).map(|(sink, _)| sink)
    }

    pub(crate) fn finish_with_stderr(self) -> Result<(S, String), Error> {
        self.finish_inner(true)
    }

    fn finish_inner(mut self, diagnostics: bool) -> Result<(S, String), Error> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if let Ok(mut queue) = self.shared.queue.lock() {
            if !queue.waiting() {
                queue.moved = Some(Instant::now());
            }
            queue.input_done = true;
        }
        self.shared.changed.notify_all();
        // The keeper reaps the encoder when it exits, after it has killed
        // what is left of its group, which ends any process that inherited
        // its pipes (and so the writer's and the reader's waits); at the
        // limit it kills it.
        let exit = loop {
            let remaining = self.shared.left(&self.limit);
            let exit = self
                .shared
                .wait_exit(remaining.saturating_add(REPORT_PATIENCE));
            if exit.is_some() || self.shared.left(&self.limit).is_zero() {
                break exit;
            }
        };
        let status = match exit {
            Some(Exit {
                status: Some(status),
                by_itself: true,
            }) => status,
            Some(Exit {
                status: None,
                by_itself: true,
            }) => {
                return Err(self.fail(Error::new(
                    ErrorKind::Backend,
                    format!("cannot read how {} ended", self.name),
                )));
            }
            // Killed: at the limit, or after the sink's error (which
            // `fail` reports first).
            Some(_) => return Err(self.fail(stopped_reading(self.name))),
            None => return Err(self.fail(self.limit.error(self.name))),
        };
        let _ = self.wait(&self.writer_done);
        let outcome = self.wait(&self.reader_done);
        let _ = self
            .stderr_done
            .recv_timeout(REPORT_PATIENCE.min(self.shared.left(&self.limit)));
        if let Some(e) = self.shared.failure() {
            return Err(self.fail(e));
        }
        let (sink, read) = match outcome {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Timeout) => {
                return Err(self.fail(self.limit.error(self.name)));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(self.fail(Error::new(ErrorKind::Backend, "encoder output lost")));
            }
        };
        if !status.success() {
            return Err(self.describe(exit_error(self.name, status)));
        }
        read.map_err(|e| self.describe(e))?;
        let written = self.shared.queue.lock().map_or(0, |q| q.written);
        if written != self.queued {
            return Err(self.describe(Error::new(
                ErrorKind::Backend,
                format!(
                    "{} exited after reading {written} of {} {}",
                    self.name, self.queued, self.unit
                ),
            )));
        }
        Ok((
            sink,
            if diagnostics {
                self.shared.stderr_text()
            } else {
                String::new()
            },
        ))
    }

    /// Waits for what a thread sends when it is `done`, until the limit.
    fn wait<T>(&self, done: &Receiver<T>) -> Result<T, RecvTimeoutError> {
        loop {
            match done.recv_timeout(self.shared.left(&self.limit).min(EXIT_POLL)) {
                Err(RecvTimeoutError::Timeout) if !self.shared.left(&self.limit).is_zero() => {}
                outcome => return outcome,
            }
        }
    }

    /// Ends the encode with `error`: stops the writer, kills the encoder,
    /// and adds how it ended and the end of its messages. The recorded cause
    /// wins (the sink's error or the limit), then the encoder's own failing
    /// exit.
    fn fail(&mut self, error: Error) -> Error {
        let failed = self.shared.wait_exit(Duration::ZERO).is_some_and(|exit| {
            exit.by_itself && exit.status.is_some_and(|status| !status.success())
        });
        if error.kind == ErrorKind::Timeout && !failed {
            self.shared.record(error.clone());
        }
        self.shared.stop();
        // A failed write usually means the encoder is exiting: its pipes
        // close before the system reports the exit. Give the keeper a few
        // polls to see it, so the error carries the encoder's status rather
        // than the write's.
        if error.kind == ErrorKind::Backend && self.shared.failure().is_none() {
            let _ = self.shared.wait_exit(EXIT_SETTLE);
        }
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.send(());
        }
        let exit = self.shared.wait_exit(REPORT_PATIENCE);
        let error = match self.shared.failure() {
            // The sink's own error says what went wrong.
            Some(first) if first.kind != ErrorKind::Timeout => first,
            limit => {
                let error = match (limit, exit) {
                    (Some(limit), _) => limit,
                    (
                        None,
                        Some(Exit {
                            status: Some(status),
                            by_itself: true,
                        }),
                    ) if !status.success() => exit_error(self.name, status),
                    (None, _) => error,
                };
                let _ = self.stderr_done.recv_timeout(REPORT_PATIENCE);
                self.describe(error)
            }
        };
        self.error = Some(error.clone());
        error
    }

    /// `error` with the end of the encoder's standard error.
    fn describe(&self, error: Error) -> Error {
        let stderr = self.shared.stderr_text();
        if stderr.is_empty() || error.message.contains(&stderr) {
            return error;
        }
        Error::new(error.kind, format!("{}: {stderr}", error.message))
    }
}

impl<S: Sink> Drop for Process<S> {
    /// Stops the writer, tells the keeper to kill the encoder, and waits up
    /// to [`REPORT_PATIENCE`] for the writer to end: `exec` restores
    /// `SIGPIPE`'s default action, so a write to the killed encoder during
    /// it would end the process.
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.send(());
        }
        let _ = self.writer_done.recv_timeout(REPORT_PATIENCE);
    }
}

/// Whether `path` names a file by its path (it has a separator: a `/`, or
/// on Windows a `/` or `\`), not a name to search for.
pub(crate) fn is_path(path: &Path) -> bool {
    has_separator(path.as_os_str().as_encoded_bytes(), cfg!(windows))
}

/// Whether `path` has a separator, `\` being one when `windows`.
fn has_separator(path: &[u8], windows: bool) -> bool {
    path.iter().any(|&b| b == b'/' || (windows && b == b'\\'))
}

fn stopped_reading(name: &str) -> Error {
    Error::new(
        ErrorKind::Backend,
        format!("{name} stopped reading its input"),
    )
}

pub(crate) fn timeout() -> Error {
    Error::new(ErrorKind::Timeout, "encoding took too long")
}

/// The error for an encoder that exited with `status`. (The CPU limit is
/// set as both the soft and the hard limit, so reaching it is a `SIGKILL`,
/// not told apart from other kills.)
fn exit_error(name: &str, status: ExitStatus) -> Error {
    Error::new(ErrorKind::Backend, format!("{name} failed ({status})"))
}

/// Owns the encoder process (`docs/design/transcode.md`, "Sandbox"). It
/// looks every [`EXIT_POLL`] whether the encoder has exited; when it has,
/// or at the limit, or when told, it kills the encoder's process group
/// and only then reaps it, so the group's id cannot have been reused, and
/// records how it ended ([`Shared::ended`]), which stops the session.
fn keep(mut child: Child, name: &str, limit: &Limit, orders: &Receiver<()>, shared: &Shared) {
    let mut stopped_at = None;
    loop {
        let remaining = shared.left(limit);
        if remaining.is_zero() {
            if !exec::has_exited(&mut child) {
                shared.record(limit.error(name));
            }
            if !matches!(limit, Limit::Deadline(_)) {
                // What the kill empties is not taken.
                shared.stop();
            }
            break;
        }
        match orders.recv_timeout(remaining.min(EXIT_POLL)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if exec::has_exited(&mut child) {
            // What is left of the group (a process that inherited the
            // pipes) ends with it.
            exec::kill_group(&child);
            let status = child.wait().ok();
            shared.ended(Exit {
                status,
                by_itself: true,
            });
            return;
        }
        if shared.queue.lock().is_ok_and(|queue| queue.stopped)
            && stopped_at.get_or_insert_with(Instant::now).elapsed() >= EXIT_SETTLE
        {
            break;
        }
    }
    let exited = exec::has_exited(&mut child);
    exec::kill_group(&child);
    let _ = child.kill();
    let status = child.wait().ok();
    // An encoder that was already exiting when it was killed (its pipes
    // closed, its exit not yet reported) keeps its own status: only the kill
    // ends a process with `SIGKILL`.
    let by_itself = exited || status.is_some_and(|s| !killed(s));
    shared.ended(Exit { status, by_itself });
}

/// Whether `status` is that of a process ended by `SIGKILL`, the keeper's
/// kill (or another that cannot be told apart from it).
#[cfg(unix)]
fn killed(status: ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(9)
}

/// Without signals, every status after a kill counts as the kill's.
#[cfg(not(unix))]
fn killed(_: ExitStatus) -> bool {
    true
}

/// One write to the encoder's input: bytes, or a frame's planes packed
/// after a header.
#[derive(Debug)]
pub(crate) enum Chunk {
    Bytes(Vec<u8>),
    Frame { head: Vec<u8>, pixels: Pixels },
}

impl From<Vec<u8>> for Chunk {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}

impl Chunk {
    /// The chunk with `header` written before it.
    fn after(self, header: Vec<u8>) -> Self {
        match self {
            Self::Bytes(bytes) => Self::Bytes([header, bytes].concat()),
            Self::Frame { head, pixels } => Self::Frame {
                head: [header, head].concat(),
                pixels,
            },
        }
    }

    /// Writes the chunk, a frame's planes in order with their rows packed:
    /// straight from a picture whose rows are, else gathered through
    /// `buffer` (a picture in shared memory is read only by copying out).
    pub(crate) fn write_to(
        &self,
        out: &mut impl Write,
        buffer: &mut Vec<u8>,
        pipe: Option<&Pipe>,
    ) -> io::Result<()> {
        let (head, pixels) = match self {
            Self::Bytes(bytes) => return out.write_all(bytes),
            Self::Frame { head, pixels } => (head, pixels),
        };
        out.write_all(head)?;
        #[cfg(unix)]
        if let (Pixels::Shared(picture), Some(pipe)) = (pixels, pipe) {
            out.flush()?;
            if picture.memory.write_to_pipe(pipe.as_fd())? {
                return Ok(());
            }
        }
        #[cfg(not(unix))]
        let _ = pipe;
        if buffer.is_empty() {
            buffer.resize(WRITE_BUFFER, 0);
        }
        match pixels {
            Pixels::Cpu(picture) => write_picture(out, picture, buffer),
            Pixels::Shared(picture) => {
                let mut at = 0;
                loop {
                    let n = picture
                        .memory
                        .read_packed(at, buffer)
                        .ok_or_else(|| io::Error::other("a frame outside its shared memory"))?;
                    if n == 0 {
                        return Ok(());
                    }
                    out.write_all(buffer.get(..n).unwrap_or_default())?;
                    at += n;
                }
            }
            Pixels::Cuda(_) => Err(io::Error::other("a frame in device memory")),
        }
    }
}

/// Bytes of the writer's buffer for rows it gathers: a few times the pipe's
/// own buffer, and small enough to stay in a core's cache.
const WRITE_BUFFER: usize = 1 << 20;

#[cfg(unix)]
type Pipe = OwnedFd;
#[cfg(not(unix))]
type Pipe = ();

/// Writes `picture`'s planes with their rows packed: each plane whose rows
/// are packed in one write, the rows of the others gathered in `buffer`.
fn write_picture(out: &mut impl Write, picture: &Picture, buffer: &mut [u8]) -> io::Result<()> {
    for (index, plane) in picture.planes().iter().enumerate() {
        let (rows, row_bytes) = picture
            .plane_rows(index)
            .ok_or_else(|| io::Error::other("a plane without rows"))?;
        if plane.stride() == row_bytes {
            let data = rows
                .checked_mul(row_bytes)
                .and_then(|len| plane.data().get(..len))
                .ok_or_else(|| io::Error::other("a plane shorter than its rows"))?;
            out.write_all(data)?;
            continue;
        }
        let mut filled = 0;
        for row in picture.rows(index) {
            if filled + row.len() > buffer.len() {
                out.write_all(buffer.get(..filled).unwrap_or_default())?;
                filled = 0;
            }
            match buffer.get_mut(filled..filled + row.len()) {
                Some(target) => {
                    target.copy_from_slice(row);
                    filled += row.len();
                }
                None => out.write_all(row)?,
            }
        }
        out.write_all(buffer.get(..filled).unwrap_or_default())?;
    }
    Ok(())
}

/// Writes the queued frames to the encoder's input until the queue is
/// done and empty, or a write fails, or the encode stops; then closes the
/// input. A frame is dropped only after its write, so a frame lent in the
/// decoder's shared memory goes back to it then.
fn write_frames(mut stdin: impl Write, shared: &Shared, pipe: Option<Pipe>) -> bool {
    let mut buffer = Vec::new();
    loop {
        let frame = {
            let Ok(mut queue) = shared.queue.lock() else {
                return false;
            };
            loop {
                if queue.stopped {
                    return false;
                }
                if let Some(frame) = queue.frames.pop_front() {
                    queue.writing = true;
                    break frame;
                }
                if queue.input_done {
                    // Dropping `stdin` closes the encoder's input.
                    return true;
                }
                match shared.changed.wait_timeout(queue, QUEUE_POLL) {
                    Ok((guard, _)) => queue = guard,
                    Err(_) => return false,
                }
            }
        };
        shared.changed.notify_all();
        let written = frame
            .write_to(&mut stdin, &mut buffer, pipe.as_ref())
            .and_then(|()| stdin.flush());
        drop(frame);
        if written.is_err() {
            shared.stop();
            return false;
        }
        if let Ok(mut queue) = shared.queue.lock() {
            queue.written += 1;
            queue.writing = false;
            shared.moved(&mut queue);
        }
    }
}

/// [`write_frames`] for an encoder whose [`Limit::Stall`] counts every byte
/// it takes. The input is closed only once it is empty, as nothing says what
/// a closed one still holds.
fn write_watched(stdin: ChildStdin, shared: &Shared) {
    #[cfg(unix)]
    if let (Ok(mut input), Ok(watched)) = (shared.input.lock(), stdin.as_fd().try_clone_to_owned())
    {
        *input = Some(watched.into());
    }
    let whole = write_frames(Watched { stdin, shared }, shared, None);
    while whole
        && shared.unread().is_some_and(|bytes| bytes > 0)
        && shared.queue.lock().is_ok_and(|queue| !queue.stopped)
    {
        std::thread::sleep(DRAIN_POLL);
    }
    shared.fed();
    #[cfg(unix)]
    if let Ok(mut input) = shared.input.lock() {
        *input = None;
    }
}

/// A watched encoder's input.
struct Watched<'a> {
    stdin: ChildStdin,
    shared: &'a Shared,
}

impl Write for Watched<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let taken = self
            .stdin
            .write(bytes.get(..WATCHED_WRITE).unwrap_or(bytes))?;
        self.shared.fed();
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.flush()
    }
}

/// Hands the encoder's output to `sink` until it ends. A sink error is
/// recorded, stops the writer and kills the encoder.
fn read_output<S: Sink>(
    mut stdout: ChildStdout,
    mut sink: S,
    shared: &Shared,
    keeper: &Sender<()>,
) -> (S, Result<(), Error>) {
    let mut buf = vec![0u8; READ_CHUNK];
    let result = loop {
        match stdout.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                let Some(bytes) = buf.get(..n) else {
                    break Err(Error::new(ErrorKind::Backend, "short read"));
                };
                shared.output(true);
                let taken = sink.write(bytes);
                shared.output(false);
                match taken {
                    Ok(true) => shared.progressed(),
                    Ok(false) => {}
                    Err(e) => {
                        shared.record(e.clone());
                        shared.stop();
                        let _ = keeper.send(());
                        break Err(e);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                break Err(Error::new(
                    ErrorKind::Io,
                    format!("reading the encoder's output: {e}"),
                ));
            }
        }
    };
    (sink, result)
}

/// Reads the encoder's standard error to its end, keeping the last
/// [`KEPT_STDERR`] bytes (up to twice that between trims).
fn keep_stderr(mut stderr: ChildStderr, shared: &Shared) {
    let mut buf = [0u8; 4096];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if let (Ok(mut kept), Some(chunk)) = (shared.stderr.lock(), buf.get(..n)) {
                    kept.extend_from_slice(chunk);
                    if kept.len() > 2 * KEPT_STDERR {
                        let cut = kept.len() - KEPT_STDERR;
                        kept.drain(..cut);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use coreav_frame::{Plane, SharedMemory, SharedPicture};

    use super::*;

    struct Packed(Vec<u8>);

    impl SharedMemory for Packed {
        fn read_packed(&self, at: usize, out: &mut [u8]) -> Option<usize> {
            let rest = self.0.get(at..)?;
            let n = rest.len().min(out.len());
            out.get_mut(..n)?.copy_from_slice(rest.get(..n)?);
            Some(n)
        }
    }

    #[test]
    fn time_in_which_the_process_did_not_run_does_not_count() {
        let ago = |seconds| Instant::now().checked_sub(Duration::from_secs(seconds));
        for (moved, looked, spent) in [(7, 5, 2), (7, 0, 7), (5, 5, 0)] {
            let mut queue = Queue {
                writing: true,
                moved: ago(moved),
                looked: ago(looked),
                ..Queue::default()
            };
            for _ in 0..2 {
                let left = Limit::Stall(Duration::from_secs(100)).left(&mut queue);
                assert_eq!(left.as_secs_f64().round(), f64::from(100 - spent));
            }
        }
    }

    #[test]
    fn stopping_an_encoder_returns_its_queued_decoder_frames() {
        let shared = Shared::default();
        let leases: Vec<_> = (0..QUEUED_FRAMES)
            .map(|_| {
                let memory = Arc::new(Packed(vec![0; 6]));
                let lease = Arc::downgrade(&memory);
                shared.queue.lock().unwrap().frames.push_back(Chunk::Frame {
                    head: Vec::new(),
                    pixels: Pixels::Shared(SharedPicture {
                        width: 2,
                        height: 2,
                        format: PixelFormat::YUV420P,
                        memory,
                    }),
                });
                lease
            })
            .collect();
        assert!(leases.iter().all(|lease| lease.upgrade().is_some()));
        shared.ended(Exit {
            status: None,
            by_itself: true,
        });
        assert!(
            leases.iter().all(|lease| lease.upgrade().is_none()),
            "a stopped encoder must return every queued decoder slot"
        );
        shared.stop();
    }

    #[test]
    #[cfg(all(unix, feature = "svt-av1"))]
    fn process_threads_keep_the_private_spool_owner_after_caller_drop() {
        struct BlockedSink {
            entered: Option<Sender<()>>,
            release: Receiver<()>,
        }
        impl Sink for BlockedSink {
            fn write(&mut self, _: &[u8]) -> Result<bool, Error> {
                if let Some(entered) = self.entered.take() {
                    entered
                        .send(())
                        .map_err(|_| Error::new(ErrorKind::Backend, "fixture caller ended"))?;
                    self.release
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| {
                            Error::new(ErrorKind::Timeout, "fixture sink was not released")
                        })?;
                }
                Ok(true)
            }
        }
        let dir = std::env::temp_dir().join(format!("coreav-spool-owner-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let output = dir.join("output.mp4");
        let path = dir.join(format!(".output.mp4.coreav-{}.spool", std::process::id()));
        let spool = Arc::new(crate::pipeline::Spool::create(&output, "spool").unwrap());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let program = Path::new("/bin/sh");
        let command = exec::direct_command(
            program,
            &["-c".into(), "printf x; exec /bin/sleep 30".into()],
        );
        let process = Process::spawn_retaining(
            "synthetic-owner",
            "records",
            command,
            program,
            Instant::now() + Duration::from_secs(5),
            BlockedSink {
                entered: Some(entered_tx),
                release: release_rx,
            },
            Some(spool.clone()),
        )
        .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(spool);
        drop(process);
        assert!(
            path.exists(),
            "the reader still owns the private spool lifetime"
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !path.exists(),
            "all process actors must release the spool owner"
        );
        std::fs::remove_dir(&dir).unwrap();
    }

    /// An encode of `chunks` MiB by a shell that runs `script`, ended by a
    /// second without progress.
    #[cfg(unix)]
    fn watched_encode(script: &str, chunks: usize) -> (Duration, Result<(), Error>) {
        watched_output(script, chunks, |bytes| bytes.contains(&b'\n'))
    }

    /// [`watched_encode`], where output is complete as `whole` says.
    #[cfg(unix)]
    fn watched_output(
        script: &str,
        chunks: usize,
        whole: fn(&[u8]) -> bool,
    ) -> (Duration, Result<(), Error>) {
        let program = Path::new("/bin/sh");
        let limit = TimeLimit::Progress(Progress::new(Duration::from_secs(1)).unwrap());
        let started = Instant::now();
        let mut process = Process::spawn(
            "a stand-in",
            "blocks",
            exec::direct_command(program, &["-c".into(), script.into()]),
            program,
            limit,
            move |bytes: &[u8]| Ok(whole(bytes)),
        )
        .unwrap();
        let ended = (0..chunks)
            .try_for_each(|_| process.enqueue(vec![0; 1 << 20]))
            .and_then(|()| process.finish().map(|_| ()));
        (started.elapsed(), ended)
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_encoder_goes_on_and_one_without_progress_ends() {
        let slow = "for i in 1 2 3 4 5 6; do head -c 1048576 >/dev/null; sleep 0.4; done";
        let (time, ended) = watched_encode(slow, 6);
        assert!(ended.is_ok(), "{ended:?}");
        assert!(time > Duration::from_secs(2), "{time:?}");
        let answers = "cat >/dev/null; for i in 1 2 3 4 5 6; do echo; sleep 0.4; done";
        let (time, ended) = watched_encode(answers, 1);
        assert!(ended.is_ok(), "{ended:?}");
        assert!(time > Duration::from_secs(2), "{time:?}");
        for hangs in ["exec sleep 60", "cat >/dev/null; exec sleep 60"] {
            let (time, ended) = watched_encode(hangs, 6);
            let error = ended.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Timeout, "{hangs}: {error}");
            assert!(time < Duration::from_secs(30), "{hangs}: {time:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_that_completes_nothing_is_no_progress() {
        let zeros = "i=0; while [ $i -lt 60 ]; do printf '\\000'; sleep 0.2; i=$((i+1)); done";
        for script in [zeros.to_owned(), format!("cat >/dev/null; {zeros}")] {
            let (time, ended) = watched_encode(&script, 6);
            let error = ended.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Timeout, "{script}: {error}");
            assert!(time < Duration::from_secs(30), "{script}: {time:?}");
        }
    }

    /// The error of a session whose encoder runs `script` once it has the first
    /// byte of its input. `sink` takes its output once the encoder has ended if
    /// `late`, else at once, and the caller asks once the sink is done and the
    /// limit has passed.
    #[cfg(unix)]
    fn ends(script: &str, late: bool, sink: fn(&TimeLimit) -> Result<bool, Error>) -> Error {
        let program = Path::new("/bin/sh");
        let waits = format!("head -c 1 >/dev/null; {script}");
        let limit = TimeLimit::progress(Duration::from_secs(1)).unwrap();
        let clock = limit.clone();
        let (go, wait) = mpsc::channel::<()>();
        let mut process = Process::spawn(
            "a stand-in",
            "blocks",
            exec::direct_command(program, &["-c".into(), waits.into()]),
            program,
            limit.clone(),
            move |_: &[u8]| {
                if late {
                    let _ = wait.recv();
                }
                sink(&clock)
            },
        )
        .unwrap();
        process.enqueue(vec![0; 1]).unwrap();
        assert!(process.shared.wait_exit(Duration::from_secs(30)).is_some());
        while !limit.reached() {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(go);
        let sink = process.reader_done.recv_timeout(Duration::from_secs(30));
        assert!(sink.is_ok());
        process.finish().err().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn the_first_cause_decides_how_an_encode_ends() {
        let moves = |clock: &TimeLimit| {
            clock.moved();
            Ok(true)
        };
        let fails = |_: &TimeLimit| Err(Error::new(ErrorKind::InvalidData, "the sink"));
        let hangs = "echo; exec sleep 60";
        let closed = "echo; cat >/dev/null; exit 3";
        for (script, late, sink, wanted) in [
            (
                hangs,
                true,
                moves as fn(&TimeLimit) -> _,
                ErrorKind::Timeout,
            ),
            (hangs, true, fails, ErrorKind::Timeout),
            (closed, true, fails, ErrorKind::Timeout),
            (closed, true, moves, ErrorKind::Timeout),
            (hangs, false, fails, ErrorKind::InvalidData),
            ("exit 3", false, moves, ErrorKind::Backend),
        ] {
            let error = ends(script, late, sink);
            assert_eq!(error.kind, wanted, "{script}, {late}: {error}");
            if script == "exit 3" {
                assert!(error.message.contains("exit status: 3"), "{error}");
            }
        }
    }

    #[test]
    fn the_processor_time_of_a_watched_encoder_follows_the_processors() {
        let limit = Limit::Progress(Progress::new(Duration::from_secs(3600)).unwrap());
        for processors in [1, 2, 18] {
            assert_eq!(limit.cpu_seconds_on(processors), 604_800 * processors);
        }
        assert_eq!(
            Limit::Stall(Duration::from_secs(3600)).cpu_seconds_on(18),
            86_400
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_encoder_waits_for_its_writer() {
        let program = Path::new("/bin/sleep");
        let (ended, writer) = mpsc::channel();
        let mut process = Process::spawn_using(
            "synthetic-reader",
            "blocks",
            Start {
                command: exec::direct_command(program, &["30".into()]),
                program,
                limit: Limit::Deadline(Instant::now() + Duration::from_secs(20)),
                sink: |_: &[u8]| Ok(true),
                keep_alive: None,
            },
            move |stdin, shared| {
                write_frames(stdin, shared, None);
                std::thread::sleep(Duration::from_millis(50));
                ended.send(()).unwrap();
            },
        )
        .unwrap();
        process.enqueue(vec![0; 4 << 20]).unwrap();
        drop(process);
        assert_eq!(writer.try_recv(), Ok(()));
    }

    #[test]
    fn a_frame_goes_out_packed_from_either_memory_through_any_buffer() {
        let (width, height, format) = (5, 3, PixelFormat::YUV420P);
        let planes = (0..format.plane_count())
            .map(|index| {
                let (_, rows) = format.plane_size(index, width, height).unwrap();
                let stride = format.row_bytes(index, width, height).unwrap() + 3;
                let data = (0..stride * rows as usize)
                    .map(|b| u8::try_from((b * 7 + index) % 256).unwrap())
                    .collect();
                Plane::new(data, stride)
            })
            .collect();
        let picture = Picture::new(width, height, format, planes).unwrap();
        let mut expected = b"head".to_vec();
        picture.write_packed(&mut expected).unwrap();
        let shared = SharedPicture {
            width,
            height,
            format,
            memory: Arc::new(Packed(expected.get(4..).unwrap().to_vec())),
        };
        for size in [1, 4, 7, WRITE_BUFFER] {
            for pixels in [Pixels::Cpu(picture.clone()), Pixels::Shared(shared.clone())] {
                let mut out = Vec::new();
                Chunk::Frame {
                    head: b"head".to_vec(),
                    pixels,
                }
                .write_to(&mut out, &mut vec![0; size], None)
                .unwrap();
                assert_eq!(out, expected, "{size}");
            }
        }
    }

    #[test]
    fn a_windows_absolute_path_names_a_file_on_windows() {
        assert!(has_separator(br"C:\ffmpeg\bin\ffmpeg.exe", true));
        assert!(has_separator(br"\\server\share\ffmpeg.exe", true));
        assert!(has_separator(b"C:/ffmpeg/bin/ffmpeg.exe", true));
        assert!(!has_separator(b"ffmpeg.exe", true));
        assert!(!has_separator(br"C:\ffmpeg\bin\ffmpeg.exe", false));
        assert!(has_separator(b"/usr/bin/ffmpeg", false));
        assert!(!has_separator(b"ffmpeg", false));
    }

    fn settings() -> EncoderSettings {
        EncoderSettings::new(
            1920,
            1080,
            PixelFormat::YUV420P,
            FrameRate {
                num: 30_000,
                den: 1001,
            },
        )
    }

    fn split(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn x264_command_line() {
        let s = settings();
        assert_eq!(
            x264_args(&s).unwrap(),
            split(
                "--demuxer raw --input-csp i420 --output-csp i420 --input-depth 8 \
                 --output-depth 8 --input-res 1920x1080 --fps 30000/1001 \
                 --preset medium --crf 23 --log-level error --no-progress --muxer raw \
                 --output - -"
            )
        );
        let s = EncoderSettings {
            format: PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 10,
            },
            color: ColorInfo {
                primaries: Some(9),
                transfer: Some(16),
                matrix: Some(9),
                full_range: Some(true),
                chroma_location: None,
            },
            sample_aspect: Some((20, 22)),
            preset: "veryfast".into(),
            rate: RateControl::Bitrate(1000),
            threads: Some(4),
            keyint: Some(50),
            min_keyint: Some(5),
            ..settings()
        };
        assert_eq!(
            x264_args(&s).unwrap(),
            split(
                "--demuxer raw --input-csp i422 --output-csp i422 --input-depth 10 \
                 --output-depth 10 --input-res 1920x1080 --fps 30000/1001 \
                 --colorprim bt2020 --transfer smpte2084 --colormatrix bt2020nc \
                 --input-range pc --range pc --sar 10:11 --preset veryfast \
                 --bitrate 1000 --threads 4 --keyint 50 --min-keyint 5 --log-level error \
                 --no-progress --muxer raw --output - -"
            )
        );
    }

    #[test]
    fn ffmpeg_command_line() {
        let s = settings();
        assert_eq!(
            ffmpeg_args(&s).unwrap(),
            split(
                "-nostdin -hide_banner -loglevel error -nostats -f rawvideo -pix_fmt yuv420p \
                 -video_size 1920x1080 -framerate 30000/1001 -i pipe:0 -map 0:v:0 \
                 -fps_mode passthrough -c:v libx264 -preset medium -crf 23 -f h264 pipe:1"
            )
        );
        let s = EncoderSettings {
            format: PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 10,
            },
            color: ColorInfo {
                primaries: Some(22),
                transfer: Some(4),
                matrix: Some(14),
                full_range: Some(false),
                chroma_location: None,
            },
            sample_aspect: Some((4095, 4096)),
            rate: RateControl::Crf(18.5),
            threads: Some(2),
            keyint: Some(300),
            min_keyint: Some(30),
            ..settings()
        };
        assert_eq!(
            ffmpeg_args(&s).unwrap(),
            split(
                "-nostdin -hide_banner -loglevel error -nostats -f rawvideo \
                 -pix_fmt yuv444p10le -video_size 1920x1080 -framerate 30000/1001 \
                 -color_trc gamma22 -colorspace ictcp \
                 -color_range tv -i pipe:0 -map 0:v:0 -fps_mode passthrough -c:v libx264 \
                 -preset medium -crf 18.5 -vf setsar=4095/4096:max=65535 -threads 2 \
                 -g 300 -keyint_min 30 -f h264 pipe:1"
            )
        );
        // Primaries 22 are signalled by neither program.
        let x = x264_args(&s).unwrap();
        assert!(!x.contains(&"--colorprim".to_owned()), "{x:?}");
        assert!(x.contains(&"ICtCp".to_owned()));
    }

    #[test]
    fn shapes_are_shortened_to_the_closest_ratio() {
        for (shape, expected) in [
            ((10, 11), Some((10, 11))),
            ((8192, 6144), Some((4, 3))),
            ((5000, 4999), Some((4096, 4095))),
            ((17_271, 17_264), Some((2467, 2466))),
            ((1, 5000), Some((1, 4096))),
            ((1, 9000), None),
        ] {
            assert_eq!(shortened(shape), expected, "{shape:?}");
        }
    }

    #[test]
    fn profiles_and_levels_are_passed_as_they_are() {
        let held = |format, profile, level| EncoderSettings {
            format,
            constraints: Constraints {
                profile,
                level,
                shape: PixelShape::File,
                exact_rate: false,
                ffmpeg_rates: false,
            },
            ..settings()
        };
        let s = held(PixelFormat::YUV420P, Some(Profile::Baseline), Some(30));
        let has = |args: Vec<String>, wanted: &str| args.join(" ").contains(wanted);
        assert!(has(
            x264_args(&s).unwrap(),
            " --profile baseline --level 30 "
        ));
        assert!(has(
            ffmpeg_args(&s).unwrap(),
            " -profile:v baseline -level:v 30 "
        ));
        assert!(x264_args(&held(PixelFormat::YUV420P, None, Some(33))).is_err());
        let deep = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: 10,
        };
        assert!(x264_args(&held(deep, Some(Profile::High), None)).is_err());
        assert!(x264_args(&held(deep, None, Some(30))).is_ok());
    }

    #[test]
    fn the_frames_times_replace_the_rate() {
        let s = EncoderSettings {
            timing: Timing::Timestamps {
                num: 1,
                den: 12_800,
                interval: None,
                timecodes: Some(PathBuf::from("/tmp/x/.out.mp4.coreav-1.timecodes")),
            },
            ..settings()
        };
        assert_eq!(
            x264_args(&s).unwrap(),
            split(
                "--demuxer raw --input-csp i420 --output-csp i420 --input-depth 8 \
                 --output-depth 8 --input-res 1920x1080 \
                 --tcfile-in /tmp/x/.out.mp4.coreav-1.timecodes \
                 --preset medium --crf 23 --log-level error --no-progress --muxer raw \
                 --output - -"
            )
        );
        assert_eq!(
            ffmpeg_args(&s).unwrap(),
            split(
                "-nostdin -hide_banner -loglevel error -nostats -f matroska -i pipe:0 \
                 -map 0:v:0 -fps_mode passthrough -c:v libx264 -preset medium -crf 23 \
                 -f h264 pipe:1"
            )
        );
        // x264 needs the file; a time base of 0 is refused.
        let no_file = EncoderSettings {
            timing: Timing::Timestamps {
                num: 1,
                den: 12_800,
                interval: None,
                timecodes: None,
            },
            ..settings()
        };
        assert!(x264_args(&no_file).is_err());
        assert!(ffmpeg_args(&no_file).is_ok());
        let zero = EncoderSettings {
            timing: Timing::Timestamps {
                num: 0,
                den: 12_800,
                interval: None,
                timecodes: None,
            },
            ..settings()
        };
        assert!(zero.validate().is_err());
    }

    #[test]
    fn bit_rates_spent_as_ffmpeg_does_leave_the_parameter_sets_out() {
        let with = |ffmpeg_rates, rate, even_rate| EncoderSettings {
            timing: Timing::Timestamps {
                num: 1,
                den: 12_800,
                interval: None,
                timecodes: Some(PathBuf::from("times")),
            },
            constraints: Constraints {
                ffmpeg_rates,
                ..Constraints::default()
            },
            rate,
            even_rate,
            ..settings()
        };
        let film = Some(FrameRate { num: 24, den: 1 });
        let has = |args: Result<Vec<String>, Error>, wanted: &str| {
            args.unwrap().join(" ").contains(wanted)
        };
        let global = "-flags:v +global_header -bsf:v dump_extra=freq=keyframe -f h264";
        for (rate, apart) in [
            (RateControl::Bitrate(300), true),
            (RateControl::Crf(23.0), false),
        ] {
            for (even_rate, input) in [(film, "--fps 24/1"), (None, "--tcfile-in times")] {
                let s = with(true, rate, even_rate);
                assert!(has(x264_args(&s), input) && has(x264_args(&s), "--muxer mkv"));
                assert_eq!(has(ffmpeg_args(&s), global), apart);
            }
            let s = with(false, rate, film);
            assert!(has(x264_args(&s), "--tcfile-in times"));
            assert!(has(x264_args(&s), "--muxer raw"));
            assert!(!has(ffmpeg_args(&s), "global_header"));
        }
        // Raw frames have a rate and no times.
        for (ffmpeg_rates, output) in [(true, "--muxer mkv"), (false, "--muxer raw")] {
            let s = EncoderSettings {
                timing: Timing::Constant,
                ..with(ffmpeg_rates, RateControl::Crf(23.0), None)
            };
            assert!(has(x264_args(&s), "--fps ") && has(x264_args(&s), output));
            assert!(!has(ffmpeg_args(&s), "global_header"));
        }
    }

    #[test]
    fn timecode_files() {
        let mut out = Vec::new();
        write_timecodes(&mut out, &[1024, 1536, 3072, 3073], 1, 12_800).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "# timecode format v2\n0.000000\n40.000000\n160.000000\n160.078125\n"
        );
        // 1/90,000 s ticks: rounded to the nanosecond.
        let mut out = Vec::new();
        write_timecodes(&mut out, &[0, 3003, 6006], 1, 90_000).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "# timecode format v2\n0.000000\n33.366667\n66.733333\n"
        );
        assert!(write_timecodes(&mut Vec::new(), &[0, 0], 1, 1000).is_err());
        assert!(write_timecodes(&mut Vec::new(), &[0, 1], 0, 1000).is_err());
    }

    #[test]
    fn unknown_code_points_are_not_signalled() {
        let s = EncoderSettings {
            color: ColorInfo {
                primaries: Some(2),
                transfer: Some(200),
                matrix: None,
                full_range: None,
                chroma_location: None,
            },
            ..settings()
        };
        assert_eq!(x264_args(&s).unwrap(), x264_args(&settings()).unwrap());
        assert_eq!(ffmpeg_args(&s).unwrap(), ffmpeg_args(&settings()).unwrap());
    }

    #[test]
    fn settings_are_checked() {
        let bad = [
            EncoderSettings {
                format: PixelFormat::SemiPlanar { depth: 8 },
                ..settings()
            },
            EncoderSettings {
                format: PixelFormat::Yuv {
                    chroma: Chroma::Mono,
                    depth: 8,
                },
                ..settings()
            },
            EncoderSettings {
                format: PixelFormat::Yuv {
                    chroma: Chroma::Cs420,
                    depth: 12,
                },
                ..settings()
            },
            EncoderSettings {
                format: PixelFormat::Gbr { depth: 8 },
                ..settings()
            },
            EncoderSettings {
                width: 1919,
                ..settings()
            },
            EncoderSettings {
                height: 1081,
                ..settings()
            },
            EncoderSettings {
                width: 16_386,
                ..settings()
            },
            EncoderSettings {
                frame_rate: FrameRate { num: 25, den: 0 },
                ..settings()
            },
            EncoderSettings {
                preset: "--help".into(),
                ..settings()
            },
            EncoderSettings {
                rate: RateControl::Crf(52.0),
                ..settings()
            },
            EncoderSettings {
                rate: RateControl::Crf(f32::NAN),
                ..settings()
            },
            EncoderSettings {
                rate: RateControl::Bitrate(0),
                ..settings()
            },
            EncoderSettings {
                rate: RateControl::Bitrate(MAX_BITRATE + 1),
                ..settings()
            },
            EncoderSettings {
                threads: Some(0),
                ..settings()
            },
            EncoderSettings {
                keyint: Some(0),
                ..settings()
            },
            EncoderSettings {
                keyint: Some(MAX_KEYINT + 1),
                ..settings()
            },
            EncoderSettings {
                min_keyint: Some(0),
                ..settings()
            },
            EncoderSettings {
                min_keyint: Some(26),
                ..settings()
            },
            EncoderSettings {
                keyint: Some(49),
                min_keyint: Some(5),
                ..settings()
            },
            EncoderSettings {
                sample_aspect: Some((65_536, 1)),
                ..settings()
            },
            EncoderSettings {
                sample_aspect: Some((0, 1)),
                ..settings()
            },
        ];
        for s in bad {
            assert!(s.validate().is_err(), "{s:?}");
            assert!(x264_args(&s).is_err() && ffmpeg_args(&s).is_err(), "{s:?}");
        }
        // 4:2:2 needs an even width only; 4:4:4 neither.
        let y422 = EncoderSettings {
            height: 1081,
            format: PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 8,
            },
            ..settings()
        };
        assert!(y422.validate().is_ok());
        let y444 = EncoderSettings {
            width: 1919,
            height: 1081,
            format: PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 10,
            },
            ..settings()
        };
        assert!(y444.validate().is_ok());
        assert_eq!(y444.frame_bytes().unwrap(), 1919 * 1081 * 3 * 2);
        assert_eq!(settings().frame_bytes().unwrap(), 1920 * 1080 * 3 / 2);
        // A ratio that reduces into 16 bits is fine, reduced.
        let reduced = EncoderSettings {
            sample_aspect: Some((131_070, 131_068)),
            ..settings()
        };
        assert!(
            x264_args(&reduced)
                .unwrap()
                .contains(&"65535:65534".to_owned())
        );
        assert!(
            ffmpeg_args(&reduced)
                .unwrap()
                .contains(&"setsar=65535/65534:max=65535".to_owned())
        );
    }

    #[test]
    fn x264_runs_without_huge_pages_on_samples_of_more_than_8_bits() {
        let x264 = EncoderProgram::X264(PathBuf::from("/opt/x264"));
        let ffmpeg = EncoderProgram::Ffmpeg(PathBuf::from("/opt/ffmpeg"));
        for chroma in [Chroma::Cs420, Chroma::Cs422, Chroma::Cs444] {
            let at = |depth| PixelFormat::Yuv { chroma, depth };
            assert_eq!(x264.huge_pages(at(10)), HugePages::Off);
            assert_eq!(x264.huge_pages(at(8)), HugePages::Kept);
            assert_eq!(ffmpeg.huge_pages(at(10)), HugePages::Kept);
            assert_eq!(ffmpeg.huge_pages(at(8)), HugePages::Kept);
        }
    }

    #[test]
    fn programs_are_found_in_the_documented_order() {
        let dir = std::env::temp_dir().join(format!("coreav-find-encoder-{}", std::process::id()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("ffmpeg"), b"").unwrap();
        std::fs::write(b.join("x264"), b"").unwrap();
        std::fs::write(b.join("ffmpeg"), b"").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        let env_with = |vars: Vec<(&'static str, OsString)>| {
            move |name: &str| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.clone())
            }
        };
        let only_path = env_with(vec![("PATH", path.clone())]);
        let find = |choice, x: Option<&str>, f: Option<&str>, env: Env<'_>| {
            find_encoder_in(choice, x.map(PathBuf::from), f.map(PathBuf::from), env)
        };
        // Auto: x264 on PATH wins over ffmpeg.
        assert_eq!(
            find(EncoderChoice::Auto, None, None, &only_path),
            Some(EncoderProgram::X264(b.join("x264")))
        );
        // A named x264 wins; a named ffmpeg does not beat x264 on PATH.
        assert_eq!(
            find(EncoderChoice::Auto, Some("/x/x264"), None, &only_path),
            Some(EncoderProgram::X264("/x/x264".into()))
        );
        assert_eq!(
            find(EncoderChoice::Auto, None, Some("/f/ffmpeg"), &only_path),
            Some(EncoderProgram::X264(b.join("x264")))
        );
        assert_eq!(
            find(EncoderChoice::Ffmpeg, None, None, &only_path),
            Some(EncoderProgram::Ffmpeg(a.join("ffmpeg")))
        );
        // COREAV_X264 naming a file wins over PATH; naming nothing finds
        // nothing, and Auto falls back to ffmpeg.
        let named = env_with(vec![
            ("PATH", path.clone()),
            ("COREAV_X264", a.join("ffmpeg").into()),
        ]);
        assert_eq!(
            find(EncoderChoice::X264, None, None, &named),
            Some(EncoderProgram::X264(a.join("ffmpeg")))
        );
        let missing = env_with(vec![
            ("PATH", path.clone()),
            ("COREAV_X264", dir.join("none").into()),
            ("COREAV_FFMPEG", b.join("ffmpeg").into()),
        ]);
        assert_eq!(find(EncoderChoice::X264, None, None, &missing), None);
        assert_eq!(
            find(EncoderChoice::Auto, None, None, &missing),
            Some(EncoderProgram::Ffmpeg(b.join("ffmpeg")))
        );
        // A bare name is looked for on PATH, and finds nothing when absent.
        assert_eq!(
            find(EncoderChoice::Ffmpeg, None, Some("ffmpeg"), &only_path),
            Some(EncoderProgram::Ffmpeg(a.join("ffmpeg")))
        );
        assert_eq!(
            find(EncoderChoice::X264, Some("x265"), None, &only_path),
            None
        );
        let nothing = env_with(vec![]);
        assert_eq!(find(EncoderChoice::Auto, None, None, &nothing), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
