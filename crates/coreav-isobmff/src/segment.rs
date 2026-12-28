//! Segment index (`sidx`, ISO/IEC 14496-12 8.16.3), read by probe when it
//! comes before the first movie fragment.

use std::ops::Range;

use crate::bytes::Bytes;
use crate::header::{read_header, read_payload};
use crate::tables::Work;
use crate::{Error, FourCc, LimitKind, Limits, Rational, Source};

/// One reference of a segment index: a subsegment of media, or another
/// segment index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentReference {
    /// Absolute byte offset of the referenced data.
    pub offset: u64,
    /// Size of the referenced data in bytes.
    pub size: u32,
    /// Duration of the subsegment in the index's timescale.
    pub duration: u32,
    /// The reference points to another segment index, not to media.
    pub is_index: bool,
    /// The subsegment starts with a stream access point.
    pub starts_with_sap: bool,
    /// `SAP_type`: 1 and 2 are closed GOPs, which present nothing before
    /// the subsegment's first decoded sample; 3 is an open GOP, whose
    /// leading samples need the subsegment before it; 0 says that the
    /// type is unknown (ISO/IEC 14496-12 8.16.3.3 and Annex I).
    pub sap_type: u8,
    /// `SAP_delta_time`: the access point's decode time less the
    /// subsegment's first decode time, in the index's timescale. 0 means
    /// the subsegment starts at the access point.
    pub sap_delta_time: u32,
}

/// A segment index box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentIndex {
    /// `reference_ID`: the track the index describes.
    pub reference_id: u32,
    /// Ticks per second of the durations.
    pub timescale: u32,
    /// Presentation time of the first referenced sample.
    pub earliest_presentation_time: u64,
    /// References in file order.
    pub references: Vec<SegmentReference>,
}

/// The segment indexes and movie fragments of a whole file
/// ([`Movie::read_segment_indexes`](crate::Movie::read_segment_indexes)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileIndexes {
    /// By track index: the last segment index in the file that describes it,
    /// and its offset, 0 for one before the first fragment.
    pub last: Vec<Option<(u64, SegmentIndex)>>,
    /// The offset of every movie fragment, in file order.
    pub fragments: Vec<u64>,
}

/// Parses a `sidx` payload. `payload_offset` is the absolute offset of the
/// payload and `box_end` the offset just past the box (the anchor of
/// `first_offset`); every referenced range must end within `file_len`.
#[cfg(test)]
pub(crate) fn parse_sidx(
    payload: &[u8],
    payload_offset: u64,
    box_end: u64,
    file_len: u64,
) -> Result<SegmentIndex, Error> {
    parse_sidx_with_planning(payload, payload_offset, box_end, file_len, None)
}

pub(crate) fn parse_sidx_with_planning(
    payload: &[u8],
    payload_offset: u64,
    box_end: u64,
    file_len: u64,
    planning: Option<&crate::PlanningBudget>,
) -> Result<SegmentIndex, Error> {
    let invalid = |reason| Error::InvalidBox {
        offset: payload_offset,
        kind: FourCc(*b"sidx"),
        reason,
    };
    let mut b = Bytes::new(payload, payload_offset);
    let (version, _) = b.version_flags()?;
    let reference_id = b.u32()?;
    let timescale = b.u32()?;
    if timescale == 0 {
        return Err(invalid("zero timescale"));
    }
    let (earliest_presentation_time, first_offset) = if version == 0 {
        (u64::from(b.u32()?), u64::from(b.u32()?))
    } else {
        (b.u64()?, b.u64()?)
    };
    b.skip(2)?;
    let count = b.u16()?;
    if usize::from(count).saturating_mul(12) > b.remaining() {
        return Err(invalid("reference count exceeds the box"));
    }
    let mut offset = box_end.checked_add(first_offset).ok_or(Error::Overflow {
        offset: payload_offset,
    })?;
    let mut references = Vec::new();
    crate::planning::reserve_exact(
        planning,
        &mut references,
        usize::from(count),
        payload_offset,
    )?;
    for _ in 0..count {
        let word = b.u32()?;
        let duration = b.u32()?;
        let sap = b.u32()?;
        let size = word & 0x7fff_ffff;
        let end = offset.checked_add(u64::from(size)).ok_or(Error::Overflow {
            offset: payload_offset,
        })?;
        if end > file_len {
            return Err(Error::Truncated { offset });
        }
        references.push(SegmentReference {
            offset,
            size,
            duration,
            is_index: word >> 31 == 1,
            starts_with_sap: sap >> 31 == 1,
            sap_type: u8::try_from((sap >> 28) & 0x7).unwrap_or(0),
            sap_delta_time: sap & 0x0fff_ffff,
        });
        offset = end;
    }
    Ok(SegmentIndex {
        reference_id,
        timescale,
        earliest_presentation_time,
        references,
    })
}

/// Media that a segment index gives a time for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedRange {
    /// Its bytes in the file.
    pub bytes: Range<u64>,
    /// Its earliest presentation time in seconds, as the index states it.
    pub time: Rational,
}

impl IndexedRange {
    /// The one of `ranges`, in the order of their first byte, that holds the
    /// byte at `offset`.
    pub fn holding(ranges: &[Self], offset: u64) -> Option<&Self> {
        let after = ranges.partition_point(|range| range.bytes.start <= offset);
        let last = ranges.get(..after)?.last()?;
        last.bytes.contains(&offset).then_some(last)
    }
}

/// The fragments of track `track_id` that the pinned `ffmpeg` finds by the
/// times of a segment index, in the order of their first byte
/// (`docs/design/frame-output.md`, "Where an input seek starts"). It trusts an
/// index whose last reference ends where the file does, or where a closing
/// `mfra` box starts, and then reads no fragment to look for its times, except
/// the first of the file.
///
/// `None` where it may go by something else: a reference holds several
/// fragments, or a sample group states which samples are sync samples.
pub fn indexed_ranges<S: Source>(
    source: &mut S,
    track_id: u32,
    limits: &Limits,
) -> Result<Option<Vec<IndexedRange>>, Error> {
    let len = source.len()?;
    let mut work = Work::new(limits);
    let mut indexes: Vec<SegmentIndex> = Vec::new();
    let mut retained = 0u64;
    let (mut found, mut complete, mut media) = (false, false, false);
    let mut at = 0u64;
    while at < len {
        let header = read_header(source, at, len)?;
        work.add(1)?;
        match &header.kind.0 {
            b"moof" if complete => break,
            b"moof" => {
                indexes.clear();
                retained = 0;
            }
            b"mdat" if !found => break,
            b"mdat" => media = true,
            b"sidx" => {
                let payload =
                    read_payload(source, &header, limits.max_box_bytes, LimitKind::BoxBytes)?;
                let start = header.payload_offset();
                let index = parse_sidx_with_planning(&payload, start, header.end(), len, None)?;
                work.add(index.references.len() as u64)?;
                found = true;
                if let Some(last) = index.references.last() {
                    let end = last.offset.saturating_add(last.size.into());
                    complete |= end == len || {
                        let next = read_header(source, end, len)?;
                        next.kind == FourCc(*b"mfra") && next.end() == len
                    };
                }
                if index.reference_id == track_id && !index.references.iter().any(|r| r.is_index) {
                    let each = size_of::<SegmentReference>() + size_of::<IndexedRange>();
                    let bytes = index.references.len().saturating_mul(each);
                    let bytes = bytes.saturating_add(size_of::<SegmentIndex>());
                    retained = retained.saturating_add(bytes as u64);
                    let refused = Error::LimitExceeded {
                        limit: LimitKind::RetainedBytes,
                        offset: at,
                    };
                    if retained > limits.max_retained_bytes || indexes.try_reserve(1).is_err() {
                        return Err(refused);
                    }
                    indexes.push(index);
                }
            }
            _ => {}
        }
        at = header.end();
    }
    let mut ranges = Vec::new();
    let count = indexes.iter().map(|index| index.references.len()).sum();
    crate::planning::reserve_exact(None, &mut ranges, count, at)?;
    for index in &indexes {
        let mut ticks = i128::from(index.earliest_presentation_time);
        for reference in &index.references {
            let end = reference.offset.saturating_add(reference.size.into());
            let bytes = reference.offset..end;
            let time = Rational::new(ticks, index.timescale.into());
            let time = time.ok_or(Error::Overflow { offset: at })?;
            ranges.push(IndexedRange { bytes, time });
            ticks = ticks.saturating_add(reference.duration.into());
        }
    }
    ranges.sort_by_key(|range| range.bytes.start);
    if holds_sync_group(source, 0, len, 0, &mut work)? || shared(source, &ranges, &mut work)? {
        return Ok(None);
    }
    ranges.retain(|range| media || !range.bytes.contains(&at));
    Ok(Some(ranges))
}

/// Whether one of `ranges` holds several fragments.
fn shared<S: Source>(
    source: &mut S,
    ranges: &[IndexedRange],
    work: &mut Work,
) -> Result<bool, Error> {
    let len = source.len()?;
    let mut last = None;
    let mut at = ranges.first().map_or(len, |range| range.bytes.start);
    while at < len {
        let header = read_header(source, at, len)?;
        work.add(1)?;
        if header.kind.0 == *b"moof" {
            let range = IndexedRange::holding(ranges, at).map(|range| range.bytes.start);
            if range.is_some() && range == last {
                return Ok(true);
            }
            last = range;
        }
        at = header.end();
    }
    Ok(false)
}

/// Whether the boxes from `at` to `end` hold a `sync` sample group
/// (ISO/IEC 14496-15), in a track or in a fragment.
fn holds_sync_group<S: Source>(
    source: &mut S,
    mut at: u64,
    end: u64,
    depth: usize,
    work: &mut Work,
) -> Result<bool, Error> {
    // moov, trak, mdia, minf and stbl, or moof and traf.
    const NESTED: [&[&[u8; 4]]; 5] = [
        &[b"moov", b"moof"],
        &[b"trak", b"traf"],
        &[b"mdia"],
        &[b"minf"],
        &[b"stbl"],
    ];
    let nested = NESTED.get(depth).copied().unwrap_or_default();
    while at < end {
        let header = read_header(source, at, end)?;
        work.add(1)?;
        let kind = &header.kind.0;
        let start = header.payload_offset();
        let found = if nested.contains(&kind) {
            holds_sync_group(source, start, header.end(), depth + 1, work)?
        } else if matches!(kind, b"sgpd" | b"sbgp") && header.payload_len() >= 8 {
            let mut fields = [0; 8];
            source.read_exact_at(start, &mut fields)?;
            fields.ends_with(b"sync")
        } else {
            false
        };
        if found {
            return Ok(true);
        }
        at = header.end();
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SliceSource;

    #[test]
    fn index_references_are_charged_before_their_allocation() {
        let payload = sidx(1, &[(10, 20)]);
        let planning = crate::PlanningBudget::new(0);
        let (result, counters) = coreav_counting_alloc::measure(|| {
            parse_sidx_with_planning(&payload, 0, 100, 1000, Some(&planning))
        });
        assert!(matches!(
            result,
            Err(Error::LimitExceeded {
                limit: crate::LimitKind::PlanningBytes,
                ..
            })
        ));
        assert_eq!(counters.allocations, 0);
        assert_eq!(counters.reallocations, 0);
        assert!(planning.failed());
    }

    fn sidx(count: u16, refs: &[(u32, u32)]) -> Vec<u8> {
        let mut p = vec![0, 0, 0, 0];
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&1000u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&8u32.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&count.to_be_bytes());
        for (size, duration) in refs {
            p.extend_from_slice(&size.to_be_bytes());
            p.extend_from_slice(&duration.to_be_bytes());
            p.extend_from_slice(&0x9000_0000u32.to_be_bytes());
        }
        p
    }

    #[test]
    fn references_are_absolute_and_bounded() {
        let payload = sidx(2, &[(100, 40), (50, 40)]);
        let index = parse_sidx(&payload, 100, 200, 1000).unwrap();
        assert_eq!(index.references.len(), 2);
        assert_eq!(index.references[0].offset, 208);
        assert_eq!(index.references[1].offset, 308);
        assert!(index.references[0].starts_with_sap);
        assert!(parse_sidx(&payload, 100, 200, 300).is_err());
        assert!(parse_sidx(&sidx(9, &[(1, 1)]), 0, 0, 1000).is_err());
        for end in 0..payload.len() {
            let _ = parse_sidx(&payload[..end], 0, 0, 1000);
        }
    }

    fn sidx_v1(first_offset: u64, count: u16, refs: &[(u32, u32)]) -> Vec<u8> {
        let mut p = vec![1, 0, 0, 0];
        p.extend_from_slice(&7u32.to_be_bytes());
        p.extend_from_slice(&90_000u32.to_be_bytes());
        p.extend_from_slice(&(u64::from(u32::MAX) + 5).to_be_bytes());
        p.extend_from_slice(&first_offset.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&count.to_be_bytes());
        for (word, duration) in refs {
            p.extend_from_slice(&word.to_be_bytes());
            p.extend_from_slice(&duration.to_be_bytes());
            p.extend_from_slice(&0x1000_0000u32.to_be_bytes());
        }
        p
    }

    #[test]
    fn version_1_has_64_bit_times_and_offsets() {
        let payload = sidx_v1(10, 2, &[(0x8000_0020, 3), (40, 4)]);
        let index = parse_sidx(&payload, 0, 100, 1000).unwrap();
        assert_eq!(index.reference_id, 7);
        assert_eq!(index.timescale, 90_000);
        assert_eq!(index.earliest_presentation_time, u64::from(u32::MAX) + 5);
        let [first, second] = index.references[..] else {
            panic!("{index:?}");
        };
        // The top bit of the first word is the reference type, not the size.
        assert!(first.is_index && !second.is_index);
        assert_eq!((first.offset, first.size), (110, 0x20));
        assert_eq!((second.offset, second.size), (142, 40));
        assert!(!first.starts_with_sap);
        for end in 0..payload.len() {
            assert!(parse_sidx(&payload[..end], 0, 100, 1000).is_err());
        }
    }

    #[test]
    fn hostile_offsets_and_counts_are_errors() {
        // first_offset past u64: overflow, not wrap.
        let payload = sidx_v1(u64::MAX, 1, &[(1, 1)]);
        assert!(matches!(
            parse_sidx(&payload, 0, 100, u64::MAX),
            Err(Error::Overflow { .. })
        ));
        // A reference ending past the object.
        let payload = sidx_v1(0, 1, &[(0x7fff_ffff, 1)]);
        assert!(matches!(
            parse_sidx(&payload, 0, 100, 1 << 30),
            Err(Error::Truncated { .. })
        ));
        // The largest count with no reference bytes: rejected before the
        // reference vector is allocated.
        let payload = sidx_v1(0, u16::MAX, &[]);
        assert!(matches!(
            parse_sidx(&payload, 0, 100, 1000),
            Err(Error::InvalidBox { .. })
        ));
        // Zero timescale.
        let mut payload = sidx_v1(0, 0, &[]);
        payload[8..12].copy_from_slice(&[0; 4]);
        assert!(parse_sidx(&payload, 0, 100, 1000).is_err());
    }

    /// A box around `payload`.
    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap();
        [&size.to_be_bytes(), &kind[..], payload].concat()
    }

    /// An index of track 7 with a tick of 1/90000 second, right before the
    /// media it refers to.
    fn indexed(time: u64, words: &[u32]) -> Vec<u8> {
        let refs: Vec<_> = words.iter().map(|word| (*word, 90_000)).collect();
        let mut payload = sidx_v1(0, u16::try_from(refs.len()).unwrap(), &refs);
        payload[12..20].copy_from_slice(&time.to_be_bytes());
        boxed(b"sidx", &payload)
    }

    #[test]
    fn an_index_up_to_the_end_of_the_file_gives_times() {
        let fragment = [boxed(b"moof", &[]), boxed(b"mdat", &[0; 16])].concat();
        let start = [boxed(b"ftyp", &[0; 8]), boxed(b"moov", &[0; 8])].concat();
        let read = |parts: &[&[u8]], track| {
            let file = [&[&start[..]], parts].concat().concat();
            indexed_ranges(&mut SliceSource::new(&file), track, &Limits::default()).unwrap()
        };
        let ranges = |parts: &[&[u8]], track| {
            let found = read(parts, track).unwrap().into_iter();
            found
                .map(|r| {
                    (
                        r.bytes.start,
                        r.bytes.end,
                        r.time.num / i128::from(r.time.den),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mfra = boxed(b"mfra", &[0; 4]);
        let free = boxed(b"free", &[0; 4]);
        // One index: FFmpeg has read the first fragment itself.
        let three = [&fragment[..]; 3].concat();
        let whole = indexed(180_000, &[32; 3]);
        let at = (start.len() + whole.len()) as u64;
        let late = vec![(at + 32, at + 64, 3), (at + 64, at + 96, 4)];
        assert_eq!(ranges(&[&whole, &three], 7), late);
        assert_eq!(ranges(&[&whole, &three, &mfra], 7), late);
        assert_eq!(ranges(&[&whole, &three], 1), []);
        assert_eq!(ranges(&[&whole, &three, &free], 7), []);
        assert_eq!(ranges(&[&whole, &three, &mfra, &free], 7), []);
        assert_eq!(ranges(&[&indexed(0, &[32, 32]), &three], 7), []);
        let nested = indexed(0, &[32, 0x8000_0020, 32]);
        assert_eq!(ranges(&[&nested, &three], 7), []);
        // A reference to two fragments, the first one too.
        assert_eq!(read(&[&indexed(0, &[32, 64]), &three], 7), None);
        assert_eq!(read(&[&indexed(0, &[64, 32]), &three], 7), None);
        // One for each fragment: only the last ends where the file does.
        let (one, two) = (indexed(0, &[32]), indexed(90_000, &[32]));
        let at = (start.len() + one.len() + 32 + two.len()) as u64;
        let each = [&one[..], &fragment, &two, &fragment];
        assert_eq!(ranges(&each, 7), [(at, at + 32, 1)]);
        assert_eq!(ranges(&each[1..], 7), []);
        // Two indexes, the first one for the last fragment.
        let mut later = sidx_v1(64 + 64, 1, &[(32, 90_000)]);
        later[12..20].copy_from_slice(&180_000_u64.to_be_bytes());
        let (later, first) = (boxed(b"sidx", &later), indexed(0, &[32; 2]));
        assert_eq!(first.len(), 64);
        let at = (start.len() + later.len() + first.len()) as u64;
        let file = [&start[..], &later, &first, &three].concat();
        let limits = Limits::default();
        let found = indexed_ranges(&mut SliceSource::new(&file), 7, &limits).unwrap();
        let found = found.unwrap();
        let time = |offset| {
            let range = IndexedRange::holding(&found, offset)?;
            Some(range.time.num / i128::from(range.time.den))
        };
        let times = [at + 31, at + 32, at + 63, at + 64, at + 95, at + 96].map(time);
        assert_eq!(times, [None, Some(1), Some(1), Some(2), Some(2), None]);
        let few = Limits {
            max_retained_bytes: 100,
            ..Limits::default()
        };
        let file = [&start[..], &whole, &three].concat();
        assert!(matches!(
            indexed_ranges(&mut SliceSource::new(&file), 7, &few),
            Err(Error::LimitExceeded {
                limit: crate::LimitKind::RetainedBytes,
                ..
            })
        ));
        // A sample group for sync samples, in the track or in a fragment.
        let group = |kind: &[u8; 4]| {
            let payload = [&[0; 4], &kind[..], &[0; 4]].concat();
            [boxed(b"sgpd", &payload), boxed(b"sbgp", &payload)]
        };
        for (kind, stated) in [(b"sync", true), (b"roll", false)] {
            for of in group(kind) {
                let table = ["stbl", "minf", "mdia", "trak", "moov"];
                let track = table.iter().fold(of.clone(), |inner: Vec<u8>, kind| {
                    boxed(kind.as_bytes().try_into().unwrap(), &inner)
                });
                let part = boxed(b"moof", &boxed(b"traf", &of));
                let media = boxed(b"mdat", &[0; 12]);
                assert_eq!(read(&[&track, &media], 7).is_none(), stated);
                assert_eq!(read(&[&media, &track], 7).is_none(), stated);
                assert_eq!(read(&[&fragment, &part, &media], 7).is_none(), stated);
            }
        }
        for end in 0..three.len() {
            let file = [&start[..], &whole, &three[..end]].concat();
            let cut = indexed_ranges(&mut SliceSource::new(&file), 7, &Limits::default());
            assert!(cut.is_err(), "{end}");
        }
    }
}
