//! Front-to-back Matroska and WebM output from packet metadata.
//!
//! [`plan`] checks the track descriptions and packet layout before any
//! output is written. [`Plan::write`] then copies payloads in the supplied
//! order, without seeking or retaining media bytes. Timestamps are
//! presentation times, not decode times; callers keep each track's
//! packets in decode order. See `docs/design/mkv-write.md`.

mod codec;
mod ebml;
mod language;
mod plan;
mod tags;

pub use codec::CodecId;
pub use plan::{Plan, plan, plan_with_metadata};
pub use tags::{describes_encoding, describes_extent, describes_sound, duration_tag, source_tags};

use crate::{DocType, Limits};

/// The size or the shape at which a picture is shown (RFC 9559
/// 5.1.4.1.28.12 to 5.1.4.1.28.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Display {
    /// The encoded size, so the pixels are square. Nothing is written.
    #[default]
    Encoded,
    /// This width and height in pixels.
    Pixels(u64, u64),
    /// This width and height in centimetres. Not permitted in WebM.
    Centimetres(u64, u64),
    /// This width and height in inches. Not permitted in WebM.
    Inches(u64, u64),
    /// The ratio of this width to this height. Not permitted in WebM.
    Ratio(u64, u64),
    /// Unknown, so a player asks the stream. Not permitted in WebM.
    Unknown,
}

/// How the picture is turned for presentation, in degrees from -180 to 180
/// (RFC 9559 5.1.4.1.28.44 and 5.1.4.1.28.46). A yaw of 180 mirrors it left to
/// right; the roll then turns it counter-clockwise.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pose {
    /// `ProjectionPoseYaw`.
    pub yaw: f64,
    /// `ProjectionPoseRoll`.
    pub roll: f64,
}

/// The parameters that differ between video and audio tracks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Media {
    /// Pixel dimensions, and those at which the picture is shown.
    Video {
        /// Encoded width in pixels.
        width: u32,
        /// Encoded height in pixels.
        height: u32,
        /// How the picture is shown, without changing the encoded size.
        display: Display,
        /// How the picture is turned; the default leaves it as encoded.
        pose: Pose,
        /// Container colour primaries, transfer, matrix and range overrides.
        /// Unspecified fields are omitted, not inferred from codec bytes.
        colour: coreav_isobmff::Color,
        /// FlagInterlaced: 0 undetermined, 1 interlaced, 2 progressive.
        interlaced: u8,
        /// FieldOrder: 0, 1, 2, 6, 9 or 14, meaningful for interlaced video.
        field_order: u8,
    },
    /// Sampling frequency, channel count and optional PCM bit depth.
    Audio {
        /// Samples per second, positive.
        sample_rate: u32,
        /// Number of channels, positive.
        channels: u32,
        /// Bits per decoded PCM sample, when known.
        bit_depth: Option<u32>,
    },
}

/// One output TrackEntry. Track numbers are the one-based slice positions.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// Mapping that defines the payload and initialization representation.
    pub codec: CodecId,
    /// The initialization bytes defined by the Matroska codec mapping.
    pub private: Vec<u8>,
    /// Audio or video parameters for this mapping.
    pub media: Media,
    /// Nanoseconds per frame, only when the caller has established cadence.
    pub default_duration_ns: Option<u64>,
    /// Decoder priming, subtracted from stored block timestamps.
    pub codec_delay_ns: u64,
    /// Nanoseconds decoded after seeking before playback can resume.
    pub seek_pre_roll_ns: u64,
    /// ISO 639-2 language code, or `und`.
    pub language: String,
    /// Optional UTF-8 track name.
    pub name: Option<String>,
    /// What the track is for.
    pub flags: Flags,
}

/// The flags of a track (RFC 9559 5.1.4.1.5 to 5.1.4.1.11). WebM has only the
/// first two, and the others are not written there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Flags {
    /// Whether this track is selected by default.
    pub default: bool,
    /// Shown even where the viewer did not ask for it.
    pub forced: bool,
    /// For viewers who hear badly.
    pub hearing_impaired: bool,
    /// For viewers who see badly.
    pub visual_impaired: bool,
    /// Whether it is in the content's original language, where that is known.
    pub original: Option<bool>,
    /// Commentary.
    pub commentary: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            default: true,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: None,
            commentary: false,
        }
    }
}

/// One packet, in the caller's storage order. Payloads are not retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Zero-based position in the track slice passed to [`plan`].
    pub track: usize,
    /// Presentation time after subtracting CodecDelay, in nanoseconds.
    pub pts_ns: i64,
    /// Presentation duration before DiscardPadding, in nanoseconds.
    pub duration_ns: Option<u64>,
    /// Exact payload byte count.
    pub size: u64,
    /// A random access point that does not depend on another block.
    pub keyframe: bool,
    /// Decode this frame without displaying it.
    pub invisible: bool,
    /// Positive trims the end, negative trims the beginning, in nanoseconds.
    pub discard_padding_ns: Option<i64>,
}

/// Segment properties. Every timestamp is rounded to the nearest tick,
/// with half ticks rounded toward positive infinity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Matroska, or its codec-restricted WebM profile.
    pub doc_type: DocType,
    /// Nanoseconds per Segment Tick; 1,000,000 is the interoperable default.
    pub timestamp_scale_ns: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            doc_type: DocType::Matroska,
            timestamp_scale_ns: 1_000_000,
        }
    }
}

/// What the file says about itself beside its tracks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    /// Segment title.
    pub title: Option<String>,
    /// Tags of the whole file, of single tracks and of single chapters.
    pub tags: Vec<Tag>,
    /// The chapters, all in one edition.
    pub chapters: Vec<Chapter>,
    /// Segment Duration in nanoseconds, when it is not the greatest
    /// presentation end of the packets.
    pub duration_ns: Option<u64>,
}

impl Metadata {
    /// How many titles, names and tags of the file and its `tracks` have the
    /// character U+FFFD, which stands for bytes of the source that are not
    /// UTF-8.
    pub fn replaced_texts(&self, tracks: &[Track]) -> usize {
        let is_replaced = |text: &str| text.contains(char::REPLACEMENT_CHARACTER);
        let chapters = self.chapters.iter().map(|chapter| &chapter.title);
        let titles = std::iter::once(&self.title).chain(chapters);
        let titles = titles.chain(tracks.iter().map(|track| &track.name));
        let titles = titles.flatten().filter(|title| is_replaced(title));
        let tags = self.tags.iter();
        let tags = tags.filter(|tag| is_replaced(&tag.name) || is_replaced(&tag.value));
        titles.count() + tags.count()
    }
}

/// One chapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    /// ChapterUID, not 0 and of no other chapter.
    pub uid: u64,
    /// Start in nanoseconds.
    pub start_ns: u64,
    /// End in nanoseconds, not before the start.
    pub end_ns: u64,
    /// UTF-8 title, in no stated language.
    pub title: Option<String>,
}

/// What a tag is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// The whole file.
    File,
    /// The track at this position in the track slice.
    Track(usize),
    /// The chapter at this position in [`Metadata::chapters`]. WebM has no
    /// such tags, and they are not written there.
    Chapter(usize),
}

/// One UTF-8 tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// What it is about.
    pub target: Target,
    /// TagName, by convention in upper case.
    pub name: String,
    /// TagLanguage, an ISO 639-2 code; none is written for `None`.
    pub language: Option<String>,
    /// TagString.
    pub value: String,
}

/// Output work and memory bounds. The parser's limits also bound a writer:
/// tracks, retained track metadata, packet bytes, layout/index bytes and
/// packet count (`max_block_work`).
pub type WriteLimits = Limits;

/// What each packet counts against `max_index_bytes`: the [`Packet`], the
/// layout that [`plan`] makes of it, and what the caller keeps to find its
/// payload.
pub const PACKET_CHARGE: u64 = 256;
