//! The chapter track of a copy (`docs/design/remux.md`, "Chapter tracks"): one
//! text sample per chapter, written from the text media of the QuickTime File
//! Format, which the other tracks name with a `chap` reference.

use crate::m4a::remove_chapters;
use crate::moov::{Media, TrackBox, TrackFlags, overflow};
use crate::mux::{Edit, Muxer, RawBox, Sample, TrackHeader, TrackMedia};
use crate::rational::{round, scale, to_u64};
use crate::remux::lcm;
use crate::tables::Tables;
use crate::{Chapter, Chapters};
use coreav_isobmff::{Error, FourCc, Limits, Rational};

/// The clock of the chapter track that `ffmpeg` writes beside streams with these
/// clocks: their least common multiple, and 1,000 where that is less or does not
/// fit 31 bits. A clock that does not divide the multiple raises the one of a
/// further copy by `ffmpeg`, where long chapters then overflow.
pub(crate) fn clock(streams: impl IntoIterator<Item = u32>) -> u32 {
    let common = streams.into_iter().try_fold(1, lcm);
    let fits = common.filter(|clock| *clock < i32::MAX.unsigned_abs());
    fits.unwrap_or(0).max(1_000)
}

/// Those of `chapters` that lie at least partly in the range from `origin` to
/// `end`, in seconds, or touch it, with their times in it.
pub fn chapters_within(
    chapters: &[Chapter],
    origin: Rational,
    end: Option<Rational>,
) -> Vec<Chapter> {
    let ns = |time: Rational| to_u64(round(scale(time, 1_000_000_000, 1).ok()?)).ok();
    let (from, to) = (ns(origin), end.map_or(Some(u64::MAX), ns));
    let Some((from, to)) = from.zip(to) else {
        return Vec::new();
    };
    let within = chapters
        .iter()
        .filter(|c| c.end_ns >= from && c.start_ns <= to);
    let moved = within.map(|c| Chapter {
        start_ns: c.start_ns.saturating_sub(from),
        end_ns: c.end_ns.min(to).saturating_sub(from),
        title: c.title.clone(),
        replaced: c.replaced,
    });
    moved.collect()
}

/// The bytes that the tables of a chapter track can take beside `tracks` others,
/// which take `used`: none where the limits allow no further track.
pub(crate) fn table_room(limits: &Limits, tracks: usize, used: u64) -> u64 {
    if u64::try_from(tracks).is_ok_and(|n| n < u64::from(limits.max_tracks)) {
        limits.max_table_bytes.saturating_sub(used)
    } else {
        0
    }
}

/// The start of `title` that fits `limit` bytes.
pub(crate) fn cut_title(title: &str, limit: usize) -> &str {
    let mut length = title.len().min(limit);
    while !title.is_char_boundary(length) {
        length = length.saturating_sub(1);
    }
    title.get(..length).unwrap_or_default()
}

/// The user data box with a Nero list (`chpl`) of these chapters: their starts
/// in units of 100 ns, and their titles. `None` without chapters, or where
/// those with a title have no `track`.
pub(crate) fn nero_list(chapters: &[Chapter], track: bool) -> Option<RawBox> {
    if chapters.is_empty() || !track && chapters.iter().any(|c| c.title.is_some()) {
        return None;
    }
    let listed = chapters.get(..chapters.len().min(255)).unwrap_or_default();
    let mut list = b"chpl\x01\0\0\0\0\0\0\0".to_vec();
    list.push(u8::try_from(listed.len()).unwrap_or(u8::MAX));
    for chapter in listed {
        let title = cut_title(chapter.title.as_deref().unwrap_or_default(), 255);
        list.extend((chapter.start_ns / 100).to_be_bytes());
        list.push(u8::try_from(title.len()).unwrap_or(u8::MAX));
        list.extend(title.as_bytes());
    }
    let size = u32::try_from(list.len().saturating_add(4)).unwrap_or(u32::MAX);
    Some(RawBox {
        kind: FourCc(*b"udta"),
        payload: [&size.to_be_bytes()[..], &list].concat(),
    })
}

/// Writes the Nero list of the user data box `list`, or none, in place of any
/// that the movie boxes `boxes` have.
pub(crate) fn replace_nero_list(boxes: &mut Vec<RawBox>, list: Option<RawBox>) {
    for user_data in boxes.iter_mut().filter(|b| b.kind.0 == *b"udta") {
        remove_chapters(&mut user_data.payload);
    }
    let Some(list) = list else { return };
    match boxes.iter_mut().find(|b| b.kind == list.kind) {
        // In front, as a terminator can follow the boxes.
        Some(user_data) => drop(user_data.payload.splice(..0, list.payload)),
        None => boxes.push(list),
    }
}

/// Follows the text of a sample: it is UTF-8.
const ENCODING: [u8; 12] = [0, 0, 0, 12, b'e', b'n', b'c', b'd', 0, 0, 1, 0];

/// A `text` sample entry with a table of one unnamed font.
#[rustfmt::skip]
const SAMPLE_ENTRY: [u8; 59] = [
    0, 0, 0, 59, b't', b'e', b'x', b't', 0, 0, 0, 0, 0, 0, 0, 1,
    // Display flags, justification, colours, box, font and name.
    0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 13, b'f', b't', b'a', b'b', 0, 1, 0, 1, 0,
];

/// The decode time that puts a track's samples before all others: as many
/// seconds ahead in every clock, so that several keep the order of their tracks.
pub(crate) fn first(timescale: u32) -> i64 {
    -(i64::from(timescale) << 31)
}

/// The samples of a chapter track, which starts at 0.
pub(crate) struct ChapterTrack {
    pub(crate) timescale: u32,
    pub(crate) samples: Vec<Sample>,
    /// The bytes of all samples, one after the other.
    pub(crate) data: Vec<u8>,
    /// In ticks of the movie.
    pub(crate) duration: u64,
    /// How many titles replace bytes of the source that are not UTF-8.
    pub(crate) replaced_titles: usize,
}

/// What is left to write of a chapter track.
pub(crate) struct ChapterCursor<'a> {
    samples: &'a [Sample],
    data: &'a [u8],
}

impl<'a> ChapterCursor<'a> {
    /// The bytes of the next `count` samples.
    pub(crate) fn next(&mut self, count: u32) -> Option<&'a [u8]> {
        let (now, later) = self
            .samples
            .split_at_checked(usize::try_from(count).ok()?)?;
        let bytes: u64 = now.iter().map(|sample| u64::from(sample.size)).sum();
        let (now, data) = self.data.split_at_checked(usize::try_from(bytes).ok()?)?;
        (self.samples, self.data) = (later, data);
        Some(now)
    }
}

impl ChapterTrack {
    /// The track of these chapters. A sample lasts until the next one starts,
    /// so the first starts at 0, and a gap belongs to the chapter before it.
    /// `None` for chapters that all end at 0 or have no title.
    fn new(chapters: &[Chapter], clock: u32, movie_timescale: u32) -> Result<Option<Self>, Error> {
        let titled: Vec<_> = chapters
            .iter()
            .filter_map(|c| Some((c, c.title.as_deref()?)))
            .collect();
        let mut ends: Vec<u64> = titled.iter().skip(1).map(|(c, _)| c.start_ns).collect();
        ends.extend(titled.last().map(|(c, _)| c.end_ns));
        let mut last = 0;
        for end in &mut ends {
            last = last.max(*end);
            *end = last;
        }
        if last == 0 {
            return Ok(None);
        }
        let ticks = |ns: u64, timescale: u32| {
            let ticks = u128::from(ns) * u128::from(timescale);
            u64::try_from(ticks.saturating_add(500_000_000) / 1_000_000_000).map_err(|_| overflow())
        };
        let mut timescale = clock;
        // `ffmpeg` copies no sample of 2^31 ticks, and ends are rounded by one.
        let longest = ends
            .iter()
            .scan(0, |at, end| Some(end - std::mem::replace(at, *end)));
        let longest = longest.max().unwrap_or(0);
        while timescale > 1 && ticks(longest, timescale)? >= u64::from(i32::MAX.unsigned_abs()) {
            timescale /= 2;
        }
        let (mut samples, mut data, mut at) = (Vec::new(), Vec::new(), 0);
        let mut replaced_titles = 0;
        for ((chapter, title), end) in titled.iter().zip(&ends) {
            let end = ticks(*end, timescale)?;
            let title = cut_title(title, usize::from(u16::MAX));
            replaced_titles +=
                usize::from(chapter.replaced && title.contains(char::REPLACEMENT_CHARACTER));
            let length = u16::try_from(title.len()).map_err(|_| overflow())?;
            data.extend(length.to_be_bytes());
            data.extend(title.as_bytes());
            data.extend(ENCODING);
            samples.push(Sample {
                size: u32::from(length).saturating_add(14),
                duration: u32::try_from(end.saturating_sub(at)).map_err(|_| overflow())?,
                sync: true,
                composition_offset: 0,
            });
            at = end;
        }
        let duration = u128::from(at) * u128::from(movie_timescale);
        let duration = duration.div_ceil(u128::from(timescale));
        Ok(Some(Self {
            timescale,
            samples,
            data,
            duration: u64::try_from(duration).map_err(|_| overflow())?,
            replaced_titles,
        }))
    }

    /// [`ChapterTrack::new`] with its tables, of at most `limit` bytes, for a
    /// writer without a [`Muxer`].
    fn with_tables(
        chapters: &[Chapter],
        clock: u32,
        movie_timescale: u32,
        limit: u64,
    ) -> Result<Option<(Self, Tables)>, Error> {
        let Some(track) = Self::new(chapters, clock, movie_timescale)? else {
            return Ok(None);
        };
        let mut tables = Tables::contiguous(track.timescale, limit);
        for sample in &track.samples {
            tables.push(sample.size, sample.duration, sample.sync)?;
        }
        tables.decode_start = first(track.timescale);
        tables.finish();
        Ok(Some((track, tables)))
    }

    /// [`Self::with_tables`], or `None` for chapters that do not fit.
    pub(crate) fn with_tables_that_fit(
        chapters: &[Chapter],
        clock: u32,
        movie_timescale: u32,
        limit: u64,
    ) -> Result<Option<(Self, Tables)>, Error> {
        match Self::with_tables(chapters, clock, movie_timescale, limit) {
            Err(Error::LimitExceeded { .. } | Error::Overflow { .. }) => Ok(None),
            chapters => chapters,
        }
    }

    /// The track as `track_id`, with the tables of [`Self::with_tables`].
    pub(crate) fn track_box<'a>(&self, track_id: u32, tables: &'a Tables) -> TrackBox<'a> {
        TrackBox {
            track_id,
            media: Media::Chapters,
            handler_name: None,
            header: TrackFlags {
                flags: 2,
                layer: 0,
                alternate_group: 0,
                volume: 0,
            },
            created: 0,
            modified: None,
            media_created: 0,
            media_modified: None,
            language: *b"und",
            media_timescale: self.timescale,
            media_duration: tables.duration,
            duration: self.duration,
            edits: vec![self.edit()].into(),
            stsd: [&[0, 0, 0, 1][..], &SAMPLE_ENTRY].concat(),
            tables,
            extra: Vec::new(),
            stbl_extra: Vec::new(),
        }
    }

    /// The sample bytes from the first one on.
    pub(crate) fn cursor(&self) -> ChapterCursor<'_> {
        ChapterCursor {
            samples: &self.samples,
            data: &self.data,
        }
    }

    /// Presents the whole track.
    pub(crate) fn edit(&self) -> Edit {
        Edit {
            duration: self.duration,
            media_time: 0,
            rate: Edit::UNIT_RATE,
        }
    }

    /// Adds the track of these chapters after all others, which then refer to
    /// it. `None` for chapters that do not fit.
    pub(crate) fn add_that_fits(
        chapters: &Chapters,
        muxer: &mut Muxer,
        clock: u32,
        movie_timescale: u32,
    ) -> Result<Option<Self>, Error> {
        let others = muxer.track_count();
        let clock = chapters.clock.filter(|own| *own > 0).unwrap_or(clock);
        let added = Self::new(&chapters.list, clock, movie_timescale).and_then(|track| {
            if let Some(track) = &track {
                track.add(muxer, others)?;
            }
            Ok(track)
        });
        let added = match added {
            Err(Error::LimitExceeded { .. } | Error::Overflow { .. }) => {
                while muxer.track_count() > others {
                    muxer.pop_track();
                }
                None
            }
            added => added?,
        };
        if chapters.nero_list {
            muxer.replace_nero_list(nero_list(&chapters.list, added.is_some()));
        }
        Ok(added)
    }

    /// Adds the track, which the first `others` tracks then refer to.
    fn add(&self, muxer: &mut Muxer, others: usize) -> Result<(), Error> {
        let track = muxer.add_track(TrackHeader {
            media: TrackMedia::Chapters,
            timescale: self.timescale,
            language: *b"und",
            creation_time: 0,
            media_creation_time: 0,
            flags: 2,
            layer: 0,
            alternate_group: 0,
            edits: vec![self.edit()],
            duration: None,
            media_duration: None,
            sample_entry: SAMPLE_ENTRY.to_vec(),
            sample_table_boxes: Vec::new(),
            boxes: Vec::new(),
        })?;
        for sample in &self.samples {
            muxer.push_sample(track, *sample)?;
        }
        for other in 0..others {
            muxer.refer(other, *b"chap", track)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::clock;

    /// Measured on copies by the pinned `ffmpeg` of streams with these clocks.
    #[test]
    fn the_clock_is_the_one_ffmpeg_gives_its_movie() {
        let cases: [(&[u32], u32); 12] = [
            (&[25], 1_000),
            (&[1_001], 1_001),
            (&[12_800], 12_800),
            (&[600, 44_100], 88_200),
            (&[24, 48_000], 48_000),
            (&[12_800, 44_100], 5_644_800),
            (&[12_800, 44_100, 48_000], 28_224_000),
            (&[48_611, 44_100], 2_143_745_100),
            (&[2_147_483_646], 2_147_483_646),
            (&[2_147_483_647], 1_000),
            (&[48_731, 44_100], 1_000),
            (&[12_800, 44_100, 1_000_000], 1_000),
        ];
        for (streams, expected) in cases {
            assert_eq!(clock(streams.iter().copied()), expected, "{streams:?}");
        }
    }
}
