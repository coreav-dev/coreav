//! Memory-safe writing of ISO base media files by stream copy.
//!
//! Three entry points, none of which decodes anything: [`extract_audio`]
//! copies one AAC track of an MP4/MOV file into a new M4A file,
//! [`clip_mp4`] cuts a keyframe-aligned clip of one video track and at most
//! one AAC track into a new MP4 file, [`clip_audio_mp4`] a clip of one AAC
//! track alone, and [`remux_mp4`] rewrites a whole MP4/MOV file as an MP4 file with the
//! movie box first (`docs/design/remux.md`), and [`remux_matroska`]
//! rewrites a Matroska or WebM file as MP4 (`docs/design/mkv-remux.md`);
//! [`remux_mp4_replacing`] and [`remux_matroska_replacing`] do the same
//! with one video stream's samples taken from a [`Replacement`] (the
//! output of `coreav transcode`'s encoder).
//! The [`mux`] module is the shared writer under both remuxes. The source is
//! untrusted; it is read through `coreav-isobmff` under the
//! caller's [`Limits`](coreav_isobmff::Limits), and malformed input produces an [`ExtractError`],
//! never a panic. The output is written front to back to any
//! [`std::io::Write`], so it can go to a pipe or an upload stream.
//!
//! ```
//! use coreav_isobmff::{Allowlist, Limits, SliceSource};
//! use coreav_isobmff_write::{HeaderMetadata, TrackChoice, extract_audio};
//!
//! let not_a_movie = b"RIFF\x24\x00\x00\x00AVI LIST";
//! let mut out = Vec::new();
//! let result = extract_audio(
//!     SliceSource::new(not_a_movie),
//!     &Limits::default(),
//!     &Allowlist::default(),
//!     TrackChoice::FirstAudio,
//!     HeaderMetadata::Copy,
//!     &mut out,
//! );
//! assert!(result.is_err());
//! assert!(out.is_empty());
//! ```

mod audio;
mod boxes;
mod chapters;
mod clip;
mod copy;
mod covers;
mod cut;
pub mod flv_output;
pub mod hls;
mod item_list;
mod join;
mod m4a;
mod matroska;
pub mod mkv_output;
mod moov;
pub mod mux;
mod rational;
mod remux;
mod replace;
mod sanitize;
mod scan;
mod split;
mod tables;
mod timecode;
pub mod ts_output;

pub use chapters::chapters_within;
pub use clip::{clip_audio_mp4, clip_mp4, clip_mp4_input_seek, clip_mp4_range};
pub use item_list::{AudioTags, SourceTags, mp4_holds_tag};
pub use join::join_mp4;
pub use m4a::{KeptCovers, extract_audio, extract_audio_from};
pub use matroska::{
    DroppedAdditions, MAX_LISTED_ADDITIONS, MatroskaDroppedTrack, MatroskaRemuxError,
    MatroskaRemuxOptions, MatroskaRemuxSummary, MatroskaRemuxTrack, check_matroska_aac_copy,
    language as mp4_language, remux_matroska, remux_matroska_compatible, remux_matroska_replacing,
};
pub use remux::{
    remux_mp4, remux_mp4_inputs, remux_mp4_inputs_with_options, remux_mp4_replacing, sanitize_mp4,
};
pub use replace::{
    AudioReplacement, AudioSample, FrameClock, OwnEnd, Replacement, ReplacementSample,
    Replacements, Rotation, mp4_audio_samples, roll_boxes,
};
pub use split::split_mp4;
pub use timecode::Timecode;

use core::fmt;
use coreav_isobmff::{Codec, Error, FourCc, Rational, TrackKind};

/// What [`extract_audio`] carries over from the source besides the samples
/// and their timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderMetadata {
    /// The creation and modification times of the movie, track and media
    /// headers, the media header's language, the track's handler name, and the `udta` and
    /// `meta` boxes of the movie and of the track as stored, without their
    /// cover pictures (every item list entry `ListKey::is_cover` names) and
    /// without an `iTunSMPB` item
    /// that became the output's edit list.
    Copy,
    /// None of them: the times are written as 0 ("not set"), the language
    /// as `und`, the generic handler name, and no `udta` or `meta` box.
    Clear,
    /// The media header's creation time as the creation and modification
    /// time of every header, the language `und`, the generic handler name,
    /// and no `udta` or `meta` box.
    MediaTime,
}

/// Which track to extract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackChoice {
    /// The first audio track the allowlist keeps.
    FirstAudio,
    /// The track at this position among all tracks of the file, dropped
    /// streams included (`Track::stream_index`).
    Stream(usize),
}

/// What [`extract_audio`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Position of the extracted track among all tracks of the source.
    pub stream_index: usize,
    /// `track_ID` of the extracted track in the source.
    pub track_id: u32,
    /// Samples copied.
    pub samples: u32,
    /// Bytes written to the output.
    pub bytes_written: u64,
    /// Media timescale of the source track; the output's is a multiple of it
    /// for HE-AAC ([`extract_audio`]).
    pub timescale: u32,
    /// Sum of the decode durations, in media ticks of `timescale`.
    pub duration: u64,
    /// As [`RemuxSummary::uncopied_metadata`], and where the other boxes are
    /// that were left out with a cover picture to keep in them.
    pub uncopied_metadata: Vec<core::ops::Range<u64>>,
    /// As [`RemuxSummary::metadata_too_large`].
    pub metadata_too_large: bool,
}

/// Which video track a clip keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoChoice {
    /// The first video track the allowlist keeps.
    First,
    /// The track at this position among all tracks of the file, dropped
    /// streams included (`Track::stream_index`).
    Stream(usize),
}

/// Which audio track a clip keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioChoice {
    /// The first audio track the allowlist keeps, if any; the clip fails
    /// when it is not AAC.
    First,
    /// The track at this position among all tracks of the file.
    Stream(usize),
    /// No audio.
    None,
}

/// What [`clip_mp4`] cuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipOptions {
    /// The video track.
    pub video: VideoChoice,
    /// The audio track.
    pub audio: AudioChoice,
    /// Start on the source's presentation timeline, in seconds, at least 0.
    pub start: Rational,
    /// End in seconds, after `start`; `None` for the end of the video.
    pub end: Option<Rational>,
}

/// One track of a clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipTrack {
    /// Position of the track among all tracks of the source.
    pub stream_index: usize,
    /// `track_ID` of the track in the source.
    pub track_id: u32,
    /// The track's codec.
    pub codec: Codec,
    /// Zero-based number of the first copied sample in the source track
    /// (`Packet::sample`); the copied samples follow it in order.
    pub first_sample: u64,
    /// Samples copied.
    pub samples: u32,
    /// Media timescale (that of the source track).
    pub timescale: u32,
    /// Sum of the copied decode durations, in media ticks.
    pub duration: u64,
}

/// Why a track of the source is not in a clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOutReason {
    /// Not the chosen video or audio track.
    NotSelected,
    /// The chosen audio track presents nothing inside the clip.
    NoSamplesInClip,
    /// Dropped by the allowlist.
    CodecNotAllowed,
}

/// A track of the source that is not in a clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeftOut {
    /// Position of the track among all tracks of the source.
    pub stream_index: usize,
    /// `track_ID` of the track in the source.
    pub track_id: u32,
    /// Why.
    pub reason: LeftOutReason,
}

/// What [`clip_audio_mp4`] cuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioClipOptions {
    /// The audio track: the first one the allowlist keeps, or the track at
    /// a position among all tracks of the file.
    pub audio: TrackChoice,
    /// Start on the source's presentation timeline, in seconds, at least 0.
    pub start: Rational,
    /// End in seconds, after `start`; `None` for the end of the track.
    pub end: Option<Rational>,
}

/// What [`clip_audio_mp4`] wrote. Times are exact, in seconds on the
/// source's presentation timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioClipSummary {
    /// The audio track.
    pub audio: ClipTrack,
    /// The requested start: the output's time 0.
    pub start: Rational,
    /// The requested end, `None` for the end of the track.
    pub end: Option<Rational>,
    /// Where the clip ends: the end of the audio's edits as written.
    pub written_end: Rational,
    /// Bytes written to the output.
    pub bytes_written: u64,
    /// Tracks of the source that are not in the clip.
    pub left_out: Vec<LeftOut>,
    /// As [`RemuxSummary::metadata_too_large`], for what a part of the source
    /// keeps.
    pub metadata_too_large: bool,
}

/// What [`clip_mp4`] wrote. Times are exact, in seconds on the source's
/// presentation timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipSummary {
    /// The video track.
    pub video: ClipTrack,
    /// The audio track, if the clip has one.
    pub audio: Option<ClipTrack>,
    /// The requested start.
    pub start: Rational,
    /// Where presentation starts on the source timeline; the output's time 0.
    /// Native clipping may snap to an earlier sync sample. Audio-bearing
    /// input-seek copies use the requested start and hide decode pre-roll.
    pub snapped_start: Rational,
    /// The requested end, `None` for the end of the video.
    pub end: Option<Rational>,
    /// Where the clip ends: the end of the video edit as written, rounded
    /// up to a whole video tick.
    pub written_end: Rational,
    /// Bytes written to the output.
    pub bytes_written: u64,
    /// Tracks of the source that are not in the clip.
    pub left_out: Vec<LeftOut>,
    /// Child boxes of the video sample entry that the clip does not copy:
    /// all but the codec configuration, `pasp`, `clap`, `colr` and `btrt`.
    pub boxes_left_out: Vec<FourCc>,
    /// As [`RemuxSummary::metadata_too_large`], for what a part of the source
    /// keeps.
    pub metadata_too_large: bool,
}

/// What [`remux_mp4`] does with a stream it cannot copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnUnsupported {
    /// Leave the stream out and list it in the summary.
    #[default]
    Drop,
    /// Fail before writing anything.
    Fail,
}

/// The maximum-bitrate hint used when normalizing copied audio metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopiedAudioBitRate {
    /// Inherit the average from the source's stored sample clock.
    FromSource,
    /// Use an explicit request in bits per second, including zero.
    Requested(u32),
}

/// What [`remux_mp4`] copies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemuxOptions {
    /// Normalize copied AAC, MP3 and Opus bitrate metadata with this maximum
    /// hint. `None` preserves metadata; other codecs and replacements are unchanged.
    pub copied_audio_bit_rate: Option<CopiedAudioBitRate>,
    /// Store copied packets in edited decode-time order, with output track
    /// order breaking ties. Uses one sample per chunk under the existing
    /// table budget. Unsupported edit clocks fail before writing; native
    /// remux defaults retain their approximately one-second chunks.
    pub interleave_packets: bool,
    /// With `interleave_packets`, order the packets of a stream whose delay
    /// ends between two of its media ticks by the nearest one, as `ffmpeg`
    /// reads it; its edit is stored unchanged. Otherwise it is refused.
    pub round_delays: bool,
    /// Derive track and media durations from copied samples and validated
    /// edits instead of preserving declared header overrides. Single-source
    /// copy only, without replacements. The default keeps the native remux
    /// preservation policy. An origin also recomputes the durations.
    /// Multiple or unmodeled edits and videos with a later sample composed
    /// before the first are refused before writing. A simple edit must cover
    /// the copied presentation, except for a partial final AAC sample. An
    /// overlong AAC edit is shortened only to an end exactly representable
    /// in the source movie clock; other out-of-range endpoints refuse.
    pub rebuild_durations: bool,
    /// Enable the first video track when the output would have none enabled,
    /// and the same for audio, as `ffmpeg` does. The default keeps every
    /// source track's flags.
    pub enable_first_tracks: bool,
    /// List the compatible brands that `ffmpeg` lists for the tracks, in its
    /// order. The default keeps the native list.
    pub ffmpeg_brands: bool,
    /// Subtract this positive time from the presentation of every kept
    /// stream of one unfragmented source: a file's start, for a copy that
    /// starts at 0. Each stream must start at or after it, both in the
    /// stream's media ticks: with an edit list at the end of its leading
    /// empty edits, which become shorter; without one at its first composition
    /// time, which must be the earliest, with decoding from 0. An unedited
    /// stream gets an exact edit, whose clock must fit a 32-bit common movie
    /// timescale. Every sample is retained, and durations are recomputed as
    /// with `rebuild_durations`; several media edits are kept as they are
    /// unless `rebuild_durations` refuses them. Replacements are not accepted. `None`
    /// preserves the source timeline, as the native remux command does.
    pub origin: Option<Rational>,
    /// Stream indexes to keep (`Track::stream_index`), in the output's
    /// order, a stream named twice written as two tracks; `None` for every
    /// stream that can be copied, in source order. A named stream that
    /// cannot be copied fails the remux.
    pub streams: Option<Vec<usize>>,
    /// What happens to a stream that cannot be copied.
    pub on_unsupported: OnUnsupported,
    /// What happens to metadata.
    pub metadata: Metadata,
    /// Cover pictures of the movie's item lists to leave out (`covr`, or
    /// the QuickTime `com.apple.quicktime.artwork` key), each named by
    /// where its `data` box's value starts in the file (`ItemData::offset`
    /// of `coreav_isobmff::metadata`). The `data` box is left out of the
    /// copied `udta` or `meta` box, with its item when no other `data`
    /// box remains, and listed as dropped (`not_carried`). An offset that
    /// starts no `data` value of the movie's item lists fails the remux
    /// with `NoSuchTrack` before anything is written. Sanitization writes
    /// no item list, so it ignores this.
    pub left_out_covers: Vec<u64>,
    /// Timecode tracks to write after the copied streams, which the summary
    /// does not list. All of them are left out when one cannot be counted or
    /// does not fit the limits beside the copied streams. Replacements are
    /// not accepted beside them.
    pub timecodes: Vec<StreamTimecode>,
    /// Chapters to write as a text track after the others, in order of their
    /// starts. The track is left out when it does not fit the limits beside
    /// the copied streams.
    pub chapters: Chapters,
}

/// The chapters of an output, in order of their starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chapters {
    /// The chapters.
    pub list: Vec<Chapter>,
    /// Ticks per second of their track, which are halved for a chapter of 2^31
    /// ticks or more. `None` or 0 for those that FFmpeg's copy of the same
    /// streams has. An encode can state those of its encoders with
    /// [`Chapters::beside`].
    pub clock: Option<u32>,
    /// Writes them as a Nero list (`chpl`) too, unless the track is left out,
    /// and leaves out one that an MP4 source has. The list has the first 255,
    /// and at most 255 bytes of a title.
    pub nero_list: bool,
}

impl Chapters {
    /// The chapters of an encode, with the clock that FFmpeg gives their
    /// track beside streams with these clocks, and a Nero list.
    pub fn beside(list: Vec<Chapter>, streams: impl IntoIterator<Item = u32>) -> Self {
        Self {
            clock: Some(chapters::clock(streams)),
            nero_list: !list.is_empty(),
            list,
        }
    }
}

impl FromIterator<Chapter> for Chapters {
    fn from_iter<T: IntoIterator<Item = Chapter>>(chapters: T) -> Self {
        Self {
            list: chapters.into_iter().collect(),
            ..Self::default()
        }
    }
}

/// A chapter to write into a copy. The first starts at 0 there, and one that
/// ends before the next starts lasts until then.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chapter {
    /// Start in nanoseconds.
    pub start_ns: u64,
    /// End in nanoseconds.
    pub end_ns: u64,
    /// The title, which can be empty. What does not fit 65,535 bytes is cut
    /// off. The track has only chapters with a title, a Nero list all.
    pub title: Option<String>,
    /// Whether the character U+FFFD replaces bytes of the source in the title.
    pub replaced: bool,
}

/// A timecode track to write for one video stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamTimecode {
    /// Position of the video among the output's streams, each named once.
    pub stream: usize,
    /// The timecode of its first frame.
    pub timecode: Timecode,
}

/// A stream of one source in [`remux_mp4_inputs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputStream {
    /// Position of the source in the input list.
    pub input: usize,
    /// Position of the stream in that source.
    pub stream: usize,
}

/// Optional compatibility policies for [`remux_mp4_inputs_with_options`].
/// Defaults retain the native layout and declared header durations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemuxInputsOptions {
    /// Order audiovisual chunks by final edited decode time, one sample each.
    /// Additional chunks consume the existing table allowance.
    pub interleave_packets: bool,
    /// As [`RemuxOptions::round_delays`].
    pub round_delays: bool,
    /// Reconstruct header durations from complete validated sample/edit windows.
    /// Unsupported timing refuses before output rather than being approximated.
    pub rebuild_durations: bool,
    /// As [`RemuxOptions::enable_first_tracks`].
    pub enable_first_tracks: bool,
    /// As [`RemuxOptions::ffmpeg_brands`].
    pub ffmpeg_brands: bool,
    /// The origin of each source, as [`RemuxOptions::origin`] describes it;
    /// 0, or none for the last sources, preserves that source's timeline.
    pub origins: Vec<Rational>,
    /// As [`RemuxOptions::timecodes`].
    pub timecodes: Vec<StreamTimecode>,
    /// As [`RemuxOptions::chapters`].
    pub chapters: Chapters,
    /// The output's movie timescale, a multiple of input zero's, instead of
    /// input zero's; the other inputs' must divide it. The output may still
    /// need a multiple of it. One above 2^31 - 1, which FFmpeg reads as
    /// negative, is refused when this is set or the inputs' clocks differ.
    pub movie_timescale: Option<u32>,
    /// Whether the sound was encoded from input zero's: the tags that measure
    /// that sound or count its samples are then left out.
    pub encoded_sound: bool,
}

/// The most source files accepted by [`remux_mp4_inputs`].
pub const MAX_REMUX_INPUTS: usize = 16;

/// What [`remux_mp4`] does with metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Metadata {
    /// Copy the movie's and the tracks' `udta` and `meta` boxes, the sample
    /// entries' child boxes and the header fields as stored
    /// (`docs/design/remux.md`).
    #[default]
    Copy,
    /// Sanitize (`docs/design/sanitize.md`): write only allowlisted boxes,
    /// so no `udta` or `meta` box, no vendor box and no compressor name;
    /// clear the header fields `Keep` does not keep; report everything
    /// left out.
    Sanitize(Keep),
}

/// What sanitization keeps besides the media: header fields, and two
/// metadata items that change how the file plays, written again from what
/// they say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keep {
    /// The track header's transformation matrix (the display rotation);
    /// otherwise the identity matrix is written.
    pub rotation: bool,
    /// The media header's language; otherwise `und` is written.
    pub language: bool,
    /// The creation and modification times of the movie, track and media
    /// headers; otherwise 0 ("not set") is written.
    pub creation_times: bool,
    /// Gapless playback information (the `iTunSMPB` item: encoder delay and
    /// padding, which players trim), written in its canonical form.
    pub gapless: bool,
    /// The tracks' `kind` boxes (ISO/IEC 14496-12 8.10.4: a track's role,
    /// such as a forced subtitle track), when the scheme and value are
    /// from the DASH role or HTML kind vocabularies.
    pub kinds: bool,
}

impl Keep {
    /// Keep none of them.
    pub const NOTHING: Self = Self {
        rotation: false,
        language: false,
        creation_times: false,
        gapless: false,
        kinds: false,
    };
}

impl Default for Keep {
    /// Rotation, language, gapless information and track kinds, which change
    /// how the file plays and say nothing about who made it or where; not
    /// the creation times.
    fn default() -> Self {
        Self {
            rotation: true,
            language: true,
            creation_times: false,
            gapless: true,
            kinds: true,
        }
    }
}

/// One stream of a remuxed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemuxTrack {
    /// Position of the track among all tracks of the source.
    pub stream_index: usize,
    /// `track_ID` of the track in the source.
    pub source_track_id: u32,
    /// `track_ID` in the output: the kept tracks are numbered from 1 in
    /// output order.
    pub track_id: u32,
    /// The track's kind.
    pub kind: TrackKind,
    /// The track's codec.
    pub codec: Codec,
    /// Samples copied: all of the source track's; for the replaced stream
    /// of [`remux_mp4_replacing`], the replacement's.
    pub samples: u32,
    /// Media timescale (that of the source track).
    pub timescale: u32,
    /// Sum of the decode durations, in media ticks.
    pub duration: u64,
    /// The stream's samples are the replacement's of
    /// [`remux_mp4_replacing`], not the source's; `codec` is then the
    /// replacement's.
    pub replaced: bool,
}

/// Why a stream of the source is not in a remuxed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackDropReason {
    /// Not among [`RemuxOptions::streams`].
    NotSelected,
    /// Dropped by the allowlist.
    CodecNotAllowed,
    /// The stream cannot be copied to MP4, for this reason.
    Unsupported {
        /// Why, in English.
        reason: &'static str,
    },
}

/// A stream of the source that is not in a remuxed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DroppedTrack {
    /// Position of the track among all tracks of the source.
    pub stream_index: usize,
    /// `track_ID` of the track in the source.
    pub track_id: u32,
    /// Why.
    pub reason: TrackDropReason,
}

/// Why a box of the source is not in a remuxed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxDropReason {
    /// The remux does not carry boxes of this type here: the output
    /// rebuilds or leaves out what they describe (`docs/design/remux.md`).
    NotCarried,
    /// A metadata box beyond what [`Limits::max_retained_bytes`] leaves.
    ///
    /// [`Limits::max_retained_bytes`]: coreav_isobmff::Limits::max_retained_bytes
    TooLarge,
    /// Removed by sanitization: a metadata box or item, or a sample entry
    /// child outside the allowlist.
    Sanitized,
}

/// What a removed metadata item describes, from its type or key
/// (`docs/design/sanitize.md`); a hint for the summary, not a guarantee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataKind {
    /// A place, such as `\xa9xyz`, `loci` or a `...location...` key.
    Location,
    /// The recording device or software, such as `\xa9mak`, `\xa9mod`,
    /// `\xa9swr`, `\xa9too` or a `make`, `model` or `software` key.
    Device,
    /// A date, such as `\xa9day` or a `creationdate` key.
    Date,
    /// Anything else.
    Other,
}

/// A box of the source that is not in a remuxed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedBox {
    /// The kept stream the box belongs to; `None` outside the tracks.
    pub stream_index: Option<usize>,
    /// Box types from the top level down to the box itself, such as
    /// `moov`, `trak`, `mdia`, `minf`, `stbl`, `sgpd`.
    pub path: Vec<FourCc>,
    /// Absolute offset of the box in the source.
    pub offset: u64,
    /// Size of the box, header included.
    pub size: u64,
    /// Why.
    pub reason: BoxDropReason,
    /// For a sanitized metadata item, what it describes.
    pub kind: Option<MetadataKind>,
    /// For a QuickTime metadata key (in a `keys` box), an item that refers
    /// to one, or a free-form item (`----`), the name, such as
    /// `com.apple.quicktime.location.ISO6709`: only when it reads as an
    /// identifier (letters, digits, `.`, `_`, `-`, at most 64 bytes), so
    /// that a name holding a value is not repeated.
    pub name: Option<String>,
}

/// A header field that sanitization cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearedField {
    /// Creation and modification times, written as 0.
    CreationTime,
    /// A transformation matrix other than the identity, written as the
    /// identity.
    Rotation,
    /// A language other than `und`, written as `und`.
    Language,
    /// A visual sample entry's compressor name, written empty.
    CompressorName,
    /// Parts of allowlisted sample entry boxes beyond their defined fields,
    /// left out: NAL units other than parameter sets in an H.264 or HEVC
    /// configuration (SEI, which encoders fill with their name and
    /// settings), bytes past a fixed-layout box's fields, unknown children of
    /// a spherical video box.
    SampleEntryExtras,
    /// The metadata source (the tool or camera) of a spherical video
    /// header, written empty.
    SphericalSource,
}

/// A header field of the source that sanitization cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cleared {
    /// The kept stream; `None` for the movie header.
    pub stream_index: Option<usize>,
    /// Which field.
    pub field: ClearedField,
}

/// What [`remux_mp4`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemuxSummary {
    /// The kept streams, in output order (`RemuxOptions::streams`).
    pub tracks: Vec<RemuxTrack>,
    /// The streams of the source that are not in the output, in source
    /// order.
    pub dropped_tracks: Vec<DroppedTrack>,
    /// Boxes of the source that are not in the output, each once (those
    /// of dropped streams are not listed): those outside the tracks, then
    /// each kept stream's in source order, then the boxes too large to
    /// copy; each group in file order; at most 256.
    pub dropped_boxes: Vec<DroppedBox>,
    /// Dropped boxes beyond those listed.
    pub dropped_boxes_not_listed: u64,
    /// Where the movie's `udta` and `meta` boxes that are too large to copy
    /// are in the source, with every cover picture in them.
    pub uncopied_metadata: Vec<core::ops::Range<u64>>,
    /// Whether one of those boxes is larger than what
    /// [`Limits::max_retained_bytes`](coreav_isobmff::Limits::max_retained_bytes)
    /// leaves. Not set for a box that is left out because there are too many.
    pub metadata_too_large: bool,
    /// How many of the chapter titles in the output are [`Chapter::replaced`].
    pub replaced_titles: usize,
    /// Header fields that sanitization cleared, in source order.
    pub cleared: Vec<Cleared>,
    /// Whether the source's movie box already came before its media data.
    pub source_moov_first: bool,
    /// Bytes written to the output.
    pub bytes_written: u64,
}

/// Where [`split_mp4`] cuts. A cut is made at a clean cut point: a video
/// sync sample that every sample before it in decode order is presented
/// before, and every sample after it is presented after
/// (`docs/design/split.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitAt {
    /// At the latest clean cut point at or before each multiple of this
    /// many seconds (more than 0) on the source's presentation timeline.
    Every(Rational),
    /// At the latest clean cut point at or before each of these times, in
    /// seconds on the source's presentation timeline, increasing.
    Times(Vec<Rational>),
}

/// What [`split_mp4`] keeps and where it cuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitOptions {
    /// The video track.
    pub video: VideoChoice,
    /// The audio track, chosen as for a clip.
    pub audio: AudioChoice,
    /// Where to cut.
    pub at: SplitAt,
    /// Every segment has what describes the source, as
    /// [`clip_mp4_range`] keeps it.
    pub keep_tags: bool,
}

/// One segment written by [`split_mp4`]. Times are exact, in seconds on the
/// source's presentation timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    /// The segment's time 0: where its video starts, or its audio when that
    /// starts earlier (only in the first segment).
    pub start: Rational,
    /// Where its video starts: the cut, or the video's start for the first
    /// segment.
    pub video_start: Rational,
    /// Where its video ends: the next cut, or the video's end rounded up to
    /// a whole video tick for the last segment.
    pub end: Rational,
    /// The video samples it holds.
    pub video: ClipTrack,
    /// The audio samples it holds, if any.
    pub audio: Option<ClipTrack>,
    /// Bytes written to its output.
    pub bytes_written: u64,
}

/// What [`split_mp4`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitSummary {
    /// The segments, in order. Together they hold every sample of the kept
    /// tracks exactly once.
    pub segments: Vec<Segment>,
    /// Tracks of the source that are not in the segments.
    pub left_out: Vec<LeftOut>,
    /// Child boxes of the video sample entry that are not copied.
    pub boxes_left_out: Vec<FourCc>,
    /// As [`RemuxSummary::metadata_too_large`], for what a part of the source
    /// keeps.
    pub metadata_too_large: bool,
}

/// Which audio [`join_mp4`] keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinAudio {
    /// The first audio track of every input, which must be AAC, FLAC, ALAC,
    /// AC-3 or E-AC-3; the inputs must all have one or all have none.
    First,
    /// The audio stream at this index (`Track::stream_index`) of every
    /// input, which must be AAC, FLAC, ALAC, AC-3 or E-AC-3, as the concat
    /// demuxer of `ffmpeg` pairs
    /// streams by index; a stream the allowlist leaves out fails with
    /// `Error::CodecNotAllowed` instead of being skipped.
    Stream(usize),
    /// No audio.
    None,
}

/// Where [`join_mp4`] places each input on the output's timeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    /// Each input after the ones before, as early as neither its video nor
    /// its audio overlaps theirs, and at most 250 ms before all of them end,
    /// by exact times: a video can play for less than a tick longer
    /// (`docs/design/join.md`, "Timing").
    #[default]
    AfterVideo,
    /// The output time of each input's time 0, in seconds, from the first
    /// input's (0 for the first), rounded to the video's timescale, halves
    /// away from zero: the concat demuxer of `ffmpeg` places each file
    /// after the previous ones' durations (`docs/design/join.md`, "Placed
    /// as the concat demuxer places them"). A first offset other than 0, or
    /// an input whose video would start before the previous input's video
    /// ends, fails the join.
    At(Vec<Rational>),
}

/// What [`join_mp4`] keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinOptions {
    /// The video: the first video track of every input the allowlist keeps
    /// (`VideoChoice::First`), or the stream at this index of every input
    /// (`VideoChoice::Stream`, which `coreav ffmpeg` uses as the concat
    /// demuxer pairs streams by index; a stream the allowlist leaves out
    /// fails with `Error::CodecNotAllowed` instead of being skipped).
    pub video: VideoChoice,
    /// The audio.
    pub audio: JoinAudio,
    /// Where each input goes.
    pub placement: Placement,
    /// Compatibility output metadata and AVC sample validation.
    pub compatibility: Option<JoinCompatibility>,
}

/// Metadata supplied by a compatibility caller rather than a native encoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinCompatibility {
    /// Format-level encoder identification written to the output metadata.
    pub muxer_encoder: String,
    /// Fail on AAC that FFmpeg's `aac_adtstoasc` filter may change instead
    /// of copying it: a track whose `AudioSpecificConfig` is unreadable or
    /// names another object type than AAC Main, LC, SSR, LTP, LD or ELD, or a
    /// packet that is shorter than two bytes or starts with an ADTS sync word
    /// (ISO/IEC 14496-3 1.A.3.2.1).
    pub aac_adtstoasc: bool,
}

/// One input of a join. Times are exact, in seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinedInput {
    /// Its video track, every sample of it.
    pub video: ClipTrack,
    /// Its audio track, every sample of it, if the join has audio.
    pub audio: Option<ClipTrack>,
    /// Output time of the input's time 0: a time `t` on the input's own
    /// presentation timeline is presented at `t + offset` in the output.
    pub offset: Rational,
    /// The same for its audio: `offset`, or less than a video tick earlier
    /// where its exact time lies between two video ticks.
    pub audio_offset: Rational,
    /// Where its video starts and ends in the output; the next input's
    /// video starts at `video_end`.
    pub video_start: Rational,
    /// See `video_start`.
    pub video_end: Rational,
    /// Ticks added to the decode duration of its last video sample, so that
    /// none of its frames is presented in the next input's media time.
    pub extended: u64,
    /// The input states another turn of its video than the first input does.
    /// The output has the first input's for all of its video.
    pub turned_as_first: bool,
    /// Tracks of the input that are not in the output.
    pub left_out: Vec<LeftOut>,
}

/// What [`join_mp4`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinSummary {
    /// The inputs, in order.
    pub inputs: Vec<JoinedInput>,
    /// Entries of the output's video edit list, empty edits included.
    pub video_edits: usize,
    /// Entries of the output's audio edit list (0 without one or without
    /// audio).
    pub audio_edits: usize,
    /// Length of the output's video, in seconds.
    pub duration: Rational,
    /// Bytes written.
    pub bytes_written: u64,
    /// Child boxes of the video sample entry that are not copied.
    pub boxes_left_out: Vec<FourCc>,
}

/// A track of a join, for messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinTrack {
    /// The video track.
    Video,
    /// The audio track.
    Audio,
}

impl fmt::Display for JoinTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Video => "video",
            Self::Audio => "audio",
        })
    }
}

/// How an input differs from the first input, so that the two cannot share
/// one track (`docs/design/join.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mismatch {
    /// The input has an audio track and the first has none, or the reverse.
    AudioTrack {
        /// Whether this input has one.
        present: bool,
    },
    /// A different codec.
    Codec {
        /// The track.
        track: JoinTrack,
        /// The first input's codec.
        first: Codec,
        /// This input's codec.
        this: Codec,
    },
    /// A different sample entry type (such as `avc1` against `avc3`).
    EntryType {
        /// The track.
        track: JoinTrack,
        /// The first input's.
        first: FourCc,
        /// This input's.
        this: FourCc,
    },
    /// A different codec configuration (`avcC`, `hvcC`, `av1C`, `vpcC`, or
    /// the AAC decoder configuration in `esds`).
    Configuration {
        /// The track.
        track: JoinTrack,
        /// The configuration box.
        kind: FourCc,
    },
    /// A different coded size.
    CodedSize {
        /// The first input's width and height.
        first: (u16, u16),
        /// This input's.
        this: (u16, u16),
    },
    /// A different `pasp`, `clap` or `colr` box, or one that only one of
    /// the two has.
    EntryBox {
        /// The box type.
        kind: FourCc,
    },
    /// A different channel count.
    Channels {
        /// The first input's.
        first: u32,
        /// This input's.
        this: u32,
    },
    /// A different sample rate.
    SampleRate {
        /// The first input's.
        first: u32,
        /// This input's.
        this: u32,
    },
    /// A different media timescale.
    Timescale {
        /// The track.
        track: JoinTrack,
        /// The first input's.
        first: u32,
        /// This input's.
        this: u32,
    },
    /// A different transformation matrix (rotation) in the video's track
    /// header.
    Matrix,
    /// A different display size in the video's track header.
    DisplaySize {
        /// The first input's width and height, 16.16 fixed point.
        first: (u32, u32),
        /// This input's.
        this: (u32, u32),
    },
}

/// A codec's name in messages.
fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Av1 => "AV1",
        Codec::Vp9 => "VP9",
        Codec::ProRes => "ProRes",
        Codec::Aac => "AAC",
        Codec::Mp3 => "MP3",
        Codec::Opus => "Opus",
        Codec::Flac => "FLAC",
        Codec::Alac => "ALAC",
        Codec::Ac3 => "AC-3",
        Codec::Eac3 => "E-AC-3",
        Codec::Pcm => "PCM",
        Codec::TimedText => "timed text",
        Codec::Timecode => "timecode",
        _ => "another codec",
    }
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fixed = |v: u32| f64::from(v) / 65_536.0;
        match self {
            Self::AudioTrack { present: true } => f.write_str(
                "it has an audio track and the first input has none; join the video only to drop it",
            ),
            Self::AudioTrack { present: false } => {
                f.write_str("it has no audio track and the first input has one")
            }
            Self::Codec { track, first, this } => write!(
                f,
                "its {track} codec is {}, the first input's is {}",
                codec_name(*this),
                codec_name(*first)
            ),
            Self::EntryType { track, first, this } => write!(
                f,
                "its {track} sample entry is {this}, the first input's is {first}"
            ),
            Self::Configuration { track, kind } => write!(
                f,
                "its {track} codec configuration ({kind}) differs from the first input's"
            ),
            Self::CodedSize { first, this } => write!(
                f,
                "its coded video size is {}x{}, the first input's is {}x{}",
                this.0, this.1, first.0, first.1
            ),
            Self::EntryBox { kind } => write!(
                f,
                "its video sample entry's {kind} box differs from the first input's"
            ),
            Self::Channels { first, this } => write!(
                f,
                "its audio has {this} channels, the first input's has {first}"
            ),
            Self::SampleRate { first, this } => write!(
                f,
                "its audio sample rate is {this} Hz, the first input's is {first} Hz"
            ),
            Self::Timescale { track, first, this } => write!(
                f,
                "its {track} timescale is {this}, the first input's is {first}"
            ),
            Self::Matrix => f.write_str(
                "its video's transformation matrix (rotation) differs from the first input's",
            ),
            Self::DisplaySize { first, this } => write!(
                f,
                "its video display size is {}x{}, the first input's is {}x{}",
                fixed(this.0),
                fixed(this.1),
                fixed(first.0),
                fixed(first.1)
            ),
        }
    }
}

/// Why [`join_mp4`] failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinError {
    /// No input was given.
    NoInputs,
    /// An input (0-based) cannot be read, or cannot be joined on its own:
    /// the errors a clip of it would give, and joining's own (a video that
    /// does not start with a sync sample, say).
    Input {
        /// The input.
        input: usize,
        /// Why.
        error: ExtractError,
    },
    /// An input does not match the first input.
    Mismatch {
        /// The input.
        input: usize,
        /// How.
        mismatch: Mismatch,
    },
    /// The output exceeds a limit or a field's range.
    Output(Error),
    /// Writing the output failed; the output is incomplete.
    Write(std::io::ErrorKind),
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoInputs => f.write_str("no input to join"),
            Self::Input { input, error } => write!(f, "input {input}: {error}"),
            Self::Mismatch { input, mismatch } => {
                write!(f, "input {input} cannot be joined to the first: {mismatch}")
            }
            Self::Output(error) => write!(f, "output: {error}"),
            Self::Write(kind) => write!(f, "write error: {kind}"),
        }
    }
}

impl std::error::Error for JoinError {}

impl From<Error> for JoinError {
    fn from(error: Error) -> Self {
        Self::Output(error)
    }
}

/// Why extraction failed. Nothing about the source's bytes is included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtractError {
    /// The source could not be read, is malformed, exceeds a limit, or has
    /// a track that cannot be extracted (`Error::Unsupported`,
    /// `Error::NoSuchTrack`, `Error::CodecNotAllowed`).
    Source(Error),
    /// Writing the output failed; the output is incomplete.
    Write(std::io::ErrorKind),
    /// The source returned different samples while they were copied than
    /// while the tables were built, or does not have the length an HLS
    /// index was built from; the output is incomplete.
    SourceChanged,
    /// An HLS index is malformed (`hls::HlsIndex`).
    InvalidIndex {
        /// What is wrong.
        reason: &'static str,
    },
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => error.fmt(f),
            Self::Write(kind) => write!(f, "write error: {kind}"),
            Self::SourceChanged => f.write_str("the source changed during extraction"),
            Self::InvalidIndex { reason } => write!(f, "invalid HLS index: {reason}"),
        }
    }
}

impl std::error::Error for ExtractError {}

impl From<Error> for ExtractError {
    fn from(error: Error) -> Self {
        Self::Source(error)
    }
}

impl From<std::io::Error> for ExtractError {
    fn from(error: std::io::Error) -> Self {
        Self::Write(error.kind())
    }
}
