//! The shared full-file MP4 writer (`docs/design/remux.md`): any number of
//! tracks whose samples are copied unchanged from a source, written front
//! to back with `moov` before `mdat`, from ISO/IEC 14496-12 (boxes, sample
//! tables, edit lists) and ISO/IEC 14496-14 (MP4).
//!
//! [`Muxer`] does not read anything itself, so any demuxer can drive it in
//! two passes (every setter fails once the head is written):
//!
//! 1. For every track, [`Muxer::add_track`] with its header, then
//!    [`Muxer::push_sample`] with every sample's size, duration, sync flag
//!    and composition offset, in decode order. Only the output sample
//!    tables are kept, in their serialized form.
//! 2. [`Muxer::write_head`] writes `ftyp`, `moov` and the `mdat` header.
//!    [`Muxer::for_each_chunk`] then names, chunk by chunk, which track's
//!    next samples to copy, in the order they are stored in `mdat`; the
//!    caller lists that track's samples again and copies their bytes, for
//!    example through one [`CopyWindow`]. [`Muxer::sample_size`] checks
//!    that the second listing matches the first.
//!
//! Memory is the output sample tables, charged against
//! [`Limits::max_table_bytes`] across all tracks, plus what the caller
//! copies with; never the size of the media.

use crate::boxes::{Fill, Node};
use crate::chapters::{ChapterTrack, replace_nero_list};
use crate::copy::{COPY_BUFFER, Window};
use crate::covers::Covers;
use crate::moov::{
    CopiedBox, Media, MovieBox, Ties, TrackBox, TrackFlags, ftyp_minor, interleave, no_pictures,
    overflow, rescale, write_head, write_readable_head,
};
use crate::tables::Tables;
use crate::{Chapters, CopiedAudioBitRate, ExtractError};
use coreav_isobmff::{Error, FourCc, LimitKind, Limits, Source};
use std::borrow::Cow;
use std::io::Write;

/// Most bytes in one chunk. Chunks hold about one second of their track or
/// this much, whichever is less, so that the streams of a high-bit-rate
/// file alternate within the first megabytes: a reader that probes the
/// start of a file (`ffprobe` reads 5 MB by default) finds every stream.
pub const CHUNK_BYTES: u64 = 1 << 20;

/// One edit list entry (ISO/IEC 14496-12 8.6.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edit {
    /// Duration in movie ticks.
    pub duration: u64,
    /// First media time presented, in media ticks; -1 for an empty edit.
    pub media_time: i64,
    /// Rate in 16.16 fixed point; [`Edit::UNIT_RATE`] for normal speed.
    pub rate: i32,
}

impl Edit {
    /// Rate 1.0.
    pub const UNIT_RATE: i32 = 0x0001_0000;
}

/// What a track carries, with the track header fields that differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackMedia {
    /// A visual track (handler `vide`, `vmhd`).
    Video {
        /// Transformation matrix as stored (ISO/IEC 14496-12 8.3.2).
        matrix: [i32; 9],
        /// Presentation width, 16.16 fixed point.
        width: u32,
        /// Presentation height, 16.16 fixed point.
        height: u32,
    },
    /// An audio track (handler `soun`, `smhd`).
    Audio {
        /// Volume, 8.8 fixed point (`0x0100` is full volume).
        volume: i16,
    },
    /// A QuickTime timecode track (handler `tmcd`, `nmhd`).
    Timecode,
    /// A QuickTime text track with the chapters of the others (handler
    /// `text`, `gmhd`).
    Chapters,
}

/// A box written into the output as given: its type and payload. The
/// payload of a `uuid` box starts with its 16-byte extended type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawBox {
    /// Box type.
    pub kind: FourCc,
    /// Payload, without the size and type fields.
    pub payload: Vec<u8>,
}

/// The header of one output track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackHeader {
    /// Kind and its header fields.
    pub media: TrackMedia,
    /// Media timescale, at least 1.
    pub timescale: u32,
    /// ISO 639-2/T language code (three lowercase letters); `und` is
    /// written for anything else.
    pub language: [u8; 3],
    /// Track header creation time, seconds since 1904-01-01 UTC.
    pub creation_time: u64,
    /// Media header creation time, seconds since 1904-01-01 UTC.
    pub media_creation_time: u64,
    /// Track header flags (1 enabled, 2 in movie, 4 in preview).
    pub flags: u32,
    /// Track header layer.
    pub layer: i16,
    /// Track header alternate group.
    pub alternate_group: i16,
    /// The edit list; empty for none.
    pub edits: Vec<Edit>,
    /// The track header duration in movie ticks; `None` for the sum of the
    /// edits, or the media duration in movie ticks without an edit list
    /// (ISO/IEC 14496-12 8.3.2).
    pub duration: Option<u64>,
    /// The media header duration in media ticks; `None` for the sum of the
    /// pushed sample durations.
    pub media_duration: Option<u64>,
    /// One complete sample entry box, header included, as built by
    /// [`visual_sample_entry`] or [`audio_sample_entry`].
    pub sample_entry: Vec<u8>,
    /// Boxes written at the end of the sample table box, after the tables
    /// the muxer builds: per-sample information that stays valid when the
    /// samples keep their order, such as `sgpd`, `sbgp` and `sdtp`.
    pub sample_table_boxes: Vec<RawBox>,
    /// Boxes written at the end of the track box, such as `udta`.
    pub boxes: Vec<RawBox>,
}

/// The movie header values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovieHeader {
    /// Movie timescale, at least 1: the unit of the edit durations.
    pub timescale: u32,
    /// Creation time, seconds since 1904-01-01 UTC.
    pub creation_time: u64,
    /// Boxes written at the end of the movie box, such as `udta` and `meta`.
    pub boxes: Vec<RawBox>,
}

/// The file type box (ISO/IEC 14496-12 4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileType {
    /// Major brand.
    pub major: FourCc,
    /// Minor version.
    pub minor: u32,
    /// Compatible brands.
    pub compatible: Vec<FourCc>,
}

/// One sample, as the first pass sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Size in bytes.
    pub size: u32,
    /// Decode duration in media ticks.
    pub duration: u32,
    /// Sync sample.
    pub sync: bool,
    /// Composition time minus decode time, in media ticks; copied as
    /// stored (a version 1 `ctts` when one is negative).
    pub composition_offset: i64,
}

/// Where the sample data lies in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// Offset of the first sample byte; also the bytes written so far.
    pub data_start: u64,
    /// Bytes of sample data that follow.
    pub data_bytes: u64,
}

impl Head {
    /// Size of the whole output once every sample is copied.
    pub fn total(&self) -> u64 {
        self.data_start.saturating_add(self.data_bytes)
    }
}

struct MuxTrack {
    handler_name: Option<String>,
    header: TrackHeader,
    tables: Tables,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chunking {
    Interleaved,
    Packets,
    Contiguous,
}

/// Writes an MP4 file whose samples are copied from elsewhere; see the
/// [module documentation](self).
pub struct Muxer {
    chunking: Chunking,
    file_type: FileType,
    movie: MovieHeader,
    tracks: Vec<MuxTrack>,
    max_tracks: usize,
    table_limit: u64,
    table_used: u64,
    round_delays: bool,
    readable_timescale: bool,
    /// Each track added now has all its samples in one chunk.
    one_chunk: bool,
    /// The head is written: tracks, samples and headers are fixed.
    written: bool,
}

impl Muxer {
    /// An empty movie. Fails when the movie timescale is 0.
    pub fn new(file_type: FileType, movie: MovieHeader, limits: &Limits) -> Result<Self, Error> {
        if movie.timescale == 0 {
            return Err(invalid("movie timescale 0"));
        }
        Ok(Self {
            chunking: Chunking::Interleaved,
            file_type,
            movie,
            tracks: Vec::new(),
            max_tracks: usize::try_from(limits.max_tracks).unwrap_or(usize::MAX),
            table_limit: limits.max_table_bytes,
            table_used: 0,
            round_delays: false,
            readable_timescale: false,
            one_chunk: false,
            written: false,
        })
    }

    fn open(&self) -> Result<(), Error> {
        if self.written {
            return Err(invalid("the head is already written"));
        }
        Ok(())
    }

    pub(crate) fn interleave_packets(&mut self) -> Result<(), Error> {
        self.open()?;
        if !self.tracks.is_empty() {
            return Err(invalid("packet ordering must precede tracks"));
        }
        if self.chunking == Chunking::Contiguous {
            return Err(invalid("packet ordering conflicts with contiguous audio"));
        }
        self.chunking = Chunking::Packets;
        Ok(())
    }

    /// Orders packets by the nearest media tick where a delay ends between
    /// two, instead of refusing it.
    pub(crate) fn round_delays(&mut self) {
        self.round_delays = true;
    }

    /// Stores one audio track in one contiguous chunk. Select before adding
    /// tracks; incompatible modes, video and additional tracks are refused.
    /// `write_head` refuses an empty track or tables requiring several chunks.
    pub fn contiguous_audio_chunks(&mut self) -> Result<(), Error> {
        self.open()?;
        if !self.tracks.is_empty() || self.chunking != Chunking::Interleaved {
            return Err(invalid(
                "contiguous audio must precede tracks and other chunk modes",
            ));
        }
        self.chunking = Chunking::Contiguous;
        Ok(())
    }

    /// Adds a track; returns its index, from 0 in the order added. Output
    /// `track_ID`s are the index plus one.
    pub fn add_track(&mut self, header: TrackHeader) -> Result<usize, Error> {
        self.open()?;
        if header.timescale == 0 {
            return Err(invalid("media timescale 0"));
        }
        if !is_one_box(&header.sample_entry) {
            return Err(invalid("the sample entry is not one box"));
        }
        if header.edits.iter().any(|e| e.media_time < -1) {
            return Err(invalid("an edit media time below -1"));
        }
        if self.tracks.len() >= self.max_tracks {
            return Err(Error::LimitExceeded {
                limit: LimitKind::Tracks,
                offset: 0,
            });
        }
        if self.chunking == Chunking::Contiguous
            && (!self.tracks.is_empty() || !matches!(header.media, TrackMedia::Audio { .. }))
        {
            return Err(invalid("contiguous chunks require exactly one audio track"));
        }
        self.tracks.try_reserve(1).map_err(|_| table_limit())?;
        let tables = match self.chunking {
            _ if self.one_chunk => Tables::contiguous(header.timescale, self.table_limit),
            Chunking::Interleaved => {
                Tables::with_chunk_bytes(header.timescale, self.table_limit, CHUNK_BYTES)
            }
            Chunking::Packets => Tables::with_chunk_bytes(header.timescale, self.table_limit, 0),
            Chunking::Contiguous => Tables::contiguous(header.timescale, self.table_limit),
        };
        self.tracks.push(MuxTrack {
            header,
            handler_name: None,
            tables,
        });
        Ok(self.tracks.len().saturating_sub(1))
    }

    /// Removes the last added track, with its samples; for a track the
    /// caller finds it cannot copy after all.
    pub fn pop_track(&mut self) -> Option<TrackHeader> {
        if self.written {
            return None;
        }
        let track = self.tracks.pop()?;
        self.table_used = self.table_used.saturating_sub(track.tables.used());
        Some(track.header)
    }

    /// Sets the file type box, before [`Muxer::write_head`] (its brands
    /// once the tracks are known, for example).
    pub fn set_file_type(&mut self, file_type: FileType) -> Result<(), Error> {
        self.open()?;
        self.file_type = file_type;
        Ok(())
    }

    /// Adds the track of these chapters after all others, for which 1,000
    /// ticks per second is the default, unless it does not fit the limits.
    /// Returns its samples, the first bytes to write after the head, and how
    /// many of its titles have the character U+FFFD.
    pub fn add_chapters(&mut self, chapters: &Chapters) -> Result<(Vec<u8>, usize), Error> {
        let timescale = self.movie.timescale;
        self.one_chunk = true;
        let track = ChapterTrack::add_that_fits(chapters, self, 1_000, timescale);
        self.one_chunk = false;
        let track = track?;
        Ok(track.map_or((Vec::new(), 0), |track| (track.data, track.replaced_titles)))
    }

    /// Sets the file type box of an MP4 with the tracks added so far: major
    /// brand `isom`, and as compatible ones those FFmpeg lists for their
    /// codecs, in its order.
    pub(crate) fn set_ffmpeg_file_type(&mut self) -> Result<(), Error> {
        let has = |kinds: &[&[u8; 4]]| {
            let mut entries = self.tracks.iter().map(|t| t.header.sample_entry.get(4..8));
            entries.any(|entry| kinds.iter().any(|kind| entry == Some(kind.as_slice())))
        };
        let brands = [
            (b"isom", true),
            (b"av01", has(&[b"av01"])),
            (b"dby1", has(&[b"ac-3", b"ec-3"])),
            (b"iso2", true),
            (b"avc1", has(&[b"avc1", b"avc3"])),
            (b"mp41", true),
        ];
        self.set_file_type(FileType {
            major: FourCc(*b"isom"),
            minor: 0x200,
            compatible: brands
                .into_iter()
                .filter_map(|(brand, listed)| listed.then_some(FourCc(*brand)))
                .collect(),
        })
    }

    /// Number of tracks.
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// A track's header.
    pub fn header(&self, track: usize) -> Option<&TrackHeader> {
        self.tracks.get(track).map(|t| &t.header)
    }

    /// Sets a track's edit list, before [`Muxer::write_head`]: once its
    /// samples are known, for example. Fails for a media time below -1.
    pub fn set_edits(&mut self, track: usize, edits: Vec<Edit>) -> Result<(), Error> {
        self.open()?;
        if edits.iter().any(|e| e.media_time < -1) {
            return Err(invalid("an edit media time below -1"));
        }
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.header.edits = edits;
        Ok(())
    }

    /// Sets a track's media header duration in media ticks; `None` for the
    /// sum of its sample durations.
    pub fn set_media_duration(&mut self, track: usize, duration: Option<u64>) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.header.media_duration = duration;
        Ok(())
    }

    /// Sets a track's handler name (ISO/IEC 14496-12 8.4.3), in place of the
    /// generic one.
    pub fn set_handler_name(&mut self, track: usize, name: String) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.handler_name = Some(name);
        Ok(())
    }

    /// Sets the boxes written at the end of a track box, such as `udta`.
    pub fn set_boxes(&mut self, track: usize, boxes: Vec<RawBox>) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.header.boxes = boxes;
        Ok(())
    }

    /// Adds to `track` a reference of this type to the track `to`.
    pub(crate) fn refer(&mut self, track: usize, kind: [u8; 4], to: usize) -> Result<(), Error> {
        self.open()?;
        let id = u32::try_from(to).ok().and_then(|i| i.checked_add(1));
        let id = id.ok_or_else(overflow)?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        refer(&mut t.header.boxes, kind, id);
        Ok(())
    }

    /// Sets the boxes written at the end of a track's sample table box.
    pub fn set_sample_table_boxes(
        &mut self,
        track: usize,
        boxes: Vec<RawBox>,
    ) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.header.sample_table_boxes = boxes;
        Ok(())
    }

    /// Sets the boxes written at the end of the movie box.
    pub fn set_movie_boxes(&mut self, boxes: Vec<RawBox>) -> Result<(), Error> {
        self.open()?;
        self.movie.boxes = boxes;
        Ok(())
    }

    /// Writes the Nero list of this user data box, or none, in place of any
    /// that the movie boxes have.
    pub(crate) fn replace_nero_list(&mut self, list: Option<RawBox>) {
        replace_nero_list(&mut self.movie.boxes, list);
    }

    /// Sets the movie timescale, the unit of the edits and track durations
    /// (which the caller sets in that unit). Fails for 0.
    pub fn set_movie_timescale(&mut self, timescale: u32) -> Result<(), Error> {
        self.open()?;
        if timescale == 0 {
            return Err(invalid("movie timescale 0"));
        }
        self.movie.timescale = timescale;
        Ok(())
    }

    /// Halves the movie timescale in the head if FFmpeg cannot read it.
    pub(crate) fn readable_timescale(&mut self) {
        self.readable_timescale = true;
    }

    pub(crate) fn movie_timescale(&self) -> u32 {
        self.movie.timescale
    }

    /// Sets a track's header duration in movie ticks; `None` for the sum of
    /// its edits, or its media duration without an edit list.
    pub fn set_duration(&mut self, track: usize, duration: Option<u64>) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.header.duration = duration;
        Ok(())
    }

    /// Declares, before any sample is pushed, that every sample of the track
    /// is a PCM frame of `bytes` bytes, whose size then costs no table memory
    /// per frame. Chunks close only after a multiple of `group` frames, so a
    /// reader that takes several frames of a chunk at once takes whole groups.
    pub fn pcm_frames(&mut self, track: usize, bytes: u32, group: u32) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        t.tables.pcm_frames(bytes, group)
    }

    /// Appends one sample to a track, in decode order. Fails when the
    /// output tables of all tracks together exceed
    /// [`Limits::max_table_bytes`], or a value does not fit the tables.
    pub fn push_sample(&mut self, track: usize, sample: Sample) -> Result<(), Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        let before = t.tables.used();
        let pushed = t.tables.push_sample(
            sample.size,
            sample.duration,
            sample.sync,
            sample.composition_offset,
        );
        let grown = t.tables.used().saturating_sub(before);
        self.table_used = self.table_used.saturating_add(grown);
        pushed?;
        if self.table_used > self.table_limit {
            return Err(table_limit());
        }
        Ok(())
    }

    /// With [`Muxer::interleave_packets`], orders the packets of a track
    /// pushed since the last call as if they were decoded `ticks` earlier.
    pub(crate) fn order_earlier(&mut self, track: usize, ticks: u32) {
        if self.chunking == Chunking::Packets
            && let Some(t) = self.tracks.get_mut(track)
        {
            t.tables.order_earlier(ticks);
        }
    }

    /// Releases the unused capacity of a track's tables once its samples
    /// are pushed; [`Muxer::write_head`] does it for every track. Tables
    /// grow in 16 KiB blocks, so a caller that lists one track after the
    /// other keeps at most one track's partly used blocks this way.
    pub fn finish_track(&mut self, track: usize) {
        if let Some(t) = self.tracks.get_mut(track) {
            t.tables.finish();
        }
    }

    pub(crate) fn set_audio_bit_rate(
        &mut self,
        track: usize,
        policy: CopiedAudioBitRate,
        clock: Option<(u64, u32)>,
        room: u64,
        limits: &Limits,
    ) -> Result<u64, Error> {
        self.open()?;
        let t = self.tracks.get_mut(track).ok_or(Error::NoSuchTrack)?;
        let (duration, timescale) = clock.unwrap_or((t.tables.duration, t.header.timescale));
        if duration == 0 {
            return Ok(0);
        }
        let bits = u128::from(t.tables.data_bytes) * 8;
        let stored_average = if t.tables.duration == 0 {
            0
        } else {
            bits * u128::from(t.header.timescale) / u128::from(t.tables.duration)
        };
        let average = bits * u128::from(timescale) / u128::from(duration);
        let hint = match policy {
            CopiedAudioBitRate::FromSource => stored_average,
            CopiedAudioBitRate::Requested(rate) => u128::from(rate),
        };
        let maximum = average.max(hint);
        let (Ok(average), Ok(maximum)) = (u32::try_from(average), u32::try_from(maximum)) else {
            return Ok(0);
        };
        Ok(crate::audio::set_bit_rate(
            &mut t.header.sample_entry,
            average,
            maximum,
            room,
            limits.max_box_bytes,
        )
        .unwrap_or(0))
    }

    /// Samples pushed to a track.
    pub fn samples(&self, track: usize) -> Option<u32> {
        self.tracks.get(track).map(|t| t.tables.samples())
    }

    /// Sum of a track's pushed sample durations, in media ticks.
    pub fn duration(&self, track: usize) -> Option<u64> {
        self.tracks.get(track).map(|t| t.tables.duration)
    }

    /// Size of a track's sample `index` (0-based), to check a second
    /// listing against the first.
    pub fn sample_size(&self, track: usize, index: u32) -> Option<u32> {
        self.tracks.get(track)?.tables.size(index)
    }

    /// Bytes of output sample tables held, across all tracks.
    pub fn table_bytes(&self) -> u64 {
        self.table_used
    }

    /// Writes `ftyp`, `moov` and the `mdat` header to `out`. The sample
    /// data follows in the order of [`Muxer::for_each_chunk`].
    ///
    /// Track header durations are the given ones, or the sums of their
    /// edits, or the media duration in movie ticks without an edit list;
    /// the movie duration is the longest track (ISO/IEC 14496-12 8.2.2,
    /// 8.3.2). Offsets are 32-bit (`stco`) unless the file ends beyond
    /// 4 GiB (`co64`).
    pub fn write_head<W: Write>(&mut self, out: &mut W) -> Result<Head, ExtractError> {
        self.write_head_with(out, &Covers::default(), &mut no_pictures)
    }

    /// [`Muxer::write_head`] with the `covers` taken out of the movie boxes,
    /// which `fill` writes.
    pub(crate) fn write_head_with<W: Write>(
        &mut self,
        out: &mut W,
        covers: &Covers,
        fill: &mut Fill<'_, W, ExtractError>,
    ) -> Result<Head, ExtractError> {
        self.open()?;
        if self.chunking == Chunking::Contiguous
            && !matches!(self.tracks.as_slice(), [track] if track.tables.chunk_count() == 1)
        {
            return Err(invalid("contiguous audio requires one nonempty chunk").into());
        }
        self.written = true;
        for track in &mut self.tracks {
            if matches!(
                track.header.media,
                TrackMedia::Timecode | TrackMedia::Chapters
            ) {
                // Its samples come before any priming.
                track.tables.decode_start = crate::chapters::first(track.header.timescale);
            } else if self.chunking == Chunking::Packets {
                track.tables.decode_start = crate::moov::edited_decode_start(
                    &track.header.edits,
                    track.header.timescale,
                    self.movie.timescale,
                    self.round_delays,
                )?;
            }
            track.tables.finish();
        }
        let movie_timescale = self.movie.timescale;
        let mut boxes = Vec::new();
        boxes
            .try_reserve_exact(self.tracks.len())
            .map_err(|_| table_limit())?;
        let mut movie_duration = 0u64;
        for (index, track) in self.tracks.iter().enumerate() {
            let h = &track.header;
            let media_duration = h.media_duration.unwrap_or(track.tables.duration);
            let duration = if let Some(duration) = h.duration {
                duration
            } else if h.edits.is_empty() {
                rescale(media_duration, h.timescale, movie_timescale)?
            } else {
                h.edits
                    .iter()
                    .try_fold(0u64, |sum, e| sum.checked_add(e.duration))
                    .ok_or_else(overflow)?
            };
            movie_duration = movie_duration.max(duration);
            let mut stsd = 1u32.to_be_bytes().to_vec();
            stsd.extend_from_slice(&h.sample_entry);
            let (media, header) = match h.media {
                TrackMedia::Video {
                    matrix,
                    width,
                    height,
                } => (
                    Media::Video {
                        matrix,
                        size: (width, height),
                    },
                    TrackFlags {
                        flags: h.flags,
                        layer: h.layer,
                        alternate_group: h.alternate_group,
                        volume: 0,
                    },
                ),
                TrackMedia::Audio { volume } => (
                    Media::Audio,
                    TrackFlags {
                        flags: h.flags,
                        layer: h.layer,
                        alternate_group: h.alternate_group,
                        volume,
                    },
                ),
                TrackMedia::Timecode | TrackMedia::Chapters => (
                    if h.media == TrackMedia::Timecode {
                        Media::Timecode
                    } else {
                        Media::Chapters
                    },
                    TrackFlags {
                        flags: h.flags,
                        layer: h.layer,
                        alternate_group: h.alternate_group,
                        volume: 0,
                    },
                ),
            };
            boxes.push(TrackBox {
                handler_name: track.handler_name.as_deref(),
                track_id: u32::try_from(index)
                    .ok()
                    .and_then(|i| i.checked_add(1))
                    .ok_or_else(overflow)?,
                media,
                header,
                created: h.creation_time,
                modified: None,
                media_created: h.media_creation_time,
                media_modified: None,
                language: h.language,
                media_timescale: h.timescale,
                media_duration,
                duration,
                edits: Cow::Borrowed(&h.edits),
                stsd,
                tables: &track.tables,
                extra: copied(&h.boxes),
                stbl_extra: copied(&h.sample_table_boxes),
            });
        }
        let brands: Vec<&[u8; 4]> = self.file_type.compatible.iter().map(|b| &b.0).collect();
        let ftyp = ftyp_minor(&self.file_type.major.0, self.file_type.minor, &brands);
        let movie = MovieBox {
            timescale: movie_timescale,
            created: self.movie.creation_time,
            modified: None,
            duration: movie_duration,
            extra: crate::covers::copied(&self.movie.boxes, covers)?,
        };
        let ties = if self.chunking == Chunking::Packets {
            Ties::TrackOrder
        } else {
            Ties::SmallerFirst
        };
        let head = if self.readable_timescale {
            write_readable_head(out, ftyp, movie, boxes, ties, fill)?
        } else {
            write_head(out, ftyp, &movie, boxes, ties, fill)?
        };
        Ok(Head {
            data_start: head.0,
            data_bytes: head.1,
        })
    }

    /// Calls `f(track, samples)` for every chunk of the output in the order
    /// the chunks are stored in `mdat`: the caller copies the next
    /// `samples` samples of `track`. Chunks hold about one second of their
    /// track or [`CHUNK_BYTES`], and the tracks alternate by decode time;
    /// of chunks that start at the same time the smaller comes first, so
    /// that a stream's small first chunk is not stored after a large one
    /// (one key frame of high-bit-rate video can exceed the 5 MB `ffprobe`
    /// reads to identify streams).
    pub fn for_each_chunk<E: From<Error>>(
        &self,
        mut f: impl FnMut(usize, u32) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut tables = Vec::new();
        tables
            .try_reserve_exact(self.tracks.len())
            .map_err(|_| E::from(table_limit()))?;
        tables.extend(self.tracks.iter().map(|t| &t.tables));
        let ties = if self.chunking == Chunking::Packets {
            Ties::TrackOrder
        } else {
            Ties::SmallerFirst
        };
        interleave(&tables, ties, |track, chunk| f(track, chunk.samples))
    }
}

/// Adds a reference to the track `id` to the one `tref` box of `boxes`.
pub(crate) fn refer(boxes: &mut Vec<RawBox>, kind: [u8; 4], id: u32) {
    let mut reference = [&[0, 0, 0, 12][..], &kind, &id.to_be_bytes()].concat();
    match boxes.iter_mut().find(|b| b.kind.0 == *b"tref") {
        Some(references) => references.payload.append(&mut reference),
        None => boxes.push(RawBox {
            kind: FourCc(*b"tref"),
            payload: reference,
        }),
    }
}

pub(crate) fn copied(boxes: &[RawBox]) -> Vec<CopiedBox<'_>> {
    boxes
        .iter()
        .map(|b| CopiedBox {
            kind: b.kind.0,
            payload: Cow::Borrowed(&b.payload),
            pictures: Vec::new(),
        })
        .collect()
}

/// The one copy buffer of the writers, which also
/// serves as a read window: a sample outside it refills it from the
/// sample's start, so samples stored close together need one read.
pub struct CopyWindow(Window);

impl CopyWindow {
    /// A 64 KiB window.
    pub fn new() -> Self {
        Self(Window::new(COPY_BUFFER))
    }

    /// Writes the `size` bytes at `offset` of `source` to `out`.
    pub fn copy<S: Source, W: Write>(
        &mut self,
        source: &mut S,
        offset: u64,
        size: u32,
        out: &mut W,
    ) -> Result<(), ExtractError> {
        self.0.copy(source, offset, size, out)
    }
}

impl Default for CopyWindow {
    fn default() -> Self {
        Self::new()
    }
}

/// An ISO visual sample entry (ISO/IEC 14496-12 12.1.3): the coded width
/// and height, 72 dpi, one frame per sample, the compressor name (a length
/// byte and up to 31 bytes; all zeros for none) and the depth (`0x0018`
/// for colour without alpha), followed by `children` (the codec
/// configuration box first) in the given order. Returns the whole entry
/// box.
pub fn visual_sample_entry(
    fourcc: FourCc,
    width: u16,
    height: u16,
    compressor_name: &[u8; 32],
    depth: u16,
    children: &[RawBox],
) -> Result<Vec<u8>, Error> {
    let mut entry = Vec::with_capacity(78);
    entry.extend_from_slice(&[0; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0; 16]); // pre_defined, reserved
    entry.extend_from_slice(&width.to_be_bytes());
    entry.extend_from_slice(&height.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&[0; 4]); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    entry.extend_from_slice(compressor_name);
    entry.extend_from_slice(&depth.to_be_bytes());
    entry.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined
    entry_box(fourcc, entry, children)
}

/// A colour description as ITU-T H.273 code points, written as a `colr`
/// box of type `nclx` (ISO/IEC 14496-12 12.1.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nclx {
    /// `colour_primaries`.
    pub primaries: u16,
    /// `transfer_characteristics`.
    pub transfer: u16,
    /// `matrix_coefficients`.
    pub matrix: u16,
    /// `full_range_flag`.
    pub full_range: bool,
}

/// An H.264 `avc1` sample entry (ISO/IEC 14496-15 5.4.2.1) built with
/// [`visual_sample_entry`]: the coded `width` and `height`, no compressor
/// name, depth `0x0018`, and its children in this order: `avcC` with
/// `avcc` (an `AVCDecoderConfigurationRecord`, 5.3.3.1, written as given),
/// then `colr` (`nclx`) when `colour` is given, then `pasp` (ISO/IEC
/// 14496-12 12.1.4, horizontal and vertical spacing) when `pixel_aspect`
/// is given. Returns the whole entry box. Fails when `avcc` is not a
/// configuration record of version 1, or a spacing is 0.
pub fn avc1_sample_entry(
    width: u16,
    height: u16,
    avcc: &[u8],
    pixel_aspect: Option<(u32, u32)>,
    colour: Option<Nclx>,
) -> Result<Vec<u8>, Error> {
    if avcc.len() < 7 || avcc.first() != Some(&1) {
        return Err(invalid(
            "the avcC payload is not an AVCDecoderConfigurationRecord",
        ));
    }
    codec_sample_entry(
        FourCc(*b"avc1"),
        width,
        height,
        RawBox {
            kind: FourCc(*b"avcC"),
            payload: avcc.to_vec(),
        },
        pixel_aspect,
        colour,
    )
}

/// An AV1 `av01` visual sample entry (AV1 ISOBMFF binding 2.2 and 2.3).
/// `width` and `height` are the sequence header's maximum frame dimensions.
/// The supplied `av1c` is copied into its `av1C` child, followed by optional
/// `colr` and `pasp` boxes as for [`avc1_sample_entry`].
///
/// Checks the configuration marker, version and minimum record length.
/// The caller validates its remaining fields, configuration OBUs and geometry.
pub fn av01_sample_entry(
    width: u16,
    height: u16,
    av1c: &[u8],
    pixel_aspect: Option<(u32, u32)>,
    colour: Option<Nclx>,
) -> Result<Vec<u8>, Error> {
    if av1c.len() < 4 || av1c.first() != Some(&0x81) {
        return Err(invalid(
            "the av1C payload is not an AV1CodecConfigurationRecord",
        ));
    }
    codec_sample_entry(
        FourCc(*b"av01"),
        width,
        height,
        RawBox {
            kind: FourCc(*b"av1C"),
            payload: av1c.to_vec(),
        },
        pixel_aspect,
        colour,
    )
}

fn codec_sample_entry(
    kind: FourCc,
    width: u16,
    height: u16,
    configuration: RawBox,
    pixel_aspect: Option<(u32, u32)>,
    colour: Option<Nclx>,
) -> Result<Vec<u8>, Error> {
    let mut children = vec![configuration];
    if let Some(c) = colour {
        let mut nclx = b"nclx".to_vec();
        for code in [c.primaries, c.transfer, c.matrix] {
            nclx.extend_from_slice(&code.to_be_bytes());
        }
        nclx.push(if c.full_range { 0x80 } else { 0 });
        children.push(RawBox {
            kind: FourCc(*b"colr"),
            payload: nclx,
        });
    }
    if let Some((h, v)) = pixel_aspect {
        if h == 0 || v == 0 {
            return Err(invalid("a pixel aspect spacing of 0"));
        }
        let mut pasp = h.to_be_bytes().to_vec();
        pasp.extend_from_slice(&v.to_be_bytes());
        children.push(RawBox {
            kind: FourCc(*b"pasp"),
            payload: pasp,
        });
    }
    visual_sample_entry(kind, width, height, &[0; 32], 0x0018, &children)
}

/// An ISO version 0 audio sample entry (ISO/IEC 14496-12 12.2.3): the
/// channel count, the sample size in bits (16 unless the codec's binding
/// says otherwise) and the sample rate in Hz (at most 65,535), followed by
/// `children` (the codec configuration box first). Returns the whole entry
/// box.
pub fn audio_sample_entry(
    fourcc: FourCc,
    channels: u16,
    sample_size: u16,
    sample_rate: u32,
    children: &[RawBox],
) -> Result<Vec<u8>, Error> {
    let rate = u16::try_from(sample_rate).map_err(|_| Error::Unsupported {
        reason: "sample rate above 65535 Hz",
    })?;
    let mut entry = Vec::with_capacity(28);
    entry.extend_from_slice(&[0; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0; 8]); // version 0, reserved
    entry.extend_from_slice(&channels.to_be_bytes());
    entry.extend_from_slice(&sample_size.to_be_bytes());
    entry.extend_from_slice(&[0; 4]); // pre_defined, reserved
    entry.extend_from_slice(&(u32::from(rate) << 16).to_be_bytes());
    entry_box(fourcc, entry, children)
}

/// The `ipcm` sample entry of signed 16-bit little-endian PCM (ISO/IEC
/// 23003-5 5.1), mono or stereo: for stereo a `chnl` box with the defined
/// layout 2 (ISO/IEC 14496-12 12.2.4, ISO/IEC 23091-3), then `pcmC` and the
/// constant bit rate in `btrt`. One MP4 sample is one frame: a value of
/// every channel.
pub fn pcm_s16_sample_entry(channels: u8, sample_rate: u32) -> Result<Vec<u8>, Error> {
    let mut children = Vec::new();
    match channels {
        1 => {}
        2 => children.push(RawBox {
            kind: FourCc(*b"chnl"),
            payload: vec![0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0],
        }),
        _ => {
            return Err(Error::Unsupported {
                reason: "PCM of other than one or two channels",
            });
        }
    }
    let bit_rate = u32::from(channels)
        .checked_mul(16)
        .and_then(|bits| bits.checked_mul(sample_rate))
        .ok_or(Error::Overflow { offset: 0 })?;
    children.extend([
        RawBox {
            kind: FourCc(*b"pcmC"),
            payload: vec![0, 0, 0, 0, 1, 16],
        },
        RawBox {
            kind: FourCc(*b"btrt"),
            payload: [0, bit_rate, bit_rate].map(u32::to_be_bytes).concat(),
        },
    ]);
    audio_sample_entry(
        FourCc(*b"ipcm"),
        u16::from(channels),
        16,
        sample_rate,
        &children,
    )
}

/// An `esds` payload (ISO/IEC 14496-1 7.2.6.5): an ES descriptor with a
/// decoder configuration for AAC (object type 0x40, audio stream) holding
/// `config`, and the predefined SL configuration 2.
pub fn esds(config: &[u8]) -> Vec<u8> {
    audio_esds(0x40, [0; 3], Some(config))
}

/// An `esds` payload like [`esds`]'s for MPEG audio, whose frames carry
/// their own configuration (ISO/IEC 14496-1 7.2.6.6.2, Table 5): object
/// type 0x6B for ISO/IEC 11172-3 at 32, 44.1 and 48 kHz, 0x69 for ISO/IEC
/// 13818-3 at 16, 22.05 and 24 kHz, and none at another rate. `rates` are
/// `bufferSizeDB` in bytes, at most 24 bits, `maxBitrate` and `avgBitrate`,
/// 0 for a variable bit rate.
pub fn mpeg_audio_esds(sample_rate: u32, rates: [u32; 3]) -> Option<Vec<u8>> {
    let object_type = match sample_rate {
        32_000 | 44_100 | 48_000 => 0x6B,
        16_000 | 22_050 | 24_000 => 0x69,
        _ => return None,
    };
    Some(audio_esds(object_type, rates, None))
}

fn audio_esds(object_type: u8, rates: [u32; 3], config: Option<&[u8]>) -> Vec<u8> {
    fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let mut len = body.len();
        let mut bytes = [0u8; 4];
        for slot in bytes.iter_mut().rev() {
            *slot = u8::try_from(len & 0x7F).unwrap_or(0);
            len >>= 7;
        }
        for (i, b) in bytes.iter().enumerate() {
            out.push(if i < 3 { b | 0x80 } else { *b });
        }
        out.extend_from_slice(body);
        out
    }
    let [buffer, maximum, average] = rates;
    // Audio stream (0x15), then the 24-bit buffer size.
    let buffer = 0x1500_0000 | buffer.min(0x00FF_FFFF);
    let mut decoder = vec![object_type];
    decoder.extend([buffer, maximum, average].map(u32::to_be_bytes).concat());
    if let Some(config) = config {
        decoder.extend(descriptor(0x05, config));
    }
    let mut es = vec![0, 0, 0];
    es.extend(descriptor(0x04, &decoder));
    es.extend(descriptor(0x06, &[0x02]));
    let mut out = vec![0, 0, 0, 0];
    out.extend(descriptor(0x03, &es));
    out
}

fn entry_box(fourcc: FourCc, mut entry: Vec<u8>, children: &[RawBox]) -> Result<Vec<u8>, Error> {
    for child in children {
        Node::leaf(&child.kind.0, child.payload.clone())
            .write(&mut entry)
            .map_err(|_| overflow())?;
    }
    let mut out = Vec::new();
    Node::leaf(&fourcc.0, entry)
        .write(&mut out)
        .map_err(|_| overflow())?;
    Ok(out)
}

/// Whether `bytes` is exactly one box with a 32-bit size.
fn is_one_box(bytes: &[u8]) -> bool {
    bytes
        .get(..4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .is_some_and(|size| {
            let size = u32::from_be_bytes(size);
            size >= 8 && usize::try_from(size).is_ok_and(|s| s == bytes.len())
        })
}

fn invalid(reason: &'static str) -> Error {
    Error::Unsupported { reason }
}

fn table_limit() -> Error {
    Error::LimitExceeded {
        limit: LimitKind::TableBytes,
        offset: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreav_isobmff::{Allowlist, Budget, SliceSource, probe};

    fn header(media: TrackMedia, entry: Vec<u8>) -> TrackHeader {
        TrackHeader {
            media,
            timescale: 1000,
            language: *b"eng",
            creation_time: 0,
            media_creation_time: 0,
            flags: 3,
            layer: 0,
            alternate_group: 0,
            edits: Vec::new(),
            duration: None,
            media_duration: None,
            sample_entry: entry,
            sample_table_boxes: Vec::new(),
            boxes: Vec::new(),
        }
    }

    #[test]
    fn copied_bitrate_uses_complete_tables_and_keeps_unrepresentable_entries() {
        let limits = Limits::default();
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 0,
                compatible: Vec::new(),
            },
            MovieHeader {
                timescale: 1000,
                creation_time: 0,
                boxes: Vec::new(),
            },
            &limits,
        )
        .unwrap();
        let entry = audio_sample_entry(FourCc(*b"Opus"), 2, 16, 48_000, &[]).unwrap();
        let mut h = header(TrackMedia::Audio { volume: 0x100 }, entry.clone());
        h.timescale = 48_000;
        let index = muxer.add_track(h).unwrap();
        assert_eq!(
            muxer
                .set_audio_bit_rate(
                    index,
                    CopiedAudioBitRate::Requested(96_000),
                    None,
                    20,
                    &limits
                )
                .unwrap(),
            0
        );
        assert_eq!(muxer.tracks[index].header.sample_entry, entry);
        muxer
            .push_sample(
                index,
                Sample {
                    size: 100,
                    duration: 480,
                    sync: true,
                    composition_offset: 0,
                },
            )
            .unwrap();
        muxer
            .push_sample(
                index,
                Sample {
                    size: 200,
                    duration: 480,
                    sync: true,
                    composition_offset: 0,
                },
            )
            .unwrap();
        assert_eq!(
            muxer
                .set_audio_bit_rate(
                    index,
                    CopiedAudioBitRate::Requested(96_000),
                    None,
                    20,
                    &limits
                )
                .unwrap(),
            20
        );
        let actual = &muxer.tracks[index].header.sample_entry;
        let expected: Vec<u8> = [0u32, 120_000, 120_000]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        assert_eq!(&actual[actual.len() - 12..], &expected);
        for (policy, samples, maximum, average) in [
            (CopiedAudioBitRate::FromSource, 1200, 120_000, 96_000),
            (CopiedAudioBitRate::Requested(0), 1200, 96_000, 96_000),
            (CopiedAudioBitRate::FromSource, 480, 240_000, 240_000),
        ] {
            assert_eq!(
                muxer
                    .set_audio_bit_rate(index, policy, Some((samples, 48_000)), 0, &limits)
                    .unwrap(),
                0
            );
            let entry = &muxer.tracks[index].header.sample_entry;
            let expected: Vec<u8> = [0u32, maximum, average]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect();
            assert_eq!(&entry[entry.len() - 12..], &expected);
        }
        let before = muxer.tracks[index].header.sample_entry.clone();
        muxer.tracks[index].tables.data_bytes = u64::MAX;
        muxer.tracks[index].tables.duration = 1;
        assert_eq!(
            muxer
                .set_audio_bit_rate(
                    index,
                    CopiedAudioBitRate::Requested(96_000),
                    None,
                    20,
                    &limits
                )
                .unwrap(),
            0
        );
        assert_eq!(muxer.tracks[index].header.sample_entry, before);
    }

    #[test]
    fn only_the_packet_order_moves_a_track_earlier() {
        for (packets, order) in [(false, [0, 1]), (true, [1, 0])] {
            let mut muxer = Muxer::new(
                FileType {
                    major: FourCc(*b"isom"),
                    minor: 0,
                    compatible: Vec::new(),
                },
                MovieHeader {
                    timescale: 1000,
                    creation_time: 0,
                    boxes: Vec::new(),
                },
                &Limits::default(),
            )
            .unwrap();
            if packets {
                muxer.interleave_packets().unwrap();
            }
            for size in [1, 2] {
                let entry = audio_sample_entry(FourCc(*b"Opus"), 2, 16, 48_000, &[]).unwrap();
                let track = muxer
                    .add_track(header(TrackMedia::Audio { volume: 0x100 }, entry))
                    .unwrap();
                let sample = Sample {
                    size,
                    duration: 100,
                    sync: true,
                    composition_offset: 0,
                };
                muxer.push_sample(track, sample).unwrap();
            }
            muxer.order_earlier(1, 40);
            let mut stored = Vec::new();
            muxer
                .for_each_chunk(|track, _| {
                    stored.push(track);
                    Ok::<_, Error>(())
                })
                .unwrap();
            assert_eq!(stored, order);
        }
    }

    #[test]
    fn codec_entries_preserve_configuration_colour_aspect_and_avc_bytes() {
        let avcc = [1, 0x64, 0, 0x1f, 0xff, 0xe0, 0];
        let av1c = [0x81, 0, 0x0c, 0];
        let colour = Nclx {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: true,
        };
        for (kind, config_kind, config, entry) in [
            (
                *b"avc1",
                *b"avcC",
                avcc.as_slice(),
                avc1_sample_entry(64, 80, &avcc, Some((4, 3)), Some(colour)).unwrap(),
            ),
            (
                *b"av01",
                *b"av1C",
                av1c.as_slice(),
                av01_sample_entry(64, 80, &av1c, Some((4, 3)), Some(colour)).unwrap(),
            ),
        ] {
            let expected = visual_sample_entry(
                FourCc(kind),
                64,
                80,
                &[0; 32],
                0x18,
                &[
                    RawBox {
                        kind: FourCc(config_kind),
                        payload: config.to_vec(),
                    },
                    RawBox {
                        kind: FourCc(*b"colr"),
                        payload: b"nclx\0\x01\0\x01\0\x01\x80".to_vec(),
                    },
                    RawBox {
                        kind: FourCc(*b"pasp"),
                        payload: vec![0, 0, 0, 4, 0, 0, 0, 3],
                    },
                ],
            )
            .unwrap();
            assert_eq!(entry, expected);
        }
        for length in 0..4 {
            assert!(av01_sample_entry(64, 80, &av1c[..length], None, None).is_err());
        }
        for first in [0, 1, 0x80, 0x82, 0xff] {
            assert!(av01_sample_entry(64, 80, &[first, 0, 0x0c, 0], None, None).is_err());
        }
        assert!(av01_sample_entry(64, 80, &av1c, Some((0, 1)), None).is_err());
        assert!(av01_sample_entry(64, 80, &av1c, Some((1, 0)), None).is_err());
    }

    #[test]
    fn packet_chunks_use_edited_decode_clocks_in_both_passes() {
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 0,
                compatible: Vec::new(),
            },
            MovieHeader {
                timescale: 1000,
                creation_time: 0,
                boxes: Vec::new(),
            },
            &Limits::default(),
        )
        .unwrap();
        muxer.interleave_packets().unwrap();
        for (timescale, media_time, count, duration) in
            [(1000, 200, 3, 100), (48_000, 1024, 6, 1024)]
        {
            let mut h = header(
                TrackMedia::Audio { volume: 0x0100 },
                audio_sample_entry(
                    FourCc(*b"mp4a"),
                    2,
                    16,
                    48_000,
                    &[RawBox {
                        kind: FourCc(*b"esds"),
                        payload: esds(&[0x12, 0x10]),
                    }],
                )
                .unwrap(),
            );
            h.timescale = timescale;
            h.edits = vec![Edit {
                duration: 100,
                media_time,
                rate: Edit::UNIT_RATE,
            }];
            let track = muxer.add_track(h).unwrap();
            for _ in 0..count {
                muxer
                    .push_sample(
                        track,
                        Sample {
                            size: 1,
                            duration,
                            sync: true,
                            composition_offset: 0,
                        },
                    )
                    .unwrap();
            }
        }
        let mut out = Vec::new();
        muxer.write_head(&mut out).unwrap();
        let mut order = Vec::new();
        muxer
            .for_each_chunk(|track, samples| -> Result<(), Error> {
                assert_eq!(samples, 1);
                order.push(track);
                out.push(track as u8);
                Ok(())
            })
            .unwrap();
        assert_eq!(order, [0, 0, 1, 0, 1, 1, 1, 1, 1]);
        let mut source = SliceSource::new(&out);
        let limits = Limits::default();
        let parsed = probe(&mut source, &limits, &Allowlist::default()).unwrap();
        for track in &parsed.tracks {
            let mut budget = Budget::new(&limits);
            for packet in parsed
                .packets(track.index, SliceSource::new(&out), &limits, &mut budget)
                .unwrap()
            {
                let packet = packet.unwrap();
                assert_eq!(out[packet.offset as usize], track.index as u8);
            }
        }
    }

    #[test]
    fn packet_chunks_refuse_an_inexact_edit_delay_before_output() {
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 0,
                compatible: Vec::new(),
            },
            MovieHeader {
                timescale: 1001,
                creation_time: 0,
                boxes: Vec::new(),
            },
            &Limits::default(),
        )
        .unwrap();
        muxer.interleave_packets().unwrap();
        let mut h = header(
            TrackMedia::Audio { volume: 0x0100 },
            audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 48_000, &[]).unwrap(),
        );
        h.edits = vec![
            Edit {
                duration: 1,
                media_time: -1,
                rate: Edit::UNIT_RATE,
            },
            Edit {
                duration: 1,
                media_time: 0,
                rate: Edit::UNIT_RATE,
            },
        ];
        muxer.add_track(h).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            muxer.write_head(&mut out),
            Err(ExtractError::Source(Error::Unsupported {
                reason: "packet ordering needs an exact edit delay",
            }))
        );
        assert!(out.is_empty());
    }

    #[test]
    fn writes_tracks_that_the_parser_reads_back() {
        let limits = Limits::default();
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 0,
                compatible: vec![FourCc(*b"isom")],
            },
            MovieHeader {
                timescale: 600,
                creation_time: 0,
                boxes: vec![RawBox {
                    kind: FourCc(*b"udta"),
                    payload: b"\0\0\0\x0cname\0\0\0\0".to_vec(),
                }],
            },
            &limits,
        )
        .unwrap();
        let avcc = RawBox {
            kind: FourCc(*b"avcC"),
            payload: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0],
        };
        let video = muxer
            .add_track(header(
                TrackMedia::Video {
                    matrix: crate::moov::UNITY,
                    width: 320 << 16,
                    height: 240 << 16,
                },
                visual_sample_entry(FourCc(*b"avc1"), 320, 240, &[0; 32], 0x18, &[avcc]).unwrap(),
            ))
            .unwrap();
        let mut esds = vec![0u8; 4];
        esds.extend_from_slice(&[3, 25, 0, 1, 0, 4, 17, 0x40, 0x15]);
        esds.extend_from_slice(&[0; 11]);
        esds.extend_from_slice(&[5, 2, 0x12, 0x10, 6, 1, 2]);
        let audio = muxer
            .add_track(header(
                TrackMedia::Audio { volume: 0x0100 },
                audio_sample_entry(
                    FourCc(*b"mp4a"),
                    2,
                    16,
                    48_000,
                    &[RawBox {
                        kind: FourCc(*b"esds"),
                        payload: esds,
                    }],
                )
                .unwrap(),
            ))
            .unwrap();
        // Samples: video byte `i`, audio byte `100 + i`.
        let mut data = Vec::new();
        for i in 0..5u8 {
            muxer
                .push_sample(
                    video,
                    Sample {
                        size: 1,
                        duration: 500,
                        sync: i == 0,
                        composition_offset: if i == 0 { 0 } else { -100 },
                    },
                )
                .unwrap();
            data.push(i);
        }
        for i in 0..3u8 {
            muxer
                .push_sample(
                    audio,
                    Sample {
                        size: 1,
                        duration: 1024,
                        sync: true,
                        composition_offset: 0,
                    },
                )
                .unwrap();
            data.push(100 + i);
        }
        muxer
            .set_edits(
                video,
                vec![Edit {
                    duration: 1200,
                    media_time: 100,
                    rate: Edit::UNIT_RATE,
                }],
            )
            .unwrap();
        assert!(
            muxer
                .set_edits(
                    video,
                    vec![Edit {
                        duration: 1,
                        media_time: -2,
                        rate: Edit::UNIT_RATE,
                    }],
                )
                .is_err()
        );
        let mut out = Vec::new();
        let head = muxer.write_head(&mut out).unwrap();
        assert_eq!(head.data_start, out.len() as u64);
        let (mut next_video, mut next_audio) = (0usize, 5usize);
        muxer
            .for_each_chunk(|track, samples| -> Result<(), Error> {
                for _ in 0..samples {
                    let at = if track == video {
                        next_video += 1;
                        next_video - 1
                    } else {
                        next_audio += 1;
                        next_audio - 1
                    };
                    out.push(data[at]);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(head.total(), out.len() as u64);

        let movie = probe(SliceSource::new(&out), &limits, &Allowlist::default()).unwrap();
        assert_eq!(movie.timescale, 600);
        assert_eq!(movie.tracks.len(), 2);
        let mut budget = Budget::new(&limits);
        for (t, first, durations) in [(0usize, 0u8, 500u32), (1, 100, 1024)] {
            let track = &movie.tracks[t];
            let packets: Vec<_> = movie
                .packets(track.index, SliceSource::new(&out), &limits, &mut budget)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            for (i, p) in packets.iter().enumerate() {
                assert_eq!(out[p.offset as usize], first + i as u8);
                assert_eq!(p.duration, durations);
            }
        }
        assert_eq!(movie.tracks[0].language, Some(*b"eng"));
        assert_eq!(movie.tracks[0].ctts_version(), Some(1));
        assert_eq!(movie.tracks[1].description.sample_rate, Some(48_000));
        // The copied box ends the movie box.
        let udta = out.windows(4).position(|w| w == b"udta").unwrap();
        assert_eq!(&out[udta + 4..udta + 8], b"\0\0\0\x0c");
    }

    /// The lists that FFmpeg writes for these codecs.
    #[test]
    fn an_mp4_lists_the_brands_of_its_codecs_in_the_order_of_ffmpeg() {
        let cases: [(&[&[u8; 4]], &str); 7] = [
            (&[b"mp4a"], "isomiso2mp41"),
            (&[b"avc1", b"mp4a"], "isomiso2avc1mp41"),
            (&[b"mp4a", b"avc3"], "isomiso2avc1mp41"),
            (&[b"avc1", b"ac-3"], "isomdby1iso2avc1mp41"),
            (&[b"av01", b"ec-3"], "isomav01dby1iso2mp41"),
            (&[b"hvc1", b"mp4a"], "isomiso2mp41"),
            (&[b"avc1", b"Opus", b"Opus"], "isomiso2avc1mp41"),
        ];
        for (kinds, expected) in cases {
            let mut muxer = pcm_muxer(false, &Limits::default());
            for kind in kinds {
                let mut header = pcm_header();
                header.sample_entry[4..8].copy_from_slice(*kind);
                muxer.add_track(header).unwrap();
            }
            muxer.set_ffmpeg_file_type().unwrap();
            let listed = muxer.file_type.compatible.iter().map(|brand| brand.0);
            assert_eq!(listed.collect::<Vec<_>>().concat(), expected.as_bytes());
            assert_eq!(muxer.file_type.major, FourCc(*b"isom"));
            assert_eq!(muxer.file_type.minor, 512);
        }
    }

    fn pcm_muxer(contiguous: bool, limits: &Limits) -> Muxer {
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 512,
                compatible: vec![FourCc(*b"isom"), FourCc(*b"iso2"), FourCc(*b"mp41")],
            },
            MovieHeader {
                timescale: 48_000,
                creation_time: 0,
                boxes: Vec::new(),
            },
            limits,
        )
        .unwrap();
        if contiguous {
            muxer.contiguous_audio_chunks().unwrap();
        }
        muxer
    }

    fn pcm_header() -> TrackHeader {
        let mut h = header(
            TrackMedia::Audio { volume: 0x0100 },
            audio_sample_entry(
                FourCc(*b"ipcm"),
                1,
                16,
                48_000,
                &[RawBox {
                    kind: FourCc(*b"pcmC"),
                    payload: vec![0, 0, 0, 0, 1, 16],
                }],
            )
            .unwrap(),
        );
        h.timescale = 48_000;
        h
    }

    #[test]
    fn contiguous_audio_changes_only_chunk_tables_and_keeps_the_complete_extent() {
        fn leaves(mut bytes: &[u8], out: &mut Vec<([u8; 4], Vec<u8>)>) {
            while !bytes.is_empty() {
                let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
                let kind: [u8; 4] = bytes[4..8].try_into().unwrap();
                let end = size.min(bytes.len());
                match &kind {
                    b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" => {
                        leaves(&bytes[8..end], out);
                    }
                    b"stsc" | b"stco" => {}
                    _ => out.push((kind, bytes[..end].to_vec())),
                }
                bytes = &bytes[end..];
            }
        }
        let limits = Limits::default();
        let mut heads = Vec::new();
        for contiguous in [false, true] {
            let mut muxer = pcm_muxer(contiguous, &limits);
            let track = muxer.add_track(pcm_header()).unwrap();
            for _ in 0..52_800 {
                muxer
                    .push_sample(
                        track,
                        Sample {
                            size: 2,
                            duration: 1,
                            sync: true,
                            composition_offset: 0,
                        },
                    )
                    .unwrap();
            }
            let mut bytes = Vec::new();
            let head = muxer.write_head(&mut bytes).unwrap();
            assert_eq!(head.data_bytes, 105_600);
            assert_eq!(head.data_start, bytes.len() as u64);
            assert_eq!(muxer.duration(track), Some(52_800));
            let mut chunks = Vec::new();
            muxer
                .for_each_chunk(|track, count| -> Result<(), Error> {
                    chunks.push((track, count));
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                chunks,
                if contiguous {
                    vec![(0, 52_800)]
                } else {
                    vec![(0, 48_000), (0, 4800)]
                }
            );
            if contiguous {
                let stsc = bytes.windows(4).position(|w| w == b"stsc").unwrap();
                assert_eq!(
                    &bytes[stsc + 4..stsc + 24],
                    &[0u32, 1, 1, 52_800, 1].map(u32::to_be_bytes).concat()
                );
                let stco = bytes.windows(4).position(|w| w == b"stco").unwrap();
                assert_eq!(
                    &bytes[stco + 4..stco + 16],
                    &[0u32, 1, head.data_start as u32]
                        .map(u32::to_be_bytes)
                        .concat()
                );
            }
            let mut unchanged = Vec::new();
            leaves(&bytes, &mut unchanged);
            heads.push(unchanged);
            bytes.resize(head.total() as usize, 0x31);
            let movie = probe(SliceSource::new(&bytes), &limits, &Allowlist::default()).unwrap();
            assert_eq!(movie.timescale, 48_000);
            assert_eq!(movie.tracks[0].timescale, 48_000);
            let mut budget = Budget::new(&limits);
            let mut count = 0;
            let mut end = head.data_start;
            for packet in movie
                .packets(
                    movie.tracks[0].index,
                    SliceSource::new(&bytes),
                    &limits,
                    &mut budget,
                )
                .unwrap()
            {
                let packet = packet.unwrap();
                assert_eq!(packet.offset, end);
                assert_eq!(packet.duration, 1);
                assert_eq!(packet.size, 2);
                end += 2;
                count += 1;
            }
            assert_eq!(count, 52_800);
            assert_eq!(end, head.total());
        }
        assert_eq!(heads[0], heads[1]);
    }

    #[test]
    fn contiguous_audio_refuses_incompatible_state_before_writing() {
        let limits = Limits::default();
        let mut muxer = pcm_muxer(false, &limits);
        muxer.add_track(pcm_header()).unwrap();
        assert!(muxer.contiguous_audio_chunks().is_err());
        let mut muxer = pcm_muxer(false, &limits);
        muxer.interleave_packets().unwrap();
        assert!(muxer.contiguous_audio_chunks().is_err());
        let mut muxer = pcm_muxer(true, &limits);
        assert!(muxer.interleave_packets().is_err());
        assert!(muxer.contiguous_audio_chunks().is_err());
        let mut bytes = Vec::new();
        assert!(muxer.write_head(&mut bytes).is_err());
        assert!(bytes.is_empty());
        let mut video = pcm_header();
        video.media = TrackMedia::Video {
            matrix: crate::moov::UNITY,
            width: 1,
            height: 1,
        };
        assert!(muxer.add_track(video).is_err());
        muxer.add_track(pcm_header()).unwrap();
        assert!(muxer.add_track(pcm_header()).is_err());
        assert!(muxer.write_head(&mut bytes).is_err());
        assert!(bytes.is_empty());
        assert!(muxer.pop_track().is_some());
        let track = muxer.add_track(pcm_header()).unwrap();
        muxer
            .push_sample(
                track,
                Sample {
                    size: 2,
                    duration: 1,
                    sync: true,
                    composition_offset: 0,
                },
            )
            .unwrap();
        muxer.write_head(&mut bytes).unwrap();
        assert!(muxer.contiguous_audio_chunks().is_err());
        assert!(muxer.add_track(pcm_header()).is_err());
    }

    #[test]
    fn contiguous_audio_keeps_table_limits() {
        let limits = Limits {
            max_table_bytes: 27,
            ..Limits::default()
        };
        let mut muxer = pcm_muxer(true, &limits);
        let track = muxer.add_track(pcm_header()).unwrap();
        assert!(matches!(
            muxer.push_sample(
                track,
                Sample {
                    size: 2,
                    duration: 1,
                    sync: true,
                    composition_offset: 0
                }
            ),
            Err(Error::LimitExceeded {
                limit: LimitKind::TableBytes,
                ..
            })
        ));
    }

    fn default_byte_fixture(mode: u8) -> (Vec<u8>, Head, Vec<(usize, u32)>) {
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 512,
                compatible: vec![FourCc(*b"isom"), FourCc(*b"iso2")],
            },
            MovieHeader {
                timescale: 1000,
                creation_time: 0,
                boxes: Vec::new(),
            },
            &Limits::default(),
        )
        .unwrap();
        if mode == 1 {
            muxer.interleave_packets().unwrap();
        }
        if mode != 2 {
            let mut video = header(
                TrackMedia::Video {
                    matrix: crate::moov::UNITY,
                    width: 320 << 16,
                    height: 240 << 16,
                },
                avc1_sample_entry(320, 240, &[1, 0x64, 0, 0x1f, 0xff, 0xe0, 0], None, None)
                    .unwrap(),
            );
            video.edits = vec![Edit {
                duration: 2400,
                media_time: 100,
                rate: Edit::UNIT_RATE,
            }];
            let track = muxer.add_track(video).unwrap();
            for index in 0..5 {
                muxer
                    .push_sample(
                        track,
                        Sample {
                            size: (CHUNK_BYTES / 2) as u32 + index,
                            duration: 500,
                            sync: index == 0,
                            composition_offset: if index == 0 { 0 } else { -100 },
                        },
                    )
                    .unwrap();
            }
        }
        let mut audio = header(
            TrackMedia::Audio { volume: 0x0100 },
            audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 48_000, &[]).unwrap(),
        );
        audio.timescale = 48_000;
        let track = muxer.add_track(audio).unwrap();
        for (size, duration) in [(3, 23_000), (2, 16_000), (4, 23_000), (5, 1024)] {
            muxer
                .push_sample(
                    track,
                    Sample {
                        size,
                        duration,
                        sync: true,
                        composition_offset: 0,
                    },
                )
                .unwrap();
        }
        let mut out = Vec::new();
        let head = muxer.write_head(&mut out).unwrap();
        let mut chunks = Vec::new();
        muxer
            .for_each_chunk(|track, count| -> Result<(), Error> {
                chunks.push((track, count));
                Ok(())
            })
            .unwrap();
        (out, head, chunks)
    }

    #[test]
    fn default_headers_and_chunk_order_are_byte_identical() {
        type ExpectedLayout = (&'static str, Head, &'static [(usize, u32)]);
        let expected: [ExpectedLayout; 3] = [
            (
                concat!(
                    "000000186674797069736f6d0000020069736f6d69736f320000048b6d6f6f760000006c6d7668640000000000000000",
                    "00000000000003e800000960000100000100000000000000000000000001000000000000000000000000000000010000",
                    "000000000000000000000000400000000000000000000000000000000000000000000000000000000000000300000252",
                    "7472616b0000005c746b6864000000030000000000000000000000010000000000000960000000000000000000000000",
                    "000000000001000000000000000000000000000000010000000000000000000000000000400000000140000000f00000",
                    "00000024656474730000001c656c73740000000000000001000009600000006400010000000001ca6d64696100000020",
                    "6d646864000000000000000000000000000003e8000009c415c700000000002d68646c72000000000000000076696465",
                    "000000000000000000000000566964656f48616e646c657200000001756d696e6600000014766d686400000001000000",
                    "00000000000000002464696e660000001c6472656600000000000000010000000c75726c200000000100000135737462",
                    "6c0000007573747364000000000000000100000065617663310000000000000001000000000000000000000000000000",
                    "00014000f000480000004800000000000000010000000000000000000000000000000000000000000000000000000000",
                    "0000000018ffff0000000f617663430164001fffe0000000001873747473000000000000000100000005000001f40000",
                    "0020637474730100000000000002000000010000000000000004ffffff9c000000287374736300000000000000020000",
                    "00010000000200000001000000030000000100000001000000287374737a000000000000000000000005000800000008",
                    "00010008000200080003000800040000001c7374636f0000000000000003000004b4001004b5002004bf000000147374",
                    "7373000000000000000100000001000001c57472616b0000005c746b6864000000030000000000000000000000020000",
                    "000000000521000000000000000000000000010000000001000000000000000000000000000000010000000000000000",
                    "000000000000400000000000000000000000000001616d646961000000206d6468640000000000000000000000000000",
                    "bb800000f63015c700000000002d68646c720000000000000000736f756e000000000000000000000000536f756e6448",
                    "616e646c6572000000010c6d696e6600000010736d686400000000000000000000002464696e660000001c6472656600",
                    "000000000000010000000c75726c2000000001000000d07374626c00000034737473640000000000000001000000246d",
                    "703461000000000000000100000000000000000002001000000000bb8000000000003073747473000000000000000400",
                    "000001000059d80000000100003e8000000001000059d800000001000004000000002873747363000000000000000200",
                    "0000010000000300000001000000020000000100000001000000247374737a0000000000000000000000040000000300",
                    "0000020000000400000005000000187374636f0000000000000002000004ab002004ba002800206d646174",
                ),
                Head {
                    data_start: 1195,
                    data_bytes: 2621464,
                },
                &[(1, 3), (0, 2), (0, 2), (1, 1), (0, 1)],
            ),
            (
                concat!(
                    "000000186674797069736f6d0000020069736f6d69736f32000004836d6f6f760000006c6d7668640000000000000000",
                    "00000000000003e800000960000100000100000000000000000000000001000000000000000000000000000000010000",
                    "00000000000000000000000040000000000000000000000000000000000000000000000000000000000000030000024e",
                    "7472616b0000005c746b6864000000030000000000000000000000010000000000000960000000000000000000000000",
                    "000000000001000000000000000000000000000000010000000000000000000000000000400000000140000000f00000",
                    "00000024656474730000001c656c73740000000000000001000009600000006400010000000001c66d64696100000020",
                    "6d646864000000000000000000000000000003e8000009c415c700000000002d68646c72000000000000000076696465",
                    "000000000000000000000000566964656f48616e646c657200000001716d696e6600000014766d686400000001000000",
                    "00000000000000002464696e660000001c6472656600000000000000010000000c75726c200000000100000131737462",
                    "6c0000007573747364000000000000000100000065617663310000000000000001000000000000000000000000000000",
                    "00014000f000480000004800000000000000010000000000000000000000000000000000000000000000000000000000",
                    "0000000018ffff0000000f617663430164001fffe0000000001873747473000000000000000100000005000001f40000",
                    "0020637474730100000000000002000000010000000000000004ffffff9c0000001c7374736300000000000000010000",
                    "00010000000100000001000000287374737a000000000000000000000005000800000008000100080002000800030008",
                    "0004000000247374636f0000000000000005000004a3000804a6001004ad001804b4002004b700000014737473730000",
                    "00000000000100000001000001c17472616b0000005c746b686400000003000000000000000000000002000000000000",
                    "052100000000000000000000000001000000000100000000000000000000000000000001000000000000000000000000",
                    "00004000000000000000000000000000015d6d646961000000206d6468640000000000000000000000000000bb800000",
                    "f63015c700000000002d68646c720000000000000000736f756e000000000000000000000000536f756e6448616e646c",
                    "657200000001086d696e6600000010736d686400000000000000000000002464696e660000001c647265660000000000",
                    "0000010000000c75726c2000000001000000cc7374626c00000034737473640000000000000001000000246d70346100",
                    "0000000000000100000000000000000002001000000000bb800000000000307374747300000000000000040000000100",
                    "0059d80000000100003e8000000001000059d800000001000004000000001c7374736300000000000000010000000100",
                    "00000100000001000000247374737a000000000000000000000004000000030000000200000004000000050000002073",
                    "74636f0000000000000004000804a3001004a7001004a9001804af002800206d646174",
                ),
                Head {
                    data_start: 1187,
                    data_bytes: 2621464,
                },
                &[
                    (0, 1),
                    (1, 1),
                    (0, 1),
                    (1, 1),
                    (1, 1),
                    (0, 1),
                    (1, 1),
                    (0, 1),
                    (0, 1),
                ],
            ),
            (
                concat!(
                    "000000186674797069736f6d0000020069736f6d69736f32000002396d6f6f760000006c6d7668640000000000000000",
                    "00000000000003e800000521000100000100000000000000000000000001000000000000000000000000000000010000",
                    "0000000000000000000000004000000000000000000000000000000000000000000000000000000000000002000001c5",
                    "7472616b0000005c746b6864000000030000000000000000000000010000000000000521000000000000000000000000",
                    "010000000001000000000000000000000000000000010000000000000000000000000000400000000000000000000000",
                    "000001616d646961000000206d6468640000000000000000000000000000bb800000f63015c700000000002d68646c72",
                    "0000000000000000736f756e000000000000000000000000536f756e6448616e646c6572000000010c6d696e66000000",
                    "10736d686400000000000000000000002464696e660000001c6472656600000000000000010000000c75726c20000000",
                    "01000000d07374626c00000034737473640000000000000001000000246d703461000000000000000100000000000000",
                    "000002001000000000bb8000000000003073747473000000000000000400000001000059d80000000100003e80000000",
                    "01000059d800000001000004000000002873747363000000000000000200000001000000030000000100000002000000",
                    "0100000001000000247374737a0000000000000000000000040000000300000002000000040000000500000018737463",
                    "6f00000000000000020000025900000262000000166d646174",
                ),
                Head {
                    data_start: 601,
                    data_bytes: 14,
                },
                &[(0, 3), (0, 1)],
            ),
        ];
        for (mode, (hex, head, chunks)) in expected.into_iter().enumerate() {
            let expected: Vec<u8> = hex
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let (actual, actual_head, actual_chunks) = default_byte_fixture(mode as u8);
            assert_eq!(actual, expected, "mode {mode}");
            assert_eq!(actual_head, head, "mode {mode}");
            assert_eq!(actual_chunks, chunks, "mode {mode}");
        }
    }

    #[test]
    fn tables_share_one_limit() {
        let limits = Limits {
            max_table_bytes: 100,
            ..Limits::default()
        };
        let mut muxer = Muxer::new(
            FileType {
                major: FourCc(*b"isom"),
                minor: 0,
                compatible: Vec::new(),
            },
            MovieHeader {
                timescale: 1000,
                creation_time: 0,
                boxes: Vec::new(),
            },
            &limits,
        )
        .unwrap();
        let entry = audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 48_000, &[]).unwrap();
        let a = muxer
            .add_track(header(TrackMedia::Audio { volume: 256 }, entry.clone()))
            .unwrap();
        let b = muxer
            .add_track(header(TrackMedia::Audio { volume: 256 }, entry))
            .unwrap();
        let sample = |size| Sample {
            size,
            duration: 1,
            sync: true,
            composition_offset: 0,
        };
        // 32 bytes for the first sample of each track, 4 per size after.
        muxer.push_sample(a, sample(1)).unwrap();
        muxer.push_sample(b, sample(1)).unwrap();
        for size in 2..40 {
            if muxer.push_sample(a, sample(size)).is_err() {
                assert!(muxer.table_bytes() > 100);
                let used = muxer.table_bytes();
                muxer.pop_track();
                assert!(muxer.table_bytes() < used);
                return;
            }
        }
        panic!("the shared limit was never reached");
    }

    #[test]
    fn chapters_that_do_not_fit_leave_the_table_count() {
        let limits = Limits {
            max_table_bytes: 28,
            ..Limits::default()
        };
        let file_type = FileType {
            major: FourCc(*b"isom"),
            minor: 0,
            compatible: Vec::new(),
        };
        let movie = MovieHeader {
            timescale: 1000,
            creation_time: 0,
            boxes: Vec::new(),
        };
        let mut muxer = Muxer::new(file_type, movie, &limits).unwrap();
        let entry = audio_sample_entry(FourCc(*b"sowt"), 2, 16, 48_000, &[]).unwrap();
        let track = muxer
            .add_track(header(TrackMedia::Audio { volume: 256 }, entry))
            .unwrap();
        muxer.pcm_frames(track, 4, 1).unwrap();
        let sample = Sample {
            size: 4,
            duration: 1,
            sync: true,
            composition_offset: 0,
        };
        muxer.push_sample(track, sample).unwrap();
        let used = muxer.table_bytes();
        assert!(used > 0);
        let chapter = crate::Chapter {
            start_ns: 0,
            end_ns: 1_000_000_000,
            title: Some("one".to_owned()),
            replaced: false,
        };
        let (data, _) = muxer
            .add_chapters(&[chapter].into_iter().collect())
            .unwrap();
        assert!(data.is_empty());
        assert_eq!((muxer.track_count(), muxer.table_bytes()), (1, used));
    }

    #[test]
    fn bad_headers_are_refused() {
        let limits = Limits::default();
        let movie = |timescale| MovieHeader {
            timescale,
            creation_time: 0,
            boxes: Vec::new(),
        };
        let file_type = FileType {
            major: FourCc(*b"isom"),
            minor: 0,
            compatible: Vec::new(),
        };
        assert!(Muxer::new(file_type.clone(), movie(0), &limits).is_err());
        let mut muxer = Muxer::new(file_type, movie(1000), &limits).unwrap();
        let mut h = header(
            TrackMedia::Audio { volume: 256 },
            vec![0, 0, 0, 9, 1, 2, 3, 4],
        );
        assert!(muxer.add_track(h.clone()).is_err());
        h.sample_entry = audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 8000, &[]).unwrap();
        h.timescale = 0;
        assert!(muxer.add_track(h.clone()).is_err());
        h.timescale = 8000;
        h.edits = vec![Edit {
            duration: 1,
            media_time: -2,
            rate: Edit::UNIT_RATE,
        }];
        assert!(muxer.add_track(h).is_err());
        assert!(audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 65_535, &[]).is_ok());
        assert!(audio_sample_entry(FourCc(*b"mp4a"), 2, 16, 96_000, &[]).is_err());
    }
}
