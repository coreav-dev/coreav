//! `coreav ffprobe`: `ffprobe`'s command line over CoreAV's own probes
//! (`docs/design/compat-cli.md`, "The command").
//!
//! [`args`] reads the command line and refuses what is outside the
//! vocabulary. Each container's builder ([`iso`], [`mkv`], [`ts`]) maps
//! its native probe result to a [`Report`]: the stream, format, chapter
//! and program sections, with their entries in `ffprobe`'s order, and the
//! packets, which are read and written one at a time. [`frames`] decodes
//! the frames of those packets. [`emit`] prints the report through the
//! writer the command chose.

pub mod args;
pub(crate) mod audio;
mod frames;
mod iso;
mod iso_meta;
mod iso_pipe;
mod iso_speakers;
mod limits;
mod metadata;
mod mkv;
pub mod model;
mod names;
pub mod summary;
mod ts;
pub(crate) mod video;
pub mod writer;

use crate::error::Failure;
use args::{Interval, IntervalEnd, Kind2, Options, StreamSpec};
use coreav_isobmff::Source;
use model::{Selection, Sid, Value};
use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;
use writer::{Shown, Style, Writer};

pub use frames::Setup;
#[cfg(feature = "transcode")]
pub(crate) use frames::is_recovery_point;
pub use iso::list_all_covers;
pub use iso_pipe::{ALWAYS_HELD, FIRST_SAMPLES};
pub use limits::{LARGE_TAG_BYTES, element_too_large, large_tags};

/// Keys `ffprobe` prints that CoreAV leaves unknown, and why: named in
/// `-show_entries`, they are refused.
pub const UNKNOWN_KEYS: [(&str, &str, &str); 0] = [];

/// Why a key named in `-show_entries` is refused, if it is.
pub fn undecided(section: &str, key: &str) -> Option<&'static str> {
    UNKNOWN_KEYS
        .iter()
        .find(|(s, k, _)| *s == section && *k == key)
        .map(|(_, _, why)| *why)
}

/// What a stream is, for `-select_streams`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    /// `codec_type` video.
    Video,
    /// Audio.
    Audio,
    /// Subtitles.
    Subtitle,
    /// Data, timecode included.
    Data,
    /// An attachment (Matroska fonts and pictures).
    Attachment,
}

/// Entries of a section, in order.
pub type Entries = Vec<(&'static str, Value)>;

/// A side data element: its type, as the compact writer names it, and
/// its entries.
#[derive(Clone, Debug)]
pub struct SideData {
    /// The type as the compact writer names it (`display_matrix`).
    pub typ: &'static str,
    /// The entries, `side_data_type` first.
    pub entries: Entries,
}

/// One stream.
#[derive(Clone, Debug)]
pub struct Stream {
    /// What the stream is.
    pub kind: StreamKind,
    /// An attached picture (`V` leaves it out).
    pub attached_pic: bool,
    /// The entries, in `ffprobe`'s order.
    pub entries: Entries,
    /// The disposition flags.
    pub disposition: Entries,
    /// The tags, in `ffprobe`'s order.
    pub tags: Vec<(String, String)>,
    /// The side data.
    pub side_data: Vec<SideData>,
}

/// The highest `r_frame_rate`, in frames a second, that an encode takes however
/// low the average rate is ([`Stream::decoded_rate`]).
const FASTEST_LISTED: u64 = 210;

impl Stream {
    /// `r_frame_rate` as numerator and denominator, when both are nonzero.
    pub fn r_frame_rate(&self) -> Option<(u64, u64)> {
        self.rate("r_frame_rate")
    }

    /// The rate the pinned `ffmpeg` decodes the stream at, and so its default
    /// output rate (`docs/design/frame-output.md`, "Constant output rate").
    /// `real` is its `r_frame_rate`, and `stated` the rate an H.264 stream's own
    /// clock gives.
    pub fn decoded_rate(
        &self,
        real: Option<(u64, u64)>,
        stated: Option<(u64, u64)>,
    ) -> Option<(u64, u64)> {
        let real = real?;
        let Some(average) = self.rate("avg_frame_rate") else {
            return Some(real);
        };
        let less = |a: (u64, u64), a_times: u64, b: (u64, u64), b_times: u64| {
            let product = |x: u64, y: u64, times: u64| {
                (u128::from(x) * u128::from(y)).saturating_mul(u128::from(times))
            };
            product(a.0, b.1, a_times) < product(b.0, a.1, b_times)
        };
        if less((FASTEST_LISTED, 1), 1, real, 1) && less(average, 1, (70, 1), 1) {
            return Some(average);
        }
        let uneven = less(average, 10, real, 9) || less(real, 11, average, 10);
        stated
            .filter(|stated| uneven && less(*stated, 10, real, 7))
            .or(Some(real))
    }

    /// The `track_ID` of a stream in MP4 or MOV.
    #[cfg(feature = "thumbnail")]
    pub fn track_id(&self) -> Option<u32> {
        self.entries.iter().find_map(|(key, value)| match value {
            Value::Str(id) if *key == "id" => u32::from_str_radix(id.strip_prefix("0x")?, 16).ok(),
            _ => None,
        })
    }

    /// `start_pts`, when known.
    #[cfg(feature = "thumbnail")]
    pub fn start_pts(&self) -> Option<i64> {
        self.entries.iter().find_map(|(key, value)| match value {
            Value::Int(pts) if *key == "start_pts" => Some(*pts),
            _ => None,
        })
    }

    fn rate(&self, key: &str) -> Option<(u64, u64)> {
        self.entries
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| match v {
                Value::Str(text) => parse_rate(text),
                _ => None,
            })
    }
}

pub(crate) fn parse_rate(text: &str) -> Option<(u64, u64)> {
    let (n, d) = text.split_once('/')?;
    let (n, d) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

/// Reads only video rates, indexed by the original container stream index.
#[cfg(feature = "transcode")]
pub(crate) fn source_frame_rates<S: Source>(
    source: &mut S,
) -> Result<Vec<(usize, String)>, Failure> {
    let mut source = coreav_isobmff::BufferedSource::new(source);
    if crate::matroska::detect_source(&mut source)? {
        mkv::frame_rates(&mut source)
    } else {
        iso::frame_rates(&mut source)
    }
}

/// Whether the rate that `ffprobe` lists for this video of an MP4 or MOV file is
/// sure to be the one listed here ([`iso::rate_is_clear`]).
#[cfg(feature = "thumbnail")]
pub(crate) fn listed_rate_is_clear<S: Source>(
    source: &mut S,
    stream_index: usize,
) -> Result<bool, Failure> {
    iso::rate_is_clear(
        &mut coreav_isobmff::BufferedSource::new(source),
        stream_index,
    )
}

/// Whether an MP4 or MOV file has movie fragments or announces them.
#[cfg(feature = "transcode")]
pub(crate) fn is_fragmented<S: Source>(source: &mut S) -> Result<bool, Failure> {
    iso::is_fragmented(&mut coreav_isobmff::BufferedSource::new(source))
}

/// Whether FFmpeg reads sound of an MP4 or MOV file too late to know where it
/// starts, beside the video at `stream_index`.
#[cfg(feature = "transcode")]
pub(crate) fn sound_is_read_late<S: Source>(
    source: &mut S,
    stream_index: usize,
) -> Result<bool, Failure> {
    iso::sound_is_read_late(
        &mut coreav_isobmff::BufferedSource::new(source),
        stream_index,
    )
}

/// One chapter.
#[derive(Clone, Debug)]
pub struct Chapter {
    /// The entries, in `ffprobe`'s order.
    pub entries: Entries,
    /// Its own tags, which come first (`title`).
    pub tags: Vec<(String, String)>,
    /// The other tags, one copy for all the chapters that have the same.
    pub shared_tags: Option<Arc<Vec<(String, String)>>>,
}

impl Chapter {
    /// All the tags, in `ffprobe`'s order.
    pub fn all_tags(&self) -> impl Iterator<Item = &(String, String)> {
        let shared = self.shared_tags.iter().flat_map(|tags| tags.iter());
        self.tags.iter().chain(shared)
    }
}

/// The start of a file, in microseconds: its earliest audio or video start, or
/// that of its other streams where it is less than one second earlier.
fn format_start(media: Option<i64>, other: Option<i64>) -> Option<i64> {
    match (media, other) {
        (Some(media), Some(other)) if i128::from(other) > i128::from(media) - 1_000_000 => {
            Some(media.min(other))
        }
        (media, other) => media.or(other),
    }
}

/// The end of each chapter of these starts, numbers and ends: where a chapter
/// states none, the start of the next one in time or the end of the file,
/// whichever comes first, and not before it starts. Of those that start
/// together, the one with the highest number comes last, and the others end
/// with the file. Found black box.
fn chapter_ends(times: &[(i64, i64, Option<i64>)], file: Option<i64>) -> Vec<i64> {
    let mut order: Vec<usize> = (0..times.len()).collect();
    order.sort_by_key(|&i| times.get(i).map(|(start, id, _)| (*start, *id)));
    let mut ends: Vec<i64> = times
        .iter()
        .map(|(start, _, end)| end.unwrap_or(*start))
        .collect();
    for (place, &i) in order.iter().enumerate() {
        let (Some(&(start, _, None)), Some(slot)) = (times.get(i), ends.get_mut(i)) else {
            continue;
        };
        let next = order.get(place + 1).and_then(|&next| times.get(next));
        let next = next.map(|(next, _, _)| *next).filter(|next| *next > start);
        *slot = next
            .into_iter()
            .chain(file)
            .min()
            .unwrap_or(start)
            .max(start);
    }
    ends
}

/// One program, with the indexes of its streams.
#[derive(Clone, Debug)]
pub struct Program {
    /// The entries, in `ffprobe`'s order.
    pub entries: Entries,
    /// The tags (`service_name`, `service_provider`).
    pub tags: Vec<(String, String)>,
    /// The indexes of its streams in [`Report::streams`].
    pub streams: Vec<usize>,
}

/// One packet, as `-show_packets` prints it.
#[derive(Clone, Debug, Default)]
pub struct Packet {
    /// The stream's index in [`Report::streams`].
    pub stream: usize,
    /// Presentation time in the stream's time base; `None` is unknown.
    pub pts: Option<i64>,
    /// Decode time, likewise.
    pub dts: Option<i64>,
    /// Duration, likewise.
    pub duration: Option<i64>,
    /// Size in bytes.
    pub size: u64,
    /// Byte position in the file; `None` is unknown.
    pub pos: Option<u64>,
    /// Flag `K`.
    pub keyframe: bool,
    /// Flag `D`: not presented.
    pub discard: bool,
    /// Flag `C`.
    pub corrupt: bool,
    /// The side data.
    pub side_data: Vec<SideData>,
    /// The bytes, when the listing was asked for them.
    pub data: Vec<u8>,
}

/// The packets of a file, read one at a time.
pub trait PacketSource {
    /// Whether this source implements packet and frame inspection.
    fn supports_listing(&self) -> bool {
        true
    }

    /// Calls `f` with every packet in the order `ffprobe` lists them,
    /// until it returns `Ok(false)` or the packets end; with each packet's
    /// bytes when its stream's `payloads` entry is true, as a decoder takes them.
    fn visit(
        &mut self,
        payloads: &[bool],
        f: &mut dyn FnMut(Packet) -> Result<bool, Failure>,
    ) -> Result<(), Failure>;
}

#[cfg(test)]
mod frames_tests;

/// Format timing values as `ffprobe` prints them, where they may differ from
/// the planning report's.
#[derive(Clone, Debug)]
pub struct FormatTiming {
    /// The file's start time.
    pub start: Value,
    duration: Value,
    bit_rate: Value,
}

/// [`Report::format`] and [`Report::iso_format_output`] with the start of a
/// track whose edit list is beyond the simple model taken from its packets.
#[derive(Clone, Debug)]
pub struct CopyTiming {
    pub(super) format: Entries,
    pub(super) output: FormatTiming,
}

/// A start and a duration, each absent when unknown.
type Times = (Option<i64>, Option<i64>);

/// The times `ffprobe` prints where copies and encodes are planned with others.
#[derive(Clone, Debug)]
pub struct PrintedTiming {
    /// Each stream's start and duration in its time base, by its index.
    streams: Vec<(usize, Times)>,
    /// Those that differ once every packet is listed or counted. The format
    /// keeps its own.
    listed: Vec<(usize, Times)>,
    format: FormatTiming,
}

impl Report {
    /// The `r_frame_rate` that `ffprobe` prints for the stream at `index`.
    #[cfg(feature = "thumbnail")]
    pub(crate) fn listed_rate(&self, index: usize) -> Option<(u64, u64)> {
        let printed = self.printed_rates.iter().find(|(i, _)| *i == index);
        match printed {
            Some((_, rate)) => parse_rate(rate),
            None => self.streams.get(index)?.r_frame_rate(),
        }
    }

    /// The cover picture that the stream at `index` is.
    pub(crate) fn cover(&self, index: usize) -> Option<&CoverPlace> {
        let at = self.covers.binary_search_by_key(&index, |(i, _)| *i).ok()?;
        self.covers.get(at).map(|(_, place)| place)
    }

    /// States the rates that `ffprobe` prints in place of those copies and
    /// encodes are planned with: [`Self::printed_rates`], and for every Opus
    /// stream 48 kHz (RFC 7845 5.1) in place of the encoder's input rate, which
    /// its Matroska track can state.
    pub fn state_rates(&mut self) {
        for (index, rate) in self.printed_rates.drain(..) {
            let stream = self.streams.get_mut(index);
            let mut entries = stream.into_iter().flat_map(|s| &mut s.entries);
            if let Some((_, value)) = entries.find(|(key, _)| *key == "r_frame_rate") {
                *value = Value::Str(rate);
            }
        }
        for stream in &mut self.streams {
            let opus = |(key, value): &(_, Value)| {
                *key == "codec_name" && matches!(value, Value::Str(name) if name == "opus")
            };
            if !stream.entries.iter().any(opus) {
                continue;
            }
            for (key, value) in &mut stream.entries {
                if *key == "sample_rate" {
                    *value = Value::Unit(48_000, model::Unit::Hertz);
                }
            }
        }
    }

    /// States the rates and times to print in place of those for planning,
    /// `listed` once every packet is read.
    fn state_printed(&mut self, listed: bool) {
        self.state_rates();
        let Some(printed) = self.printed.take() else {
            return;
        };
        let later = printed.listed.into_iter().filter(|_| listed);
        for (index, times) in printed.streams.into_iter().chain(later) {
            if let (Some(stream), Some((_, timescale))) =
                (self.streams.get_mut(index), self.time_bases.get(index))
            {
                iso::state_times(stream, times, *timescale);
            }
        }
        self.iso_format_output = Some(printed.format);
    }

    /// The file's start time in seconds, as the format section prints it.
    fn format_start(&self) -> Option<f64> {
        let mut entries = self.format.iter();
        let start = match &self.iso_format_output {
            Some(timing) => Some(&timing.start),
            None => entries.find_map(|(key, value)| (*key == "start_time").then_some(value)),
        };
        match start {
            Some(Value::Time(start)) => Some(*start),
            _ => None,
        }
    }

    /// States of the format what `ffprobe` knows of an input it cannot seek
    /// in: no bit rate, and `size` as the protocol reports it.
    pub fn unseekable(&mut self, size: Option<i64>) {
        self.state_printed(false);
        for (key, value) in &mut self.format {
            match *key {
                "size" => *value = size.map_or(Value::Na, |n| Value::Unit(n, model::Unit::Byte)),
                "bit_rate" => *value = Value::Na,
                _ => {}
            }
        }
        if let Some(timing) = &mut self.iso_format_output {
            timing.bit_rate = Value::Na;
        }
    }

    /// Whether each section has a key once, whatever its ASCII case, and no
    /// text with characters that replace invalid bytes. `ffprobe` keeps one
    /// of such keys and places such characters otherwise.
    fn tags_are_plain(&self) -> bool {
        fn plain<'a>(tags: impl Iterator<Item = &'a (String, String)>) -> bool {
            let mut keys = HashSet::new();
            tags.into_iter().all(|(key, value)| {
                keys.insert(key.to_ascii_lowercase())
                    && !key.contains(char::REPLACEMENT_CHARACTER)
                    && !value.contains(char::REPLACEMENT_CHARACTER)
            })
        }
        plain(self.format_tags.iter())
            && self.streams.iter().all(|stream| plain(stream.tags.iter()))
            && self
                .chapters
                .iter()
                .all(|chapter| plain(chapter.all_tags()))
    }

    /// The report whose timing decides whether a stream copy is native.
    pub fn for_copy(&self) -> Report {
        let mut report = self.clone();
        if let Some(timing) = report.copy_timing.take() {
            report.format = timing.format;
            report.iso_format_output = Some(timing.output);
        }
        report
    }
}

/// Everything but the packets.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Admission of the separate diagnostic input summary.
    pub summary: SummaryEvidence,
    /// The origin of each stream's reported aspect ratio.
    pub summary_aspects: Vec<SummaryAspect>,
    /// The streams, in index order.
    pub streams: Vec<Stream>,
    /// By stream index, a size that the file states for an H.264 or H.265
    /// picture and that can differ from the entries: the container's, or for
    /// H.264 in Matroska the parameter set's. An `-s` that repeats it is
    /// taken as one that changes nothing. Then whether it is the picture's size
    /// before cropping. Never printed.
    pub(crate) other_sizes: Vec<(usize, (u32, u32), bool)>,
    /// Each stream's time base, for the packets' times.
    pub time_bases: Vec<(i64, i64)>,
    /// The format's entries.
    pub format: Entries,
    /// ISO format timing for output only, separate from stream-copy planning.
    pub iso_format_output: Option<FormatTiming>,
    /// The timing that decides whether a stream copy of an ISO file is
    /// native, absent where it is the timing above.
    pub copy_timing: Option<CopyTiming>,
    /// The times to print for an ISO file with fragments, absent where they
    /// are the timing above.
    pub printed: Option<PrintedTiming>,
    /// The `r_frame_rate` to print for the ISO streams at these indices.
    /// Encodes take the one in `streams`: FFmpeg encodes many of these files at
    /// the rate that the video's own clock gives.
    pub printed_rates: Vec<(usize, String)>,
    /// The format's tags.
    pub format_tags: Vec<(String, String)>,
    /// The file has metadata these tags leave out, such as a tag over the
    /// reader's limits.
    pub tags_incomplete: bool,
    /// The file has chapters that `chapters` leaves out for a limit, or lists
    /// with the shorter title of its Nero list.
    pub chapters_incomplete: bool,
    /// The title of a chapter of an ISO file is not stored as valid UTF-8.
    pub chapters_converted: bool,
    /// Whether complete ISO metadata establishes supported names, absent otherwise.
    pub iso_names_supported: Option<bool>,
    /// The name of each track of an ISO file, also where `ffprobe` takes its
    /// UTF-8 for another encoding.
    pub iso_track_names: Vec<Option<String>>,
    /// An ISO file has tags of its own that MP4 output holds and that were not
    /// read, for their size.
    pub iso_tags_unread: bool,
    /// A tag of any name in a box of the movie was not read, for its size. A copy
    /// of the box would keep it.
    pub iso_boxed_tags_unread: bool,
    /// The same for the name of each track.
    pub iso_track_tags_unread: Vec<bool>,
    /// A tag was read only because [`large_tags`] has room for it, and the
    /// file's tags may not be the ones `ffprobe` shows.
    pub long_tags_differ: bool,
    /// Which texts of the tags, track names and chapters replace bytes that
    /// are not UTF-8.
    pub replaced_texts: coreav_mkv::ReplacedTexts,
    /// The chapters.
    pub chapters: Vec<Chapter>,
    /// The programs.
    pub programs: Vec<Program>,
    /// The Matroska video streams without a stated frame duration, or with a
    /// long one, and the fragmented ISO ones of a few frames, whose `r_frame_rate` is a guess
    /// that can differ from `ffprobe`'s.
    pub guessed_rates: Vec<usize>,
    /// The Matroska streams without a packet to take a start from, which show
    /// the file's.
    pub unstarted: Vec<usize>,
    /// Where the file starts in microseconds for `ffmpeg`, when that isn't
    /// the start time above: after a cut of H.264 or H.265 in Matroska,
    /// beside Opus in Matroska whose track states another rate than 48 kHz,
    /// beside AC-3 in MP4 whose second packet comes late, and before 0 in
    /// fragmented MP4 whose edit list starts inside a frame.
    pub decoded_start: Option<i64>,
    /// What each stream's decoder is given besides its packets.
    pub setups: Vec<Setup>,
    /// The streams that are cover pictures of an ISO base media file's item
    /// lists, not tracks, by its index in `streams`, in that order.
    pub covers: Vec<(usize, CoverPlace)>,
    /// The others, which `streams` lacks: those over the reader's limits,
    /// those without a JPEG or PNG header and BMP pictures.
    pub unlisted_covers: Vec<CoverPlace>,
    /// ISO clean aperture is present or a visual child layout is incomplete.
    pub iso_clean_aperture: bool,
    /// The stream and offset of the first sample of a file on a pipe whose
    /// samples `ffprobe` cannot return to, which it says on standard error.
    pub unreached: Option<(usize, u64)>,
}

/// Where a cover picture is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverPlace {
    /// Where it starts in the file, as `RemuxOptions::left_out_covers` names
    /// it.
    pub offset: u64,
    /// Its size in bytes.
    pub size: u64,
    /// Whether the file holds it as it is, not in a compressed movie box.
    pub in_file: bool,
    /// Whether the reader lists it by itself, not only [`list_all_covers`],
    /// and the command selects a cover among those.
    pub listed: bool,
    /// Whether its JPEG or PNG header could be read.
    pub readable: bool,
    /// Whether it is a PNG in the sRGB colour space.
    pub srgb: bool,
}

/// Whether the native analysis retained the facts an input summary needs.
#[derive(Clone, Debug, Default)]
pub enum SummaryEvidence {
    /// This report producer has not qualified input summaries.
    #[default]
    Unverified,
    /// Some summary-visible information was not retained.
    Unsupported(&'static str),
    /// Metadata and timing were retained without a best-effort omission.
    Complete {
        /// The input start in microseconds, absent when unknown.
        start: Option<i64>,
        /// The input duration in microseconds, absent when unknown.
        duration: Option<i64>,
    },
}

/// The source of an aspect ratio in the input diagnostic.
#[derive(Clone, Copy, Debug, Default)]
pub enum SummaryAspect {
    /// The diagnostic provenance was not retained.
    #[default]
    Unverified,
    /// The codec-description ratio is known, independently of the stream ratio.
    Complete {
        /// The codec-description sample aspect ratio, absent when unspecified.
        codec: Option<(u32, u32)>,
    },
}

/// A probed file: its report and what lists its packets.
pub struct Probed<'a> {
    /// Everything but the packets.
    pub report: Report,
    /// The packets.
    pub packets: Box<dyn PacketSource + 'a>,
}

/// Probes `source` (`size` bytes, printed as `name`) and builds its report,
/// under the library's default limits.
pub fn probe<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
) -> Result<Probed<'a>, Failure> {
    probe_limited(
        source,
        size,
        name,
        force,
        &coreav_isobmff::Limits::default(),
    )
}

/// [`probe`] under `limits`: they bound the ISO base media reader as they
/// are, and the Matroska and transport stream readers through the limits
/// they imply (`limits.rs`). The packets of the result are listed under the
/// same limits.
pub fn probe_limited<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
    limits: &coreav_isobmff::Limits,
) -> Result<Probed<'a>, Failure> {
    probe_with_purpose(source, size, name, force, limits, Purpose::Structured)
}

/// The report of [`probe_limited`], for a caller that lists no packets. The
/// code that lists and decodes them is linked only with the others.
pub fn probe_report<S: Source>(
    source: &mut S,
    size: u64,
    name: &str,
    limits: &coreav_isobmff::Limits,
) -> Result<Report, Failure> {
    let purpose = Purpose::Structured;
    read(source, size, name, None, limits, purpose, Reach::Any).map(|(report, _)| report)
}

/// Probes and qualifies a complete input summary, including audio payload
/// validation where header facts alone cannot establish diagnostic timing.
pub fn probe_summary<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
) -> Result<Probed<'a>, Failure> {
    probe_with_purpose(
        source,
        size,
        name,
        force,
        &coreav_isobmff::Limits::default(),
        Purpose::Summary,
    )
}

/// [`probe_limited`], or [`probe_summary`] with `summary`, of an ISO base
/// media file read from a pipe, as far as `reach` says `ffprobe` reads it.
pub fn probe_reached<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
    limits: &coreav_isobmff::Limits,
    reach: Reach,
    summary: bool,
) -> Result<Probed<'a>, Failure> {
    let purpose = if summary {
        Purpose::Summary
    } else {
        Purpose::Structured
    };
    probe_with_reach(source, size, name, force, limits, purpose, reach)
}

/// Which samples of an ISO base media file `ffprobe` can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// All of them, in any order.
    Any,
    /// Each once, in file order, of a pipe that is read to its end.
    Whole,
    /// All of them, in a pipe short enough to be held in its read buffer.
    Held,
    /// Each once, in file order.
    Forward,
    /// None: the movie box came after them.
    Tables,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Structured,
    Summary,
}

fn probe_with_purpose<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
    limits: &coreav_isobmff::Limits,
    purpose: Purpose,
) -> Result<Probed<'a>, Failure> {
    probe_with_reach(source, size, name, force, limits, purpose, Reach::Any)
}

fn probe_with_reach<'a, S: Source + 'a>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
    limits: &coreav_isobmff::Limits,
    purpose: Purpose,
    reach: Reach,
) -> Result<Probed<'a>, Failure> {
    let (mut report, unopened) = read(source, size, name, force, limits, purpose, reach)?;
    // `ffprobe` scores only a format it had to recognise.
    if force.is_some() {
        for (key, value) in &mut report.format {
            if *key == "probe_score" {
                *value = Value::Int(0);
            }
        }
    }
    let packets = unopened.open();
    Ok(Probed { report, packets })
}

/// What lists a file's packets, before anything is prepared for it.
enum Unopened<S> {
    Audio,
    Iso(iso::IsoProbedPackets, S),
    Matroska(mkv::MkvPackets<S>),
    Mpegts(ts::TsPackets<S>),
}

impl<S: Source> Unopened<S> {
    fn open<'a>(self) -> Box<dyn PacketSource + 'a>
    where
        S: 'a,
    {
        match self {
            Self::Audio => Box::new(audio::HeaderOnly),
            Self::Iso(listing, source) => iso::packets(listing, source),
            Self::Matroska(packets) => Box::new(packets),
            Self::Mpegts(packets) => Box::new(packets),
        }
    }
}

/// The bytes of a transport stream packet with parity. A stream cut within a
/// packet has the next one before it.
const LONGEST_TS_PACKET: u64 = 204;

type Buffered<'a, S> = coreav_isobmff::BufferedSource<&'a mut S>;

fn read<'a, S: Source>(
    source: &'a mut S,
    size: u64,
    name: &str,
    force: Option<args::Container>,
    limits: &coreav_isobmff::Limits,
    purpose: Purpose,
    reach: Reach,
) -> Result<(Report, Unopened<Buffered<'a, S>>), Failure> {
    let mut buffered = coreav_isobmff::BufferedSource::new(source);
    if let Some(report) = audio::probe(&mut buffered, size, name, force, limits, purpose)? {
        return Ok((report, Unopened::Audio));
    }
    let matroska = crate::matroska::detect_source(&mut buffered)?;
    let wanted = |c: args::Container| force.is_none_or(|f| f == c);
    if matroska {
        if !wanted(args::Container::Matroska) {
            return Err(Failure::Library(coreav_isobmff::Error::NotIsobmff));
        }
        return mkv::probe(buffered, size, name, limits::matroska(limits))
            .map(|(report, packets)| (report, Unopened::Matroska(packets)));
    }
    if wanted(args::Container::Isobmff) {
        match iso::probe(&mut buffered, size, name, limits, purpose) {
            Err(failure) if not_isobmff(&failure) => {}
            Ok(iso::IsoProbed {
                mut report,
                movie,
                priming,
                ends,
                shifts,
                steps,
                covers,
                pictures,
            }) => {
                iso_pipe::apply(&mut report, &movie, &mut buffered, size, limits, reach)?;
                report.setups = vec![Setup::default(); report.streams.len()];
                for track in &movie.tracks {
                    let description = &track.description;
                    if let Some(setup) = report.setups.get_mut(track.stream_index) {
                        *setup = Setup {
                            config: description
                                .codec_config
                                .as_ref()
                                .filter(|c| matches!(&c.kind.0, b"avcC" | b"dfLa" | b"dOps"))
                                .map(|c| c.data.clone()),
                            width: description.width.map(u32::from),
                            height: description.height.map(u32::from),
                            unreadable: None,
                        };
                    }
                }
                let listing = iso::IsoProbedPackets {
                    movie,
                    priming,
                    ends,
                    shifts,
                    steps,
                    covers,
                    pictures,
                    limits: *limits,
                };
                return Ok((report, Unopened::Iso(listing, buffered)));
            }
            Err(other) => return Err(other),
        }
    }
    if wanted(args::Container::Mpegts) {
        let limits = limits::mpegts(limits);
        match coreav_mpegts::detect(&mut buffered, &limits) {
            Ok((packet, start)) => {
                let probed = ts::probe(buffered, size, name, limits);
                // Sync bytes can be other data by chance: three far from the
                // start in one of six files of a mebibyte or more, and the one
                // or two that a file too short for three packets needs, each a
                // `G`, in half of the short playlists and subtitle files.
                let short = start.saturating_add(3 * packet.stride()) > size;
                let chance =
                    |failure: &Failure| (short || start >= LONGEST_TS_PACKET) && !failure.is_io();
                if force.is_none() && probed.as_ref().err().is_some_and(chance) {
                    return Err(Failure::Library(coreav_isobmff::Error::NotIsobmff));
                }
                return probed.map(|(report, packets)| (report, Unopened::Mpegts(packets)));
            }
            Err(coreav_mpegts::Error::Io(kind)) => {
                return Err(Failure::Mpegts(coreav_mpegts::Error::Io(kind)));
            }
            Err(_) => {}
        }
    }
    Err(Failure::Library(coreav_isobmff::Error::NotIsobmff))
}

fn not_isobmff(failure: &Failure) -> bool {
    matches!(failure, Failure::Library(coreav_isobmff::Error::NotIsobmff))
}

/// Whether `spec` selects stream `index`.
fn selected(spec: Option<StreamSpec>, streams: &[Stream], index: usize) -> bool {
    let Some(spec) = spec else {
        return true;
    };
    let Some(stream) = streams.get(index) else {
        return false;
    };
    let matches = |k: Kind2, s: &Stream| match k {
        Kind2::Video => s.kind == StreamKind::Video,
        Kind2::VideoNotPicture => s.kind == StreamKind::Video && !s.attached_pic,
        Kind2::Audio => s.kind == StreamKind::Audio,
        Kind2::Subtitle => s.kind == StreamKind::Subtitle,
        Kind2::Data => s.kind == StreamKind::Data,
        Kind2::Attachment => s.kind == StreamKind::Attachment,
    };
    match spec {
        StreamSpec::Index(n) => n == index,
        StreamSpec::Kind(k, None) => matches(k, stream),
        StreamSpec::Kind(k, Some(n)) => {
            streams
                .iter()
                .enumerate()
                .filter(|(_, s)| matches(k, s))
                .nth(n)
                .map(|(i, _)| i)
                == Some(index)
        }
    }
}

/// What reading the packets counted, per stream.
#[derive(Default)]
struct Counts {
    packets: Vec<Option<u64>>,
    frames: Vec<Option<u64>>,
}

/// Seconds in microseconds, to the nearest: the unit in which `ffprobe`
/// compares an interval's end.
fn micros(seconds: f64) -> i64 {
    (seconds * 1e6).round() as i64
}

/// Where a packet falls against the read intervals.
struct IntervalState {
    intervals: Vec<Interval>,
    /// The interval being read and the packets read in it.
    current: usize,
    read: u64,
    /// The first timestamp of the current interval, in microseconds.
    start: Option<i64>,
    /// The file's start time, which stands for that of a first packet
    /// without one, such as a cover picture.
    file_start: Option<i64>,
}

impl IntervalState {
    /// Whether to list a packet at `time` microseconds (`None` unknown);
    /// `Err(())` when reading stops. One interval, from the start of the
    /// file, with an end ([`args::parse`] refuses the others): reading
    /// stops at the first packet at or past the end, whatever its stream.
    fn take(&mut self, mut time: Option<i64>) -> Result<bool, ()> {
        let Some(interval) = self.intervals.get(self.current).copied() else {
            return Err(());
        };
        if self.start.is_none() {
            time = time.or(self.file_start);
            self.start = time;
        }
        let past = match interval.end {
            None => true,
            Some(IntervalEnd::Packets(n)) => self.read >= n,
            Some(IntervalEnd::At(end)) => time.is_some_and(|t| t >= end),
            Some(IntervalEnd::After(d)) => match (self.start, time) {
                (Some(first), Some(t)) => t >= first.saturating_add(d),
                _ => false,
            },
        };
        if past {
            self.current += 1;
            return Err(());
        }
        self.read += 1;
        Ok(true)
    }
}

/// Runs the command: prints the sections `options` asks for, of `probed`,
/// on `out`.
pub fn emit(
    options: &Options,
    probed: &mut Probed<'_>,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let sel = &options.selection;
    check_printable(sel, &probed.report)?;
    if !probed.packets.supports_listing()
        && (options.selection.shown(Sid::Packets)
            || options.selection.shown(Sid::Frames)
            || options.count_packets
            || options.count_frames
            || !options.read_intervals.is_empty())
    {
        return Err(Failure::Unsupported(
            "standalone audio packet and frame inspection is not supported".to_owned(),
        ));
    }
    let listed = sel.shown(Sid::Packets)
        || sel.shown(Sid::Frames)
        || options.count_packets
        || options.count_frames;
    let listed = listed && options.read_intervals.is_empty();
    probed.report.state_printed(listed);
    let mut w = Writer::new(options.writer.clone(), options.style);
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    w.header(&mut buf, Sid::Root, None);
    let counts = list(options, probed, &mut w, &mut buf, out)?;
    let (report, spec) = (&probed.report, options.select_streams);
    print_sections(&mut w, &mut buf, sel, report, spec, &counts);
    w.footer(&mut buf);
    flush(&mut buf, out)?;
    out.flush().map_err(Failure::io)
}

/// [`emit`] of `-of json -show_format -show_streams`, which lists no packets.
pub fn emit_json(report: &mut Report, out: &mut dyn Write) -> Result<(), Failure> {
    let sel = Selection::format_and_streams();
    check_printable(&sel, report)?;
    report.state_printed(false);
    let mut w = Writer::new(writer::Kind::Json { compact: false }, Style::default());
    let mut buf = Vec::new();
    w.header(&mut buf, Sid::Root, None);
    print_sections(&mut w, &mut buf, &sel, report, None, &Counts::default());
    w.footer(&mut buf);
    flush(&mut buf, out)?;
    out.flush().map_err(Failure::io)
}

fn flush(buf: &mut Vec<u8>, out: &mut dyn Write) -> Result<(), Failure> {
    out.write_all(buf).map_err(Failure::io)?;
    buf.clear();
    Ok(())
}

/// Refuses what `sel` asks for that the report does not state.
fn check_printable(sel: &Selection, report: &Report) -> Result<(), Failure> {
    if report.iso_names_supported == Some(false)
        && [Sid::StreamTags, Sid::FormatTags]
            .into_iter()
            .any(|sid| sel.shown(sid) && sel.entry_ignoring_case(sid, "name"))
    {
        return Err(Failure::Unsupported(
            "names require complete ISO metadata and supported text encoding".to_owned(),
        ));
    }
    if sel.shown(Sid::Format)
        && sel.entry(Sid::Format, "nb_stream_groups")
        && report
            .format
            .iter()
            .any(|(key, value)| *key == "nb_stream_groups" && matches!(value, Value::Na))
    {
        return Err(Failure::Unsupported(
            "stream-group count is not supported with incomplete ISO metadata".to_owned(),
        ));
    }
    if report.iso_clean_aperture {
        return Err(Failure::Unsupported(
            "ISO clean-aperture metadata or an incomplete visual layout is not supported"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Reads the packets and frames `options` asks for, prints those it lists
/// and counts them.
fn list(
    options: &Options,
    probed: &mut Probed<'_>,
    w: &mut Writer,
    buf: &mut Vec<u8>,
    out: &mut dyn Write,
) -> Result<Counts, Failure> {
    let sel = &options.selection;
    let report = &probed.report;
    let n = report.streams.len();
    let mut counts = Counts {
        packets: vec![None; n],
        frames: vec![None; n],
    };
    let mut frames = frames::Frames::plan(options, report)?;
    let show_packets = sel.shown(Sid::Packets);
    let show_frames = frames.is_some() && sel.shown(Sid::Frames);
    let counted = show_packets || options.count_packets;
    if counted || frames.is_some() {
        if counted {
            for (i, c) in counts.packets.iter_mut().enumerate() {
                if selected(options.select_streams, &report.streams, i) {
                    *c = Some(0);
                }
            }
        }
        // Packets and frames print in one array when both are asked for.
        let list = match (show_packets, show_frames) {
            (true, true) => Some(Sid::PacketsAndFrames),
            (true, false) => Some(Sid::Packets),
            (false, true) => Some(Sid::Frames),
            (false, false) => None,
        };
        if let Some(sid) = list {
            w.header(buf, sid, None);
        }
        let mut intervals = (!options.read_intervals.is_empty()).then(|| IntervalState {
            intervals: options.read_intervals.clone(),
            current: 0,
            read: 0,
            start: None,
            file_start: report.format_start().map(micros),
        });
        let streams = &report.streams;
        let spec = options.select_streams;
        let time_bases = &report.time_bases;
        let packets = &mut counts.packets;
        let frames_ref = &mut frames;
        let payloads = frames_ref
            .as_ref()
            .map_or_else(|| vec![false; n], frames::Frames::payloads);
        // A decoder may stop where `ffprobe`'s goes on: a listing of frames
        // is held back until it is long, so that the command can still be
        // handed over whole.
        let hold = if frames_ref.is_some() { HOLD } else { 1 << 15 };
        let mut flushed = false;
        {
            let mut visit = |packet: Packet| -> Result<bool, Failure> {
                if !selected(spec, streams, packet.stream) {
                    return Ok(true);
                }
                let tb = time_bases.get(packet.stream).copied().unwrap_or((1, 1));
                if let Some(state) = intervals.as_mut() {
                    let t = packet.pts.or(packet.dts).and_then(|ts| {
                        match model::time(ts, tb.0, tb.1) {
                            Value::Time(t) => Some(micros(t)),
                            _ => None,
                        }
                    });
                    match state.take(t) {
                        Ok(true) => {}
                        Ok(false) => return Ok(true),
                        Err(()) => return Ok(false),
                    }
                }
                if let Some(Some(c)) = packets.get_mut(packet.stream) {
                    *c += 1;
                }
                match frames_ref.as_mut() {
                    Some(frames) => {
                        frames
                            .packet(packet, show_packets)
                            .map_err(|e| late(e, flushed))?;
                        print_ready(w, buf, sel, report, frames);
                        // Whether a part has been written decides how a
                        // later failure ends the command, so it must not
                        // depend on how far the decoders are.
                        if buf.len() + frames.waiting() * MAX_ROW > hold {
                            frames.settle().map_err(|e| late(e, flushed))?;
                            print_ready(w, buf, sel, report, frames);
                        }
                    }
                    None if show_packets => {
                        print_packet(w, buf, sel, report, &packet, tb);
                    }
                    None => {}
                }
                if buf.len() > hold {
                    flush(buf, &mut *out)?;
                    flushed = true;
                }
                Ok(true)
            };
            let read = probed.packets.visit(&payloads, &mut visit);
            if let (Err(_), Some(frames)) = (&read, frames.as_mut()) {
                frames.settle().map_err(|e| late(e, flushed))?;
            }
            read?;
        }
        if let Some(frames) = frames.as_mut() {
            frames.finish().map_err(|e| late(e, flushed))?;
            print_ready(w, buf, sel, report, frames);
        }
        if list.is_some() {
            w.footer(buf);
        }
    }
    if let Some(frames) = frames.filter(|_| options.count_frames) {
        counts.frames = frames.counts(n);
    }
    Ok(counts)
}

fn print_sections(
    w: &mut Writer,
    buf: &mut Vec<u8>,
    sel: &Selection,
    report: &Report,
    spec: Option<StreamSpec>,
    counts: &Counts,
) {
    let read = |index: usize| {
        [&counts.packets, &counts.frames].map(|counts| counts.get(index).copied().flatten())
    };
    if sel.shown(Sid::Programs) {
        w.header(buf, Sid::Programs, None);
        for program in &report.programs {
            w.header(buf, Sid::Program, None);
            entries(w, buf, sel, Sid::Program, &program.entries);
            tags(w, buf, sel, Sid::ProgramTags, &program.tags);
            if sel.shown(Sid::ProgramStreams) {
                w.header(buf, Sid::ProgramStreams, None);
                for &index in &program.streams {
                    if !selected(spec, &report.streams, index) {
                        continue;
                    }
                    if let Some(stream) = report.streams.get(index) {
                        print_stream(
                            w,
                            buf,
                            sel,
                            stream,
                            [
                                Sid::ProgramStream,
                                Sid::ProgramStreamDisposition,
                                Sid::ProgramStreamTags,
                            ],
                            // A program's streams print their side data
                            // under the streams' selection, as `ffprobe`
                            // does.
                            Some(Sid::StreamSideDataList),
                            read(index),
                        );
                    }
                }
                w.footer(buf);
            }
            w.footer(buf);
        }
        w.footer(buf);
    }
    if sel.shown(Sid::StreamGroups) {
        w.header(buf, Sid::StreamGroups, None);
        w.footer(buf);
    }
    if sel.shown(Sid::Streams) {
        w.header(buf, Sid::Streams, None);
        for (index, stream) in report.streams.iter().enumerate() {
            if !selected(spec, &report.streams, index) {
                continue;
            }
            print_stream(
                w,
                buf,
                sel,
                stream,
                [Sid::Stream, Sid::StreamDisposition, Sid::StreamTags],
                Some(Sid::StreamSideDataList),
                read(index),
            );
        }
        w.footer(buf);
    }
    if sel.shown(Sid::Chapters) {
        w.header(buf, Sid::Chapters, None);
        for chapter in &report.chapters {
            w.header(buf, Sid::Chapter, None);
            entries(w, buf, sel, Sid::Chapter, &chapter.entries);
            print_tags(w, buf, sel, Sid::ChapterTags, chapter.all_tags());
            w.footer(buf);
        }
        w.footer(buf);
    }
    if sel.shown(Sid::Format) {
        w.header(buf, Sid::Format, None);
        let mut format = std::borrow::Cow::Borrowed(&report.format);
        if let Some(timing) = &report.iso_format_output {
            for (key, value) in format.to_mut() {
                *value = match *key {
                    "start_time" => timing.start.clone(),
                    "duration" => timing.duration.clone(),
                    "bit_rate" => timing.bit_rate.clone(),
                    _ => continue,
                };
            }
        }
        entries(w, buf, sel, Sid::Format, &format);
        tags(w, buf, sel, Sid::FormatTags, &report.format_tags);
        w.footer(buf);
    }
}

/// Prints the error section `-show_error` asks for, in place of the
/// rest, for a file that could not be read.
pub fn emit_error(
    options: &Options,
    code: i64,
    message: &str,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let mut w = Writer::new(options.writer.clone(), options.style);
    let mut buf = Vec::new();
    w.header(&mut buf, Sid::Root, None);
    w.header(&mut buf, Sid::Error, None);
    w.entry(&mut buf, "code", &Value::Int(code));
    w.entry(&mut buf, "string", &Value::Str(message.to_owned()));
    w.footer(&mut buf);
    w.footer(&mut buf);
    out.write_all(&buf).map_err(Failure::io)?;
    out.flush().map_err(Failure::io)
}

fn entries(w: &mut Writer, buf: &mut Vec<u8>, sel: &Selection, sid: Sid, list: &Entries) {
    for (key, value) in list {
        if sel.entry(sid, key) {
            w.entry(buf, key, value);
        }
    }
}

fn tags(w: &mut Writer, buf: &mut Vec<u8>, sel: &Selection, sid: Sid, list: &[(String, String)]) {
    print_tags(w, buf, sel, sid, list.iter());
}

fn print_tags<'a>(
    w: &mut Writer,
    buf: &mut Vec<u8>,
    sel: &Selection,
    sid: Sid,
    list: impl Iterator<Item = &'a (String, String)>,
) {
    let mut list = list.peekable();
    // No tags at all: no section, as `ffprobe` prints none; tags none of
    // which is selected: an empty one.
    if !sel.shown(sid) || list.peek().is_none() {
        return;
    }
    w.header(buf, sid, None);
    for (key, value) in list {
        // Tag keys are named without regard to case (`stream_tags=duration`
        // selects `DURATION`), as `ffprobe` matches them.
        if sel.entry_ignoring_case(sid, key) {
            w.entry(buf, key, &Value::Str(value.clone()));
        }
    }
    w.footer(buf);
}

fn print_stream(
    w: &mut Writer,
    buf: &mut Vec<u8>,
    sel: &Selection,
    stream: &Stream,
    [sid, disposition, tag_sid]: [Sid; 3],
    side_data: Option<Sid>,
    [read_packets, read_frames]: [Option<u64>; 2],
) {
    w.header(buf, sid, None);
    for (key, value) in &stream.entries {
        if !sel.entry(sid, key) {
            continue;
        }
        let read = match *key {
            "nb_read_packets" => Some(read_packets),
            "nb_read_frames" => Some(read_frames),
            _ => None,
        };
        if let Some(read) = read {
            // A stream none of whose packets or frames was read has no
            // count.
            let count = read
                .filter(|n| *n > 0)
                .and_then(|n| i64::try_from(n).ok())
                .map_or(Value::Na, |n| Value::Str(n.to_string()));
            w.entry(buf, key, &count);
        } else {
            w.entry(buf, key, value);
        }
    }
    if sel.shown(disposition) {
        w.header(buf, disposition, None);
        entries(w, buf, sel, disposition, &stream.disposition);
        w.footer(buf);
    }
    tags(w, buf, sel, tag_sid, &stream.tags);
    if let Some(list) = side_data {
        let item = Sid::StreamSideData;
        if !stream.side_data.is_empty() {
            w.header(buf, list, None);
            for data in &stream.side_data {
                w.header(buf, item, Some(data.typ));
                entries(w, buf, sel, item, &data.entries);
                w.footer(buf);
            }
            w.footer(buf);
        }
    }
    w.footer(buf);
}

/// Bytes of a listing of frames held back before any is written.
const HOLD: usize = 64 << 20;

/// More bytes than a packet or a frame takes in any listing.
const MAX_ROW: usize = 4 << 10;

/// A refusal once part of the listing is written is an error: handing the
/// command over then would print that part twice.
fn late(failure: Failure, flushed: bool) -> Failure {
    match failure {
        Failure::Unsupported(text) if flushed => Failure::VideoDecode(coreav_decode::Error::new(
            coreav_decode::ErrorKind::InvalidData,
            text,
        )),
        other => other,
    }
}

/// Prints what the frame listing has ready, in order.
fn print_ready(
    w: &mut Writer,
    buf: &mut Vec<u8>,
    sel: &Selection,
    report: &Report,
    frames: &mut frames::Frames,
) {
    while let Some(item) = frames.next() {
        match item {
            frames::Item::Packet(packet) => {
                let tb = report
                    .time_bases
                    .get(packet.stream)
                    .copied()
                    .unwrap_or((1, 1));
                print_packet(w, buf, sel, report, &packet, tb);
            }
            frames::Item::Frame(row) => {
                w.header(buf, Sid::Frame, None);
                entries(w, buf, sel, Sid::Frame, &row.entries);
                if !row.side_data.is_empty() {
                    w.header(buf, Sid::FrameSideDataList, None);
                    for data in &row.side_data {
                        w.header(buf, Sid::FrameSideData, Some(data.typ));
                        entries(w, buf, sel, Sid::FrameSideData, &data.entries);
                        w.footer(buf);
                    }
                    w.footer(buf);
                }
                w.footer(buf);
            }
        }
    }
}

fn print_packet(
    w: &mut Writer,
    buf: &mut Vec<u8>,
    sel: &Selection,
    report: &Report,
    packet: &Packet,
    (num, den): (i64, i64),
) {
    let sid = Sid::Packet;
    w.header(buf, sid, None);
    // The stream's own `codec_type` (`unknown` for a track of no known
    // kind), as `ffprobe` labels its packets.
    let kind = report
        .streams
        .get(packet.stream)
        .and_then(|s| {
            s.entries.iter().find_map(|(k, v)| match (k, v) {
                (&"codec_type", Value::Str(t)) => Some(t.as_str()),
                _ => None,
            })
        })
        .unwrap_or("unknown");
    let ts = |v: Option<i64>| v.map_or(Shown::Na, Shown::Int);
    let t = |v: Option<i64>| match v.map(|v| model::time(v, num, den)) {
        Some(Value::Time(seconds)) => Shown::Time(seconds),
        _ => Shown::Na,
    };
    let flags = [
        if packet.keyframe { b'K' } else { b'_' },
        if packet.discard { b'D' } else { b'_' },
        if packet.corrupt { b'C' } else { b'_' },
    ];
    let list: [(&str, Shown<'_>); 11] = [
        ("codec_type", Shown::Str(kind)),
        (
            "stream_index",
            Shown::Int(i64::try_from(packet.stream).unwrap_or(0)),
        ),
        ("pts", ts(packet.pts)),
        ("pts_time", t(packet.pts)),
        ("dts", ts(packet.dts)),
        ("dts_time", t(packet.dts)),
        ("duration", ts(packet.duration)),
        ("duration_time", t(packet.duration)),
        (
            "size",
            Shown::Unit(
                i64::try_from(packet.size).unwrap_or(i64::MAX),
                model::Unit::Byte,
            ),
        ),
        ("pos", packet.pos.map_or(Shown::Na, Shown::Quoted)),
        (
            "flags",
            Shown::Str(std::str::from_utf8(&flags).unwrap_or_default()),
        ),
    ];
    for (key, value) in list {
        if sel.entry(sid, key) {
            w.show(buf, key, value);
        }
    }
    if !packet.side_data.is_empty() {
        w.header(buf, Sid::PacketSideDataList, None);
        for data in &packet.side_data {
            w.header(buf, Sid::PacketSideData, Some(data.typ));
            entries(w, buf, sel, Sid::PacketSideData, &data.entries);
            w.footer(buf);
        }
        w.footer(buf);
    }
    w.footer(buf);
}

/// The usage text of `coreav ffprobe -h`.
pub const USAGE: &str = "\
usage: coreav ffprobe [OPTIONS] INPUT

Experimental: values can differ from ffprobe's for MP4/MOV, Matroska/WebM
and MPEG-TS. See https://coreav.dev/docs/commands/ffprobe for field agreement.

The common ffprobe invocations, over CoreAV's own probes. Options:
  -show_format -show_streams -show_chapters -show_programs -show_packets
  -show_frames -show_error -count_packets -count_frames
  -show_entries SECTION[=KEYS][:...]
  -select_streams SPEC -read_intervals INTERVALS -f FORMAT
  -of|-print_format default|compact|csv|flat|json[=OPTIONS]
  -pretty -sexagesimal -v LEVEL -loglevel LEVEL -hide_banner -nostdin
  -show_private_data -probesize 5000000 -analyzeduration 0 -threads 1
Reads MP4, MOV, Matroska, WebM, MPEG-TS, PCM WAVE and native FLAC
files, and MP4 from standard input (-, pipe: or pipe:0). Builds with
networking also read HTTP(S) URLs. Standalone WAVE and FLAC support
format and stream sections; packet and frame inspection uses the
fallback.
Frames are decoded for MP3, FLAC and PCM, and for H.264 in a build
with CoreAV's H.264 decoder; other codecs' frames are refused.

For untrusted input, set COREAV_STRICT_SAFE=1: anything else is then
refused (exit status 4). Without it, anything else runs the ffprobe
program on PATH instead (or the one COREAV_FALLBACK names), which is
FFmpeg's C code, and says so on standard error. Help on a topic
(-h long, -h full, -h demuxer=NAME, ...) is handled the same way.
Documentation: https://coreav.dev/docs/commands/ffprobe
";
