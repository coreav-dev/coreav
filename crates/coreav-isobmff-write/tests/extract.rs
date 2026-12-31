//! Extraction round trips: every output is probed by
//! `coreav-isobmff`, and its stream and packets must equal the source
//! track's.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;
#[path = "../../coreav-isobmff/tests/common/text_movie.rs"]
mod text_movie;

use coreav_isobmff::{
    Allowlist, Budget, Codec, EditList, Error, Limits, Movie, Packet, Rational, SliceSource,
    Source, Track, probe,
};
use coreav_isobmff_write::{
    AudioClipOptions, Chapter, ExtractError, HeaderMetadata, KeptCovers, Summary, TrackChoice,
    clip_audio_mp4, extract_audio, extract_audio_from,
};
use std::io::{self, Write};
use std::path::Path;

use common::{bx, cat, full, u32s};

/// An AAC LC, 48 kHz stereo `esds` (ISO/IEC 14496-1 7.2.6.5, 14496-3 1.6.2.1).
fn esds() -> Vec<u8> {
    esds_with(&[0x11, 0x90])
}

/// An `esds` holding the `AudioSpecificConfig` `config`.
fn esds_with(config: &[u8]) -> Vec<u8> {
    let len = config.len() as u8;
    full(
        b"esds",
        0,
        0,
        &cat(&[
            vec![3, 23 + len, 0, 1, 0], // ES_Descriptor
            vec![
                4,
                15 + len,
                0x40,
                0x15,
                0,
                0,
                0,
                0,
                0,
                0xfa,
                0,
                0,
                0,
                0xfa,
                0,
            ], // DecoderConfigDescriptor
            vec![5, len],               // DecoderSpecificInfo
            config.to_vec(),
            vec![6, 1, 2], // SLConfigDescriptor
        ]),
    )
}

/// A one-track AAC movie: `n` samples of `size` bytes and 1024 ticks at
/// 48 kHz, movie timescale 1000, an optional simple edit (empty, media time,
/// segment) and `first` samples per chunk after the first chunk.
fn aac_movie(n: u32, size: u32, edit: Option<(u32, i32, u32)>, version_1_entry: bool) -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
    let data: Vec<u8> = (0..n * size).map(|i| (i % 251) as u8).collect();
    let mdat = bx(b"mdat", &data);
    let moov = aac_moov(n, size, edit, version_1_entry, (ftyp.len() + 8) as u32);
    cat(&[ftyp, mdat, moov])
}

/// The movie box of [`aac_movie`], with its one chunk at `chunk_offset`.
fn aac_moov(
    n: u32,
    size: u32,
    edit: Option<(u32, i32, u32)>,
    version_1_entry: bool,
    chunk_offset: u32,
) -> Vec<u8> {
    aac_moov_chunks(n, size, edit, version_1_entry, n, &[chunk_offset])
}

/// The movie box of [`aac_movie`] with `per_chunk` samples in each chunk,
/// the chunks at `chunk_offsets`.
fn aac_moov_chunks(
    n: u32,
    size: u32,
    edit: Option<(u32, i32, u32)>,
    version_1_entry: bool,
    per_chunk: u32,
    chunk_offsets: &[u32],
) -> Vec<u8> {
    audio_moov(
        (&[0x11, 0x90], 48_000),
        n,
        size,
        edit,
        version_1_entry,
        per_chunk,
        chunk_offsets,
    )
}

/// [`aac_moov_chunks`] for the `AudioSpecificConfig` and the rate of
/// `audio`, which is the media timescale and the sample entry's rate.
fn audio_moov(
    (config, rate): (&[u8], u32),
    n: u32,
    size: u32,
    edit: Option<(u32, i32, u32)>,
    version_1_entry: bool,
    per_chunk: u32,
    chunk_offsets: &[u32],
) -> Vec<u8> {
    let media = n * 1024;
    let ms = (u64::from(media) * 1000 / u64::from(rate)) as u32;
    let mut mvhd = u32s(&[0x7c25_b080, 0x7c25_b080, 1000, ms]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let mut tkhd = u32s(&[0, 0, 7, 0, ms]);
    tkhd.extend_from_slice(&[0u8; 16]);
    tkhd.extend_from_slice(&u32s(&[
        0x10000,
        0,
        0,
        0,
        0x10000,
        0,
        0,
        0,
        0x4000_0000,
        0,
        0,
    ]));
    let mut mdhd = u32s(&[0x7c25_b081, 0x7c25_b081, rate, media]);
    // "fra"
    mdhd.extend_from_slice(&[0x1a, 0x41, 0, 0]);
    let mut hdlr = u32s(&[0]);
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut entry = vec![0u8; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&if version_1_entry { 1u16 } else { 0 }.to_be_bytes());
    entry.extend_from_slice(&[0u8; 6]);
    entry.extend_from_slice(&2u16.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 4]);
    entry.extend_from_slice(&(rate << 16).to_be_bytes());
    if version_1_entry {
        // QuickTime version 1: four more 32-bit fields.
        entry.extend_from_slice(&u32s(&[1024, 0, 0, 2]));
    }
    entry.extend_from_slice(&esds_with(config));
    let mut stsd = u32s(&[1]);
    stsd.extend_from_slice(&bx(b"mp4a", &entry));
    let stbl = bx(
        b"stbl",
        &cat(&[
            full(b"stsd", 0, 0, &stsd),
            full(b"stts", 0, 0, &u32s(&[1, n, 1024])),
            full(b"stsc", 0, 0, &u32s(&[1, 1, per_chunk, 1])),
            full(b"stsz", 0, 0, &u32s(&[size, n])),
            full(
                b"stco",
                0,
                0,
                &[u32s(&[chunk_offsets.len() as u32]), u32s(chunk_offsets)].concat(),
            ),
        ]),
    );
    let dref = full(
        b"dref",
        0,
        0,
        &[u32s(&[1]), full(b"url ", 0, 1, &[])].concat(),
    );
    let minf = bx(b"minf", &cat(&[bx(b"dinf", &dref), stbl]));
    let mdia = bx(
        b"mdia",
        &cat(&[full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf]),
    );
    let mut trak = vec![full(b"tkhd", 0, 3, &tkhd)];
    if let Some((empty, media_time, segment)) = edit {
        let mut entries = Vec::new();
        if empty > 0 {
            entries.push((empty, -1));
        }
        entries.push((segment, media_time));
        let mut elst = u32s(&[entries.len() as u32]);
        for (duration, time) in entries {
            elst.extend_from_slice(&u32s(&[duration, time as u32, 0x10000]));
        }
        trak.push(bx(b"edts", &full(b"elst", 0, 0, &elst)));
    }
    trak.push(mdia);
    bx(
        b"moov",
        &cat(&[full(b"mvhd", 0, 0, &mvhd), bx(b"trak", &cat(&trak))]),
    )
}

/// A fragmented one-track AAC movie (48 kHz, empty movie box tables): one
/// fragment per entry of `base_times`, each with two 10-byte samples of
/// 1024 ticks (from `trex`) starting at that base media decode time.
fn fragmented_aac(base_times: &[u32]) -> Vec<u8> {
    fragmented_aac_with_edit(base_times, None)
}

/// [`fragmented_aac`] with an optional single media edit (segment duration
/// in movie ticks, media time).
fn fragmented_aac_with_edit(base_times: &[u32], edit: Option<(u32, i32)>) -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"iso6\0\0\x02\0");
    let mut mvhd = u32s(&[0, 0, 1000, 0]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let mut tkhd = u32s(&[0, 0, 1, 0, 0]);
    tkhd.extend_from_slice(&[0u8; 16]);
    tkhd.extend_from_slice(&u32s(&[
        0x10000,
        0,
        0,
        0,
        0x10000,
        0,
        0,
        0,
        0x4000_0000,
        0,
        0,
    ]));
    let mut mdhd = u32s(&[0, 0, 48_000, 0]);
    mdhd.extend_from_slice(&[0x55, 0xc4, 0, 0]);
    let mut hdlr = u32s(&[0]);
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut entry = vec![0u8; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 8]);
    entry.extend_from_slice(&2u16.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 4]);
    entry.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
    entry.extend_from_slice(&esds());
    let mut stsd = u32s(&[1]);
    stsd.extend_from_slice(&bx(b"mp4a", &entry));
    let stbl = bx(
        b"stbl",
        &cat(&[
            full(b"stsd", 0, 0, &stsd),
            full(b"stts", 0, 0, &u32s(&[0])),
            full(b"stsc", 0, 0, &u32s(&[0])),
            full(b"stsz", 0, 0, &u32s(&[0, 0])),
            full(b"stco", 0, 0, &u32s(&[0])),
        ]),
    );
    let dref = full(
        b"dref",
        0,
        0,
        &[u32s(&[1]), full(b"url ", 0, 1, &[])].concat(),
    );
    let minf = bx(b"minf", &cat(&[bx(b"dinf", &dref), stbl]));
    let mdia = bx(
        b"mdia",
        &cat(&[full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf]),
    );
    let edts = edit.map_or_else(Vec::new, |(segment, media_time)| {
        bx(
            b"edts",
            &full(
                b"elst",
                0,
                0,
                &u32s(&[1, segment, media_time as u32, 0x10000]),
            ),
        )
    });
    let moov = bx(
        b"moov",
        &cat(&[
            full(b"mvhd", 0, 0, &mvhd),
            bx(b"trak", &cat(&[full(b"tkhd", 0, 3, &tkhd), edts, mdia])),
            bx(b"mvex", &full(b"trex", 0, 0, &u32s(&[1, 1, 1024, 10, 0]))),
        ]),
    );
    let mut parts = vec![ftyp, moov];
    for (i, base) in base_times.iter().enumerate() {
        let tfhd = full(b"tfhd", 0, 0x02_0000, &u32s(&[1]));
        let tfdt = full(b"tfdt", 0, 0, &u32s(&[*base]));
        let traf_len = 8 + tfhd.len() + tfdt.len() + 20;
        let moof_len = 8 + 16 + traf_len;
        let trun = full(b"trun", 0, 0x1, &u32s(&[2, (moof_len + 8) as u32]));
        let moof = bx(
            b"moof",
            &cat(&[
                full(b"mfhd", 0, 0, &u32s(&[i as u32 + 1])),
                bx(b"traf", &cat(&[tfhd, tfdt, trun])),
            ]),
        );
        assert_eq!(moof.len(), moof_len);
        parts.push(moof);
        parts.push(bx(b"mdat", &[i as u8 + 1; 20]));
    }
    cat(&parts)
}

#[test]
fn an_edit_that_lasts_to_the_end_of_the_media_is_refused() {
    let source = fragmented_aac_with_edit(&[0, 2048], Some((0, 1024)));
    let mut out = Vec::new();
    let result = extract_audio(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    );
    assert_eq!(
        result,
        Err(ExtractError::Source(Error::Unsupported {
            reason: "an edit that lasts to the end of the media"
        }))
    );
    assert!(out.is_empty());
}

#[test]
fn fragmented_sources_need_contiguous_decode_times() {
    for bases in [&[0, 2048][..], &[0, 2048, 4096]] {
        let source = fragmented_aac(bases);
        let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        assert_eq!(summary.samples as usize, bases.len() * 2);
        assert_round_trip(&source, 0, &output, &summary);
    }
    // A gap or an overlap would move later audio, and a late start without
    // an edit list would move all of it; each fails instead.
    for (bases, reason) in [
        ([0, 4096], "a gap or an overlap between decode times"),
        ([0, 1024], "a gap or an overlap between decode times"),
        (
            [2048, 4096],
            "first decode time is not 0 and there is no edit list",
        ),
    ] {
        let source = fragmented_aac(&bases);
        let mut out = Vec::new();
        let result = extract_audio(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        );
        assert_eq!(
            result,
            Err(ExtractError::Source(Error::Unsupported { reason })),
            "{bases:?}"
        );
        assert!(out.is_empty());
    }
}

/// A source of `len` bytes: `head`, then a repeating pattern.
struct Virtual {
    head: Vec<u8>,
    len: u64,
}

impl Source for Virtual {
    fn len(&mut self) -> Result<u64, Error> {
        Ok(self.len)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Error::Truncated { offset })?;
        if end > self.len {
            return Err(Error::Truncated { offset });
        }
        for (i, byte) in buf.iter_mut().enumerate() {
            let at = offset + i as u64;
            *byte = match self.head.get(at as usize) {
                Some(b) if at < self.head.len() as u64 => *b,
                _ => (at % 251) as u8,
            };
        }
        Ok(())
    }
}

/// Keeps the first `keep` bytes written and counts the rest.
struct Head {
    keep: usize,
    bytes: Vec<u8>,
    total: u64,
}

impl Write for Head {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let room = self.keep.saturating_sub(self.bytes.len()).min(buf.len());
        self.bytes.extend_from_slice(&buf[..room]);
        self.total += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Outputs above 4 GiB use `co64` chunk offsets and a 64-bit `mdat` size,
/// from a virtual 4.4 GB source.
#[test]
#[ignore = "copies 4.4 GB from a virtual file; run with --ignored --release"]
fn outputs_above_4_gib_use_64_bit_offsets() {
    let (n, size) = (1100u32, 4u32 << 20);
    let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
    let draft = aac_moov(n, size, None, false, 0);
    let data_at = (ftyp.len() + draft.len() + 16) as u32;
    let mut head = cat(&[ftyp, aac_moov(n, size, None, false, data_at)]);
    let data = u64::from(n) * u64::from(size);
    head.extend_from_slice(&1u32.to_be_bytes());
    head.extend_from_slice(b"mdat");
    head.extend_from_slice(&(data + 16).to_be_bytes());
    let len = head.len() as u64 + data;
    let mut out = Head {
        keep: 1 << 20,
        bytes: Vec::new(),
        total: 0,
    };
    let summary = extract_audio(
        Virtual { head, len },
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    )
    .unwrap();
    assert_eq!(summary.bytes_written, out.total);
    assert!(out.total > u64::from(u32::MAX));
    let moov_len = u32::from_be_bytes(out.bytes[28..32].try_into().unwrap()) as usize;
    let mdat = &out.bytes[28 + moov_len..28 + moov_len + 16];
    assert_eq!(&mdat[..8], b"\0\0\0\x01mdat");
    assert_eq!(u64::from_be_bytes(mdat[8..].try_into().unwrap()), data + 16);
    assert!(out.bytes.windows(4).any(|w| w == b"co64"));
    // The output's header boxes, re-read over a virtual file of the output's
    // length: every chunk offset must land on its sample in the 64-bit range.
    let mut copy = Virtual {
        head: out.bytes[..28 + moov_len + 16].to_vec(),
        len: out.total,
    };
    let movie = probe(&mut copy, &Limits::default(), &Allowlist::default()).unwrap();
    let limits = Limits::default();
    let mut budget = Budget::new(&limits);
    let packets: Vec<Packet> = movie
        .packets(0, &mut copy, &limits, &mut budget)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(packets.len(), n as usize);
    let first = packets[0].offset;
    assert_eq!(first, (28 + moov_len + 16) as u64);
    for (i, p) in packets.iter().enumerate() {
        assert_eq!(p.offset, first + i as u64 * u64::from(size));
        assert_eq!(p.size, size);
    }
}

fn extract(data: &[u8], choice: TrackChoice) -> Result<(Summary, Vec<u8>), ExtractError> {
    let mut out = Vec::new();
    let summary = extract_audio(
        SliceSource::new(data),
        &Limits::default(),
        &Allowlist::default(),
        choice,
        HeaderMetadata::Copy,
        &mut out,
    )?;
    Ok((summary, out))
}

/// The edit list of the extraction with this source time at 0.
fn edits_from(source: &[u8], origin: Rational) -> Result<Vec<(u64, i64)>, ExtractError> {
    let mut out = Vec::new();
    extract_audio_from(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        origin,
        &[],
        KeptCovers::default(),
        &mut out,
    )?;
    let movie = probe(
        SliceSource::new(&out),
        &Limits::default(),
        &Allowlist::default(),
    );
    let movie = movie.unwrap();
    let edits = movie.tracks[0].edits.iter();
    let lasts: u64 = edits.clone().map(|e| e.segment_duration).sum();
    assert_eq!(movie.mvhd_duration, lasts);
    Ok(edits.map(|e| (e.segment_duration, e.media_time)).collect())
}

#[test]
fn an_origin_shortens_the_leading_empty_edits() {
    let seconds = |num, den| Rational::new(num, den).unwrap();
    let one = aac_movie(4, 20, Some((1_500, 1_024, 60)), false);
    let several = [
        (1_500, -1, 0),
        (20, 1_024, 1 << 16),
        (30, -1, 0),
        (40, 2_048, 1 << 16),
    ];
    let two = aac_movie_with_edits(4, 20, &several);
    for (origin, start) in [
        (seconds(0, 1), 1_500),
        (seconds(1_479_000, 1_000_000), 21),
        (seconds(3, 2), 0),
        (seconds(9, 1), 0),
        (seconds(1_499_600, 1_000_000), 0),
        (seconds(1_499_400, 1_000_000), 1),
    ] {
        let first = (start > 0).then_some((start, -1));
        let after = |rest: &[(u64, i64)]| first.into_iter().chain(rest.to_vec()).collect();
        let wanted: Vec<_> = after(&[(60, 1_024)]);
        assert_eq!(edits_from(&one, origin).unwrap(), wanted, "{origin:?}");
        let wanted: Vec<_> = after(&[(20, 1_024), (30, -1), (40, 2_048)]);
        assert_eq!(edits_from(&two, origin).unwrap(), wanted, "{origin:?}");
    }
    let three = [(1_000, -1, 0), (500, -1, 0), (60, 1_024, 1 << 16)];
    let three = aac_movie_with_edits(4, 20, &three);
    for (origin, starts) in [
        (seconds(2, 5), &[(600, -1), (500, -1)][..]),
        (seconds(6, 5), &[(300, -1)]),
        (seconds(3, 2), &[]),
    ] {
        let wanted = [starts, &[(60, 1_024)]].concat();
        assert_eq!(edits_from(&three, origin).unwrap(), wanted, "{origin:?}");
    }
    for origin in [seconds(-1, 1), seconds(-1, 1_000_000)] {
        assert!(edits_from(&one, origin).is_err());
    }
}

#[test]
fn an_origin_moves_the_nero_chapters() {
    let list = |version: u8, chapters: &[(u64, &str)]| {
        let mut payload = vec![version, 0, 0, 0];
        payload.extend(vec![0; if version == 1 { 4 } else { 0 }]);
        payload.push(chapters.len() as u8);
        for (start, title) in chapters {
            payload.extend((start * 10_000).to_be_bytes());
            payload.push(title.len() as u8);
            payload.extend(title.as_bytes());
        }
        bx(b"chpl", &payload)
    };
    let source = aac_movie(4, 20, Some((1_500, 1_024, 60)), false);
    let chapters = [(0, "gone"), (700, "ends"), (1_500, "at"), (2_000, "in")];
    let late = [(0, "ends"), (0, "at"), (500, "in")];
    let extracted = |chapters: Vec<u8>, origin: Rational| {
        let other = bx(b"abcd", b"kept");
        let udta = bx(b"udta", &cat(&[other.clone(), chapters, other]));
        let mut out = Vec::new();
        extract_audio_from(
            SliceSource::new(&with_moov_children(&source, &udta)),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            origin,
            &[],
            KeptCovers::default(),
            &mut out,
        )
        .unwrap();
        out
    };
    let holds = |out: &[u8], chapters: &[u8]| {
        let other = bx(b"abcd", b"kept");
        let udta = bx(b"udta", &cat(&[other.clone(), chapters.to_vec(), other]));
        out.windows(udta.len()).any(|bytes| bytes == udta)
    };
    let (zero, start) = (Rational::from_int(0), Rational::new(3, 2).unwrap());
    for version in [0, 1] {
        let stored = list(version, &chapters);
        assert!(holds(&extracted(stored.clone(), zero), &stored));
        let moved = extracted(stored.clone(), start);
        assert!(holds(&moved, &list(version, &late)), "{version}");
        // Of two that start together, the first ends with the file.
        let tied = list(version, &[(0, "file"), (0, "gone"), (1_000, "in")]);
        let moved = extracted(tied, start);
        assert!(holds(&moved, &list(version, &[(0, "file"), (0, "in")])));
        // A size of 64 bits, here and in the box before.
        let wide = |kind: &[u8], payload: &[u8]| {
            let size = (payload.len() as u64 + 16).to_be_bytes();
            cat(&[
                1u32.to_be_bytes().to_vec(),
                kind.to_vec(),
                size.to_vec(),
                payload.to_vec(),
            ])
        };
        let before = wide(b"abcd", b"wide");
        let boxes = cat(&[before.clone(), wide(b"chpl", &stored[8..])]);
        let moved = extracted(boxes, start);
        assert!(holds(&moved, &cat(&[before, list(version, &late)])));
        // Bytes after the last chapter stay.
        let longer = |list: Vec<u8>| bx(b"chpl", &cat(&[list[8..].to_vec(), b"tail".to_vec()]));
        let moved = extracted(longer(stored.clone()), start);
        assert!(holds(&moved, &longer(list(version, &late))));
        // A list cut short stays as it is.
        let cut = bx(b"chpl", &stored[8..stored.len() - 3]);
        assert!(holds(&extracted(cut.clone(), start), &cut));
    }
}

#[test]
fn chapters_become_a_text_track_beside_the_audio() {
    let source = aac_movie(50, 20, Some((200, 1_024, 900)), false);
    let copy = |chapters: &[(u64, u64, &str)], limits: &Limits| {
        let chapter = |(start, end, title): &(u64, u64, &str)| Chapter {
            start_ns: start * 1_000_000,
            end_ns: end.saturating_mul(1_000_000),
            title: Some((*title).to_owned()),
            replaced: false,
        };
        let chapters: Vec<_> = chapters.iter().map(chapter).collect();
        let mut out = Vec::new();
        let summary = extract_audio_from(
            SliceSource::new(&source),
            limits,
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            Rational::from_int(0),
            &chapters,
            KeptCovers::default(),
            &mut out,
        )
        .unwrap();
        assert_eq!(summary.bytes_written, out.len() as u64);
        out
    };
    let limits = Limits::default();
    let listed = Allowlist::new(&[Codec::Aac, Codec::QuickTimeText]);
    let parsed = |out: &[u8]| probe(SliceSource::new(out), &limits, &listed).unwrap();
    let plain = copy(&[], &limits);
    assert!(plain == extract(&source, TrackChoice::FirstAudio).unwrap().1);

    let chapters = [(100, 300, "one"), (400, 5_000, "")];
    let out = copy(&chapters, &limits);
    let movie = parsed(&out);
    assert_eq!(movie.tracks.len(), 2);
    assert_eq!(movie.mvhd_duration, 5 * u64::from(movie.timescale));
    let samples = packets(&movie, &movie.tracks[1], &out);
    let times: Vec<_> = samples.iter().map(|p| (p.dts, p.duration)).collect();
    assert_eq!(times, [(0, 19_200), (19_200, 220_800)]);
    let titles: Vec<_> = samples.iter().map(|p| bytes_of(&out, p)).collect();
    assert_eq!(titles[0], b"\0\x03one\0\0\0\x0cencd\0\0\x01\0");
    assert_eq!(titles[1], b"\0\0\0\0\0\x0cencd\0\0\x01\0");
    let reference = bx(b"tref", &bx(b"chap", &u32s(&[2])));
    let references = out.windows(reference.len()).filter(|w| *w == reference);
    assert_eq!(references.count(), 1);
    let before = parsed(&plain);
    let (kept, same) = (
        packets(&movie, &movie.tracks[0], &out),
        packets(&before, &before.tracks[0], &plain),
    );
    assert_eq!(kept.len(), same.len());
    for (a, b) in kept.iter().zip(&same) {
        assert!(a.offset > samples[1].offset);
        assert_eq!((a.dts, a.duration), (b.dts, b.duration));
        assert_eq!(bytes_of(&out, a), bytes_of(&plain, b));
    }

    // What does not fit is left out.
    assert!(copy(&[(0, u64::MAX, "ever")], &limits) == plain);
    let fits = |limits: &Limits| {
        let mut out = Vec::new();
        let source = SliceSource::new(&source);
        extract_audio(
            source,
            limits,
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        )
        .is_ok()
    };
    let within = |max_table_bytes: u64| Limits {
        max_table_bytes,
        ..Limits::default()
    };
    let least = (0..10_000).find(|bytes| fits(&within(*bytes))).unwrap();
    assert!(copy(&chapters, &within(least)) == plain);
    let one_track = Limits {
        max_tracks: 1,
        ..Limits::default()
    };
    assert!(copy(&chapters, &one_track) == plain);
}

fn packets(movie: &Movie, track: &Track, data: &[u8]) -> Vec<Packet> {
    let limits = Limits::default();
    let mut budget = Budget::new(&limits);
    movie
        .packets(track.index, SliceSource::new(data), &limits, &mut budget)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn bytes_of(data: &[u8], packet: &Packet) -> Vec<u8> {
    let mut buf = vec![0; packet.size as usize];
    SliceSource::new(data)
        .read_exact_at(packet.offset, &mut buf)
        .unwrap();
    buf
}

/// Checks that `output` holds exactly the track `stream_index` of `source`.
fn assert_round_trip(source: &[u8], stream_index: usize, output: &[u8], summary: &Summary) {
    let limits = Limits::default();
    let src_movie = probe(SliceSource::new(source), &limits, &Allowlist::default()).unwrap();
    let src = src_movie
        .tracks
        .iter()
        .find(|t| t.stream_index == stream_index)
        .unwrap();
    let movie = probe(SliceSource::new(output), &limits, &Allowlist::default()).unwrap();
    assert_eq!(movie.major_brand.map(|b| b.0), Some(*b"M4A "));
    assert!(!movie.fragmented);
    assert!(movie.dropped.is_empty());
    assert_eq!(movie.tracks.len(), 1);
    assert_eq!(movie.creation_time, src_movie.creation_time);
    let out = &movie.tracks[0];
    assert_eq!(out.warnings, src.warnings);
    assert_eq!(out.description.codec, Codec::Aac);
    assert_eq!(out.description.fourcc.0, *b"mp4a");
    assert_eq!(out.description.channels, src.description.channels);
    assert_eq!(out.description.sample_rate, src.description.sample_rate);
    assert_eq!(out.description.profile, src.description.profile);
    assert_eq!(out.description.codec_config, src.description.codec_config);
    assert_eq!(out.descriptions, 1);
    assert_eq!(out.timescale, src.timescale);
    assert_eq!(out.media_creation_time, src.media_creation_time);
    let language = src
        .language
        .filter(|l| l.iter().all(u8::is_ascii_lowercase))
        .unwrap_or_else(|| macintosh_language(src.language_code));
    assert_eq!(out.language, Some(language));
    let handler_name = src
        .handler_name
        .as_deref()
        .and_then(|n| n.split('\0').next())
        .filter(|n| !n.is_empty())
        .unwrap_or("SoundHandler");
    assert_eq!(out.handler_name.as_deref(), Some(handler_name));

    // The declared media duration is copied.
    if !src_movie.has_fragments() && src.mdhd_duration != 0 {
        assert_eq!(out.mdhd_duration, src.mdhd_duration);
    }
    // Amendment point 2: an edit list that the output has and the source
    // has not comes from the source's `iTunSMPB` item.
    let gapless = match (src.edit_list, out.edit_list) {
        (EditList::None, EditList::Simple { .. }) => {
            src_movie.itunes_gapless(SliceSource::new(source)).unwrap()
        }
        _ => None,
    };

    let src_packets = packets(&src_movie, src, source);
    let out_packets = packets(&movie, out, output);
    assert_eq!(out_packets.len(), src_packets.len());
    assert_eq!(summary.samples as usize, src_packets.len());
    assert_eq!(summary.bytes_written, output.len() as u64);
    assert_eq!(summary.stream_index, stream_index);
    let first = src_packets.first().map_or(0, |p| p.dts);
    for (a, b) in src_packets.iter().zip(&out_packets) {
        assert_eq!(b.size, a.size, "sample {}", a.sample);
        assert_eq!(b.duration, a.duration, "sample {}", a.sample);
        assert_eq!(b.dts, a.dts - first, "sample {}", a.sample);
        assert_eq!(b.keyframe, a.keyframe, "sample {}", a.sample);
        if gapless.is_none() {
            assert_eq!(b.pts, a.pts, "sample {}", a.sample);
            assert_eq!(b.presented, a.presented, "sample {}", a.sample);
        }
        assert_eq!(
            bytes_of(output, b),
            bytes_of(source, a),
            "sample {}",
            a.sample
        );
    }
    assert_eq!(
        summary.duration,
        out_packets
            .iter()
            .map(|p| u64::from(p.duration))
            .sum::<u64>()
    );
    match (src.edit_list, out.edit_list) {
        (EditList::None, EditList::None) => {}
        (
            EditList::Simple {
                empty: se,
                media_time: sm,
                segment: ss,
            },
            EditList::Simple {
                empty: oe,
                media_time: om,
                segment: os,
            },
        ) => {
            assert_eq!(movie.timescale, src_movie.timescale);
            assert_eq!((oe, os, om), (se, ss, sm - first));
        }
        (
            EditList::None,
            EditList::Simple {
                empty,
                media_time,
                segment,
            },
        ) => {
            let g = gapless.expect("an added edit list needs an iTunSMPB item");
            assert_eq!(first, 0);
            assert_eq!(empty, 0);
            assert_eq!(media_time, i64::from(g.encoder_delay));
            let media = u64::from(src.timescale);
            let movie_ts = u64::from(movie.timescale);
            assert_eq!(segment, (g.original_samples * movie_ts + media / 2) / media);
            assert_eq!(
                u64::from(g.encoder_delay) + u64::from(g.padding) + g.original_samples,
                summary.duration
            );
        }
        (EditList::Multiple, EditList::Multiple) => {
            // Several media edits are the source's entries with their media
            // times moved by the first decode time, which output decode
            // times leave at 0 (docs/design/edit-list-writers.md, "M4A
            // extraction").
            assert_eq!(movie.timescale, src_movie.timescale);
            assert_eq!(out.edits.len(), src.edits.len());
            for (a, b) in src.edits.iter().zip(&out.edits) {
                assert_eq!(b.segment_duration, a.segment_duration);
                assert_eq!(b.media_rate, a.media_rate);
                let moved = if a.media_time == -1 {
                    -1
                } else {
                    a.media_time - first
                };
                assert_eq!(b.media_time, moved);
            }
        }
        other => panic!("edit lists differ: {other:?}"),
    }
}

/// `moov` of `movie` (an [`aac_movie`]) with `extra` appended to its children.
fn with_moov_children(movie: &[u8], extra: &[u8]) -> Vec<u8> {
    let at = movie.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let children = &movie[at + 8..];
    cat(&[
        movie[..at].to_vec(),
        bx(b"moov", &cat(&[children.to_vec(), extra.to_vec()])),
    ])
}

/// `file` with `bytes` inserted at `at`, and the boxes of `kinds` (each
/// the first of its type, and each enclosing `at`) grown by as much.
fn inserted(file: &[u8], kinds: &[&[u8; 4]], at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut out = file.to_vec();
    for kind in kinds {
        let start = file.windows(4).position(|w| w == *kind).unwrap() - 4;
        let size = u32::from_be_bytes(out[start..start + 4].try_into().unwrap());
        out[start..start + 4].copy_from_slice(&(size + bytes.len() as u32).to_be_bytes());
    }
    out.splice(at..at, bytes.iter().copied());
    out
}

/// An item list entry `kind` with one `data` box of `type_indicator`.
fn list_item(kind: &[u8; 4], type_indicator: u32, value: &[u8]) -> Vec<u8> {
    bx(
        kind,
        &bx(b"data", &cat(&[u32s(&[type_indicator, 0]), value.to_vec()])),
    )
}

/// `udta`/`meta`/`ilst` holding `items`.
fn items_udta(items: &[Vec<u8>]) -> Vec<u8> {
    let mut hdlr = u32s(&[0]);
    hdlr.extend_from_slice(b"mdirappl");
    hdlr.extend_from_slice(&[0u8; 9]);
    let meta = full(
        b"meta",
        0,
        0,
        &cat(&[full(b"hdlr", 0, 0, &hdlr), bx(b"ilst", &cat(items))]),
    );
    bx(b"udta", &meta)
}

/// An iTunes `iTunSMPB` item list entry holding `text`.
fn smpb_item(text: &str) -> Vec<u8> {
    bx(
        b"----",
        &cat(&[
            full(b"mean", 0, 0, b"com.apple.iTunes"),
            full(b"name", 0, 0, b"iTunSMPB"),
            bx(b"data", &cat(&[u32s(&[1, 0]), text.as_bytes().to_vec()])),
        ]),
    )
}

/// `udta`/`meta`/`ilst` with one iTunes `iTunSMPB` item holding `text`.
fn smpb_udta(text: &str) -> Vec<u8> {
    items_udta(&[smpb_item(text)])
}

#[test]
fn declared_media_duration_is_copied() {
    // The media header declares 100 ticks less than the 100 samples of 1024.
    let mut source = aac_movie(100, 10, None, false);
    let at = source.windows(4).position(|w| w == b"mdhd").unwrap() + 4 + 16;
    source[at..at + 4].copy_from_slice(&(100 * 1024 - 100u32).to_be_bytes());
    let src = probe(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert!(!src.tracks[0].warnings.is_empty());
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_eq!(summary.duration, 100 * 1024);
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.tracks[0].mdhd_duration, 100 * 1024 - 100);
    assert_eq!(out.tracks[0].duration, src.tracks[0].duration);
    assert_round_trip(&source, 0, &output, &summary);
}

/// Apple's list of Macintosh language codes, with its names (QuickTime File
/// Format, "Language code values"), and their ISO 639-2/T codes. The list
/// leaves out 86, which Apple's `Script.h` calls `langTigrinya`.
#[rustfmt::skip]
const MACINTOSH_LANGUAGES: [(u16, &str, &[u8; 3]); 106] = [
    (0, "English", b"eng"), (1, "French", b"fra"), (2, "German", b"deu"),
    (3, "Italian", b"ita"), (4, "Dutch", b"nld"), (5, "Swedish", b"swe"),
    (6, "Spanish", b"spa"), (7, "Danish", b"dan"), (8, "Portuguese", b"por"),
    (9, "Norwegian", b"nor"), (10, "Hebrew", b"heb"), (11, "Japanese", b"jpn"),
    (12, "Arabic", b"ara"), (13, "Finnish", b"fin"), (14, "Greek", b"ell"),
    (15, "Icelandic", b"isl"), (16, "Maltese", b"mlt"), (17, "Turkish", b"tur"),
    (18, "Croatian", b"hrv"), (19, "Traditional Chinese", b"zho"), (20, "Urdu", b"urd"),
    (21, "Hindi", b"hin"), (22, "Thai", b"tha"), (23, "Korean", b"kor"),
    (24, "Lithuanian", b"lit"), (25, "Polish", b"pol"), (26, "Hungarian", b"hun"),
    (27, "Estonian", b"est"), (28, "Latvian", b"lav"), (29, "Sami", b"smi"),
    (30, "Faroese", b"fao"), (31, "Farsi", b"fas"), (32, "Russian", b"rus"),
    (33, "Simplified Chinese", b"zho"), (34, "Flemish", b"nld"), (35, "Irish", b"gle"),
    (36, "Albanian", b"sqi"), (37, "Romanian", b"ron"), (38, "Czech", b"ces"),
    (39, "Slovak", b"slk"), (40, "Slovenian", b"slv"), (41, "Yiddish", b"yid"),
    (42, "Serbian", b"srp"), (43, "Macedonian", b"mkd"), (44, "Bulgarian", b"bul"),
    (45, "Ukrainian", b"ukr"), (46, "Belarusian", b"bel"), (47, "Uzbek", b"uzb"),
    (48, "Kazakh", b"kaz"), (49, "Azerbaijani", b"aze"), (50, "AzerbaijanAr", b"aze"),
    (51, "Armenian", b"hye"), (52, "Georgian", b"kat"), (53, "Moldavian", b"ron"),
    (54, "Kirghiz", b"kir"), (55, "Tajiki", b"tgk"), (56, "Turkmen", b"tuk"),
    (57, "Mongolian", b"mon"), (58, "MongolianCyr", b"mon"), (59, "Pashto", b"pus"),
    (60, "Kurdish", b"kur"), (61, "Kashmiri", b"kas"), (62, "Sindhi", b"snd"),
    (63, "Tibetan", b"bod"), (64, "Nepali", b"nep"), (65, "Sanskrit", b"san"),
    (66, "Marathi", b"mar"), (67, "Bengali", b"ben"), (68, "Assamese", b"asm"),
    (69, "Gujarati", b"guj"), (70, "Punjabi", b"pan"), (71, "Oriya", b"ori"),
    (72, "Malayalam", b"mal"), (73, "Kannada", b"kan"), (74, "Tamil", b"tam"),
    (75, "Telugu", b"tel"), (76, "Sinhala", b"sin"), (77, "Burmese", b"mya"),
    (78, "Khmer", b"khm"), (79, "Lao", b"lao"), (80, "Vietnamese", b"vie"),
    (81, "Indonesian", b"ind"), (82, "Tagalog", b"tgl"), (83, "MalayRoman", b"msa"),
    (84, "MalayArabic", b"msa"), (85, "Amharic", b"amh"), (86, "Tigrinya", b"tir"),
    (87, "Oromo", b"orm"), (88, "Somali", b"som"), (89, "Swahili", b"swa"),
    (90, "Kinyarwanda", b"kin"), (91, "Rundi", b"run"), (92, "Nyanja", b"nya"),
    (93, "Malagasy", b"mlg"), (94, "Esperanto", b"epo"), (128, "Welsh", b"cym"),
    (129, "Basque", b"eus"), (130, "Catalan", b"cat"), (131, "Latin", b"lat"),
    (132, "Quechua", b"que"), (133, "Guarani", b"grn"), (134, "Aymara", b"aym"),
    (135, "Tatar", b"tat"), (136, "Uighur", b"uig"), (137, "Dzongkha", b"dzo"),
    (138, "JavaneseRom", b"jav"),
];

/// The ISO 639-2/T code of a Macintosh language code, `und` for others.
fn macintosh_language(code: u16) -> [u8; 3] {
    let listed = MACINTOSH_LANGUAGES.iter().find(|row| row.0 == code);
    listed.map_or(*b"und", |row| *row.2)
}

#[test]
fn a_macintosh_language_code_names_its_language() {
    let mut source = aac_movie(100, 10, None, false);
    let at = source.windows(4).position(|w| w == b"mdhd").unwrap() + 4 + 20;
    for code in (0..=151u16).chain([0x3ff, 0x7fff]) {
        source[at..at + 2].copy_from_slice(&code.to_be_bytes());
        let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        let movie = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        let named = movie.tracks[0].language;
        assert_eq!(named, Some(macintosh_language(code)), "{code}");
    }
}

#[test]
fn a_matching_gapless_item_becomes_an_edit_list() {
    // 100 samples of 1024 = 102,400 = 2,112 delay + 100,000 + 288 padding.
    let plain = aac_movie(100, 10, None, false);
    let source = with_moov_children(
        &plain,
        &smpb_udta(" 00000000 00000840 00000120 00000000000186A0 00000000"),
    );
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    // 100,000 samples at 48 kHz in movie ticks of 1 ms, rounded: 2,083.
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 0,
            media_time: 2112,
            segment: 2083
        }
    );
    assert_round_trip(&source, 0, &output, &summary);
    // The item itself is not copied: no `udta` or `meta` box of the source is.
    assert!(!output.windows(8).any(|w| w == b"iTunSMPB"));

    // An item that does not add up to the samples, one that describes a
    // longer recording, and one beside an edit list change nothing.
    for text in [
        " 00000000 00000840 00000120 00000000000186A1",
        " 00000000 00000840 000003DC 00000000004D8BE4",
        " 00000000 00000840 00000120",
    ] {
        let source = with_moov_children(&plain, &smpb_udta(text));
        let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        let out = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(out.tracks[0].edit_list, EditList::None, "{text}");
    }
    let edited = aac_movie(100, 10, Some((0, 1024, 2000)), false);
    let source = with_moov_children(
        &edited,
        &smpb_udta(" 00000000 00000840 00000120 00000000000186A0"),
    );
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 0,
            media_time: 1024,
            segment: 2000
        }
    );
    assert_round_trip(&source, 0, &output, &summary);
}

/// The gapless item counts samples, so it says nothing about packets that
/// don't last as long as their frames, and nothing where two tracks or
/// fragments could be meant.
#[test]
fn a_gapless_item_describes_whole_frames_of_one_track() {
    let aac = bx(
        b"mp4a",
        &cat(&[common::audio_entry(b"mp4a").split_off(8), esds()]),
    );
    let alac = common::lossless_entry(b"alac", common::alac_cookie(48_000, 16));
    let sound = |id, entry: &[u8], timescale, durations: &[u32]| text_movie::TrackSpec {
        handler: *b"soun",
        entry: entry.to_vec(),
        samples: durations.iter().map(|d| (vec![0; 10], *d)).collect(),
        timescale,
        ..text_movie::TrackSpec::tx3g(id, Vec::new())
    };
    let tagged = |tracks: &[text_movie::TrackSpec]| {
        let ticks: u32 = tracks[0].samples.iter().map(|(_, d)| d).sum();
        let text = format!(" 00000000 00000100 00000080 {:016X}", ticks - 0x180);
        with_moov_children(&text_movie::movie(tracks), &smpb_udta(&text))
    };
    let read = |source: &[u8]| {
        let limits = Limits::default();
        let movie = probe(SliceSource::new(source), &limits, &Allowlist::default()).unwrap();
        let item = movie.gapless_edit(&movie.tracks[0], SliceSource::new(source));
        item.unwrap().is_some()
    };
    for (entry, timescale, durations, applies) in [
        (&aac, 48_000, [1024, 1024, 1024, 1024], true),
        (&aac, 48_000, [1024, 1024, 1024, 100], true),
        (&aac, 48_000, [1023, 1025, 1024, 1024], false),
        (&aac, 48_000, [1024, 1024, 1024, 1025], false),
        (&aac, 48_000, [2048, 2048, 2048, 2048], false),
        (&aac, 1_000, [1024, 1024, 1024, 1024], false),
        (&alac, 48_000, [4096, 4096, 4096, 1000], true),
        (&alac, 48_000, [4095, 4095, 4095, 1000], false),
    ] {
        let source = tagged(&[sound(1, entry, timescale, &durations)]);
        assert_eq!(read(&source), applies, "{timescale}: {durations:?}");
    }
    let one = sound(1, &aac, 48_000, &[1024; 4]);
    // A track in an unknown codec isn't read, but counts.
    let unread = common::audio_entry(b"none");
    let source = tagged(&[one.clone(), sound(2, &unread, 48_000, &[4096])]);
    assert!(!read(&source));
    assert_eq!(extracted(&source).edit_list, EditList::None);
    assert_ne!(
        extracted(&tagged(std::slice::from_ref(&one))).edit_list,
        EditList::None
    );
    let defaults = full(b"trex", 0, 0, &u32s(&[1, 1, 1024, 10, 0]));
    let header = with_moov_children(&tagged(&[one]), &bx(b"mvex", &defaults));
    let sequence = full(b"mfhd", 0, 0, &u32s(&[1]));
    assert!(!read(&cat(&[header, bx(b"moof", &sequence)])));
}

/// A raw AAC frame of `size` bytes that ends with SBR data: a fill element
/// of two bytes with `EXT_SBR_DATA`, then `ID_END` and byte alignment
/// (ISO/IEC 14496-3 4.4.2.1, 4.4.2.7).
fn sbr_frame(size: usize) -> Vec<u8> {
    // 110 0010 1101 0000 00000000 111 000000
    let tail = [0b1100_0101, 0b1010_0000, 0b0000_0001, 0b1100_0000];
    cat(&[vec![0xaa; size - tail.len()], tail.to_vec()])
}

/// A one-track AAC movie of `frames`, all of one size, with the
/// `AudioSpecificConfig` `config` at 22,050 Hz, and `edit` as in
/// [`aac_movie`].
fn aac_22k_movie(config: &[u8], frames: &[Vec<u8>], edit: Option<(u32, i32, u32)>) -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
    let mdat = bx(b"mdat", &frames.concat());
    let n = frames.len() as u32;
    let moov = audio_moov(
        (config, 22_050),
        n,
        frames[0].len() as u32,
        edit,
        false,
        n,
        &[(ftyp.len() + 8) as u32],
    );
    cat(&[ftyp, mdat, moov])
}

/// The output's one track.
fn extracted(source: &[u8]) -> Track {
    let (_, output) = extract(source, TrackChoice::FirstAudio).unwrap();
    probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap()
    .tracks
    .remove(0)
}

#[test]
fn he_aac_is_timed_at_its_decoded_rate() {
    // SBR at 44.1 kHz in the configuration: object type 5 (hierarchical),
    // and AAC LC with a backward-compatible extension (sync extension
    // 0x2b7, object type 5, sbrPresentFlag 1, extension index 4).
    let hierarchical = [0x2b, 0x92, 0x08];
    let compatible = [0x13, 0x90, 0x56, 0xe5, 0xa0];
    let plain = vec![0u8; 10];
    for config in [hierarchical.as_slice(), &compatible] {
        let source = aac_22k_movie(config, &vec![plain.clone(); 100], Some((0, 2048, 4000)));
        let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        assert_eq!((summary.timescale, summary.duration), (22_050, 102_400));
        let movie = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        let track = &movie.tracks[0];
        assert_eq!(track.timescale, 44_100, "{config:x?}");
        assert_eq!(track.description.sample_rate, Some(44_100), "{config:x?}");
        assert_eq!(
            track.description.codec_config,
            probe(
                SliceSource::new(&source),
                &Limits::default(),
                &Allowlist::default()
            )
            .unwrap()
            .tracks[0]
                .description
                .codec_config
        );
        assert_eq!(track.mdhd_duration, 204_800);
        assert_eq!(
            track.edit_list,
            EditList::Simple {
                empty: 0,
                media_time: 4096,
                segment: 4000
            }
        );
        let all = packets(&movie, track, &output);
        assert_eq!(all.len(), 100);
        assert!(all.iter().all(|p| p.duration == 2048));
        assert!(all.iter().all(|p| bytes_of(&output, p) == plain));
    }
    // SBR at 96 kHz from a 48 kHz core does not fit the sample entry's
    // 16.16 rate: the track keeps its own.
    let wide = cat(&[
        bx(b"ftyp", b"isom\0\0\x02\0isom"),
        bx(b"mdat", &plain.repeat(10)),
    ]);
    let moov = audio_moov(
        (&[0x29, 0x90, 0x08, 0x00], 48_000),
        10,
        10,
        None,
        false,
        10,
        &[(wide.len() - 100) as u32],
    );
    let track = extracted(&cat(&[wide, moov]));
    assert_eq!(
        (track.timescale, track.description.sample_rate),
        (48_000, Some(48_000))
    );
    // A signalled stream of fewer frames than any count is scaled too: the
    // configuration, not the frames, decides.
    assert_eq!(
        extracted(&aac_22k_movie(
            &hierarchical,
            std::slice::from_ref(&plain),
            None
        ))
        .timescale,
        44_100
    );
    // An `iTunSMPB` item that adds up in the source's ticks (2,112 +
    // 100,000 + 288 = 102,400) gives the same edit, in the output's ticks;
    // 100,000 samples at 22.05 kHz in movie ticks of 1 ms, rounded: 4,535.
    let source = with_moov_children(
        &aac_22k_movie(&hierarchical, &vec![plain.clone(); 100], None),
        &smpb_udta(" 00000000 00000840 00000120 00000000000186A0 00000000"),
    );
    assert_eq!(
        extracted(&source).edit_list,
        EditList::Simple {
            empty: 0,
            media_time: 2 * 2112,
            segment: 4535
        }
    );
}

#[test]
fn sbr_data_in_the_frames_alone_keeps_the_core_rate() {
    // AAC LC at 22.05 kHz whose configuration signals no SBR keeps its
    // rate, whatever its frames end with: every frame ending with an SBR
    // fill element, none, or a data stream element whose payload ends with
    // the bits of one (a silent single channel element, a three-byte data
    // stream element, then ID_END), in every frame or only a few.
    let stereo = [0x13, 0x90];
    let mono = [0x13, 0x88];
    let dse = vec![0x00, 0x00, 0x00, 0x04, 0x00, 0x1b, 0x16, 0x80, 0x07];
    for (config, frame, n) in [
        (mono.as_slice(), dse.clone(), 100),
        (&mono, dse.clone(), 16),
        (&mono, dse.clone(), 3),
        (&stereo, sbr_frame(10), 100),
        (&stereo, vec![0u8; 10], 100),
    ] {
        let track = extracted(&aac_22k_movie(config, &vec![frame.clone(); n], None));
        assert_eq!(track.timescale, 22_050, "{frame:x?} {n}");
        assert_eq!(
            track.description.sample_rate,
            Some(22_050),
            "{frame:x?} {n}"
        );
    }
}

#[test]
fn aac_track_round_trips() {
    let source = common::av_movie_with(common::aac_entry(), false);
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_eq!(summary.stream_index, 1);
    assert_eq!(summary.samples, 4);
    assert_eq!(summary.timescale, common::TIMESCALE);
    assert_eq!(summary.duration, 2048);
    assert_round_trip(&source, 1, &output, &summary);
    // The layout: `ftyp` (M4A brands), then `moov`, then `mdat`.
    assert_eq!(&output[4..8], b"ftyp");
    assert_eq!(&output[8..12], b"M4A ");
    assert_eq!(&output[16..28], b"M4A mp42isom");
    assert_eq!(&output[32..36], b"moov");
    let moov_len = u32::from_be_bytes(output[28..32].try_into().unwrap()) as usize;
    assert_eq!(&output[28 + moov_len + 4..28 + moov_len + 8], b"mdat");
    assert_eq!(output.len(), 28 + moov_len + 8 + 400);
    // The same track chosen by stream index gives the same bytes.
    let (_, again) = extract(&source, TrackChoice::Stream(1)).unwrap();
    assert_eq!(again, output);
}

#[test]
fn only_user_chosen_metadata_is_copied() {
    let source = common::av_movie_with(common::aac_entry(), false);
    let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    for kind in [b"udta", b"meta", b"avc1", b"vide"] {
        assert!(
            !output.windows(4).any(|w| w == kind),
            "{}",
            String::from_utf8_lossy(kind)
        );
    }
}

#[test]
fn the_source_description_is_copied() {
    // An `aac_movie` whose handler is named, whose track has user data and
    // whose movie has an item list with a title and a cover picture.
    let plain = aac_movie(100, 10, None, false);
    let hdlr = plain.windows(4).position(|w| w == b"hdlr").unwrap() - 4;
    let hdlr_end = hdlr + u32::from_be_bytes(plain[hdlr..hdlr + 4].try_into().unwrap()) as usize;
    let named = inserted(
        &plain,
        &[b"moov", b"trak", b"mdia", b"hdlr"],
        hdlr_end - 1,
        b"My Audio",
    );
    let track_udta = bx(b"udta", &bx(b"name", b"Track one"));
    let described = inserted(&named, &[b"moov", b"trak"], named.len(), &track_udta);
    let cover = b"\xff\xd8\xff\xe0 a cover";
    let source = with_moov_children(
        &described,
        &items_udta(&[
            list_item(b"\xa9nam", 1, b"A title"),
            list_item(b"covr", 13, cover),
        ]),
    );
    let has = |data: &[u8], what: &[u8]| data.windows(what.len()).any(|w| w == what);

    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_round_trip(&source, 0, &output, &summary);
    let movie = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(movie.tracks[0].handler_name.as_deref(), Some("My Audio"));
    let read =
        coreav_isobmff::metadata::read(SliceSource::new(&output), &Limits::default()).unwrap();
    assert_eq!(read.covers().count(), 0);
    assert!(!has(&output, cover));
    let title = read.items.iter().find_map(|item| match &item.value {
        coreav_isobmff::metadata::ItemValue::ListItem { data, .. } if item.track.is_none() => {
            data.first().map(|value| value.value.clone())
        }
        _ => None,
    });
    assert_eq!(title.as_deref(), Some(b"A title".as_slice()));
    assert!(read.items.iter().any(|item| item.track == Some(0)
        && matches!(&item.value, coreav_isobmff::metadata::ItemValue::UserData { kind, payload }
            if kind.0 == *b"name" && payload == b"Track one")));

    for metadata in [HeaderMetadata::Clear, HeaderMetadata::MediaTime] {
        let mut out = Vec::new();
        extract_audio(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            metadata,
            &mut out,
        )
        .unwrap();
        for what in [
            b"udta".as_slice(),
            b"meta",
            b"A title",
            b"Track one",
            b"My Audio",
        ] {
            assert!(
                !has(&out, what),
                "{metadata:?}: {}",
                String::from_utf8_lossy(what)
            );
        }
        assert!(has(&out, b"SoundHandler\0"), "{metadata:?}");
    }
}

/// `data` extracted with `limits`.
fn extract_within(data: &[u8], limits: &Limits) -> Vec<u8> {
    let mut out = Vec::new();
    extract_audio(
        SliceSource::new(data),
        limits,
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    )
    .unwrap();
    out
}

fn has(data: &[u8], what: &[u8]) -> bool {
    data.windows(what.len()).any(|w| w == what)
}

/// A cut keeps the boxes that describe the movie and its track, without what
/// is only true of the whole source: its gapless item, whether or not it adds
/// up, and its chapter list. The cover pictures are left out too.
#[test]
fn a_cut_keeps_the_tags_of_its_source() {
    let cover = list_item(b"covr", 13, b"\xff\xd8\xff\xe0 a picture");
    let titles = [&b"A title"[..], b"Track title"].map(|t| list_item(b"\xa9nam", 1, t));
    let list = |start: u8| {
        let head = [1, 0, 0, 0, 0, 0, 0, 0, 1];
        let chapter = [0, 0, 0, 0, 0, 0, 0, start, 1, b'a'];
        bx(b"chpl", &[&head[..], &chapter].concat())
    };
    let plain = aac_movie(100, 10, None, false);
    let track = items_udta(&[titles[1].clone(), cover.clone()]);
    let tracked = inserted(&plain, &[b"moov", b"trak"], plain.len(), &track);
    let large = list_item(b"covr", 13, &vec![9; 1_100_000]);
    // Its `data` box is longer than the item.
    let cut_off = bx(b"covr", b"\0\0\x01\0data a picture");
    for (gapless, cover) in [
        (
            " 00000000 00000840 00000120 00000000000186A0 00000000",
            &cover,
        ),
        (
            " 00000000 00000840 00000000 0000000000000001 00000000",
            &large,
        ),
        (
            " 00000000 00000840 00000120 00000000000186A0 00000000",
            &cut_off,
        ),
    ] {
        let items = items_udta(&[titles[0].clone(), cover.clone(), smpb_item(gapless)]);
        let children = cat(&[list(5), items[8..].to_vec(), bx(b"meta", &[])]);
        let source = with_moov_children(&tracked, &bx(b"udta", &children));
        let chapter = Chapter {
            start_ns: 0,
            end_ns: 300_000_000,
            title: Some("b".to_owned()),
            replaced: false,
        };
        for chapters in [&[][..], &[chapter]] {
            let mut out = Vec::new();
            clip_audio_mp4(
                SliceSource::new(&source),
                &Limits::default(),
                &Allowlist::default(),
                &AudioClipOptions {
                    audio: TrackChoice::FirstAudio,
                    start: Rational::from_int(0),
                    end: Rational::new(1, 2),
                },
                chapters,
                &mut out,
            )
            .unwrap();
            assert!(has(&out, &items_udta(&titles[1..])));
            assert!(has(&out, &items_udta(&titles[..1])[8..]));
            assert!(!has(&out, &bx(b"meta", &[])));
            assert!(!has(&out, b"covr") && !has(&out, b"iTunSMPB"));
            assert!(!has(&out, &list(5)));
            assert_eq!(has(&out, b"chpl"), !chapters.is_empty());
            let boxes = out.windows(4).filter(|w| w == b"udta").count();
            assert_eq!(boxes, 2);
        }
    }
}

#[test]
fn every_cover_picture_is_left_out() {
    // A cover item of two pictures in the movie's item list and in the
    // track's, and an item list that ends in a box that does not parse.
    let pictures = [b"\xff\xd8\xff\xe0 one".as_slice(), b"\x89PNG two"];
    let covers = bx(
        b"covr",
        &cat(&pictures.map(|p| bx(b"data", &cat(&[u32s(&[13, 0]), p.to_vec()])))),
    );
    let hidden = cat(&[u32s(&[0x100]), b"covr".to_vec(), b"\x89PNG three".to_vec()]);
    let plain = aac_movie(100, 10, None, false);
    let track_tags = items_udta(&[list_item(b"\xa9nam", 1, b"Track title"), covers.clone()]);
    let tracked = inserted(&plain, &[b"moov", b"trak"], plain.len(), &track_tags);
    let source = with_moov_children(
        &tracked,
        &items_udta(&[list_item(b"\xa9nam", 1, b"A title"), covers, hidden]),
    );
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_round_trip(&source, 0, &output, &summary);
    for picture in [pictures[0], pictures[1], b"\x89PNG three"] {
        assert!(!has(&output, picture), "{picture:x?}");
    }
    assert!(!has(&output, b"covr"));
    assert!(has(&output, b"A title") && has(&output, b"Track title"));
}

/// The gapless item that the edit list stands for is found behind a cover.
#[test]
fn a_cover_before_the_gapless_item_changes_nothing() {
    let gapless = " 00000000 00000840 00000120 00000000000186A0 00000000";
    let title = list_item(b"\xa9nam", 1, b"A title");
    let plain = aac_movie(100, 10, None, false);
    let output = |items: &[Vec<u8>]| {
        let source = with_moov_children(&plain, &items_udta(items));
        extract(&source, TrackChoice::FirstAudio).unwrap().1
    };
    let bare = output(&[title.clone(), smpb_item(gapless)]);
    assert!(!has(&bare, b"iTunSMPB"));
    for size in [100, 1_100_000] {
        let cover = list_item(b"covr", 13, &vec![1; size]);
        let covered = output(&[title.clone(), cover, smpb_item(gapless)]);
        assert!(covered == bare, "{size}");
    }
}

/// The pictures that the caller names stay, of any size.
#[test]
fn named_cover_pictures_stay() {
    for size in [100, 1_100_000] {
        let data = |mark: u8| bx(b"data", &cat(&[u32s(&[13, 0]), vec![mark; size]]));
        let pictures = [1, 2, 3].map(data);
        let title = list_item(b"\xa9nam", 1, b"A title");
        let list = |pictures: &[Vec<u8>]| items_udta(&[title.clone(), bx(b"covr", &cat(pictures))]);
        let plain = aac_movie(100, 10, None, false);
        let source = with_moov_children(&plain, &list(&pictures));
        let at = |picture: &Vec<u8>| {
            let found = source.windows(picture.len()).position(|w| w == picture);
            found.unwrap() as u64 + 16
        };
        let kept = [at(&pictures[2]), at(&pictures[0])];
        let mut out = Vec::new();
        extract_audio_from(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            Rational::from_int(0),
            &[],
            KeptCovers {
                offsets: &kept,
                all_metadata: false,
            },
            &mut out,
        )
        .unwrap();
        let [first, _, last] = pictures;
        assert!(has(&out, &list(&[first, last])), "{size}");
        let none = extract(&source, TrackChoice::FirstAudio).unwrap().1;
        assert!(
            has(&none, &items_udta(std::slice::from_ref(&title))),
            "{size}"
        );
    }
}

/// A QuickTime `meta` box (no version and flags) with handler `mdta`, a
/// `keys` box counting `count` keys and holding `keys`, and an `ilst`
/// whose entries are numbered by key (from 1), each with one `data` box of
/// a type indicator and a value.
fn keyed_meta(keys: &[&[u8]], count: u32, entries: &[(u32, u32, &[u8])]) -> Vec<u8> {
    let mut hdlr = u32s(&[0]);
    hdlr.extend_from_slice(b"mdta");
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut list = u32s(&[0, count]);
    for key in keys {
        list.extend(u32s(&[8 + key.len() as u32]));
        list.extend_from_slice(b"mdta");
        list.extend_from_slice(key);
    }
    let items: Vec<Vec<u8>> = entries
        .iter()
        .map(|(index, type_indicator, value)| {
            bx(
                &index.to_be_bytes(),
                &bx(
                    b"data",
                    &cat(&[u32s(&[*type_indicator, 0]), value.to_vec()]),
                ),
            )
        })
        .collect();
    bx(
        b"meta",
        &cat(&[
            full(b"hdlr", 0, 0, &hdlr),
            bx(b"keys", &list),
            bx(b"ilst", &cat(&items)),
        ]),
    )
}

/// The first half second of `source`, copied within `limits`.
fn cut_within(source: &[u8], limits: &Limits) -> Vec<u8> {
    let mut out = Vec::new();
    clip_audio_mp4(
        SliceSource::new(source),
        limits,
        &Allowlist::default(),
        &AudioClipOptions {
            audio: TrackChoice::FirstAudio,
            start: Rational::from_int(0),
            end: Rational::new(1, 2),
        },
        &[],
        &mut out,
    )
    .unwrap();
    out
}

fn cut(source: &[u8]) -> Vec<u8> {
    cut_within(source, &Limits::default())
}

/// `tags` in the user data of the movie and of its track.
fn tagged_twice(tags: &[Vec<u8>]) -> Vec<u8> {
    let udta = bx(b"udta", &cat(tags));
    let plain = aac_movie(100, 10, None, false);
    let tracked = inserted(&plain, &[b"moov", b"trak"], plain.len(), &udta);
    with_moov_children(&tracked, &udta)
}

/// Tags that measure the whole source, keyed or free-form, would be false in a
/// cut.
#[test]
fn a_cut_leaves_out_what_measures_its_source() {
    let long = [&b"_STATISTICS_"[..], &[b'X'; 300]].concat();
    let stale: [&[u8]; 12] = [
        &long,
        b"DURATION-en-US",
        b"bps-zh-Hant-TW",
        b"iTunSMPB-kor",
        b"DURATION",
        b"duration-eng",
        b"BPS",
        b"NUMBER_OF_FRAMES-kor",
        b"NUMBER OF BYTES",
        b"_STATISTICS_TAGS",
        b"_statistics_writing_app-eng",
        b"iTunSMPB",
    ];
    let own: [&[u8]; 6] = [
        b"title",
        b"ENCODER",
        b"DURATION_NOTE",
        b"BPS-x",
        b"DURATION-note",
        b"DURATION-en-",
    ];
    let names = [&stale[..], &own].concat();
    let values: Vec<_> = names
        .iter()
        .map(|n| [b"value of ", *n, b"."].concat())
        .collect();
    let entries: Vec<_> = (1..).zip(&values).map(|(i, v)| (i, 1, &v[..])).collect();
    let keyed = keyed_meta(&names, names.len() as u32, &entries);
    let free = names.iter().zip(&values).map(|(name, value)| {
        let parts = [
            full(b"mean", 0, 0, b"com.apple.iTunes"),
            full(b"name", 0, 0, name),
            bx(b"data", &cat(&[u32s(&[1, 0]), value.clone()])),
        ];
        bx(b"----", &cat(&parts))
    });
    let free = items_udta(&free.collect::<Vec<_>>())[8..].to_vec();
    for tags in [keyed, free] {
        let out = cut(&tagged_twice(&[tags]));
        for (index, value) in values.iter().enumerate() {
            let copies = out.windows(value.len()).filter(|w| w == value).count();
            let wanted = if index < stale.len() { 0 } else { 2 };
            assert_eq!(copies, wanted, "{}", names[index].escape_ascii());
        }
    }
    let alone = keyed_meta(&[b"DURATION"], 1, &[(1, 1, b"4 s")]);
    assert!(!has(&cut(&tagged_twice(&[alone])), b"udta"));
}

/// Many items can name one long key, which must not be read for each of them.
#[test]
fn a_cut_reads_no_long_key_for_each_of_its_items() {
    let key = [&b"DURATION-"[..], &vec![b'a'; 1 << 20]].concat();
    let entries = vec![(1, 1, &b"v"[..]); 20_000];
    let file = tagged_twice(&[keyed_meta(&[&key], 1, &entries)]);
    let started = std::time::Instant::now();
    assert!(has(&cut(&file), b"DURATION-aaaa"));
    let taken = started.elapsed();
    assert!(taken < std::time::Duration::from_secs(5), "{taken:?}");
}

/// A box that can hold times or offsets of the source, or that is not known,
/// stays out of a cut.
#[test]
fn a_cut_keeps_only_boxes_known_to_hold_for_a_part() {
    let title = list_item(b"\xa9nam", 1, b"A title");
    let list = bx(b"ilst", &title);
    let handler = cat(&[b"\0\0\0\0mdirappl".to_vec(), vec![0; 9]]);
    let handler = full(b"hdlr", 0, 0, &handler);
    let kept = [
        bx(b"\xa9day", b"\0\x042024"),
        bx(b"\xa9prf", b"\0\x04\0\0Band"),
        full(b"titl", 0, 0, b"\x55\xc4A title\0"),
        full(b"loci", 0, 0, &cat(&[vec![0; 16], b"earth\0\0".to_vec()])),
        bx(b"name", b"A name"),
        full(b"kind", 0, 0, b"urn:mpeg:dash:role:2011\0dub\0"),
        full(b"meta", 0, 0, &cat(&[handler.clone(), list.clone()])),
    ];
    let times = u32s(&[2, 100, 1500]);
    let left_out = [
        bx(b"HMMT", &times),
        bx(b"XMP_", b"<xmpDM:duration/>"),
        bx(b"hnti", &bx(b"rtp ", &times)),
        bx(b"\xa9TIM", b"\0\x0b\0\x0001:00:00:00"),
        bx(b"what", &times),
        full(b"meta", 0, 0, &handler),
        full(
            b"meta",
            0,
            0,
            &cat(&[handler.clone(), full(b"iloc", 0, 0, &times)]),
        ),
    ];
    let located = [
        handler,
        full(b"iloc", 0, 0, &times),
        list,
        bx(b"xml ", b"<x/>"),
    ];
    let mixed = cat(&[
        left_out[..3].concat(),
        kept[..6].concat(),
        full(b"meta", 0, 0, &cat(&located)),
        left_out[3..].concat(),
    ]);
    let out = cut(&tagged_twice(&[mixed]));
    let udta = bx(b"udta", &cat(&kept));
    assert_eq!(out.windows(udta.len()).filter(|w| *w == udta).count(), 2);
    for kind in [
        b"HMMT", b"XMP_", b"hnti", b"\xa9TIM", b"what", b"iloc", b"xml ",
    ] {
        assert!(!has(&out, kind), "{}", kind.escape_ascii());
    }
    assert!(!has(&cut(&tagged_twice(&left_out)), b"udta"));
}

/// Covers that cannot be told apart or do not fit take no title with them, and
/// the limit is one for the movie and its tracks.
#[test]
fn a_cut_keeps_tags_beside_damaged_and_large_covers() {
    let title = list_item(b"\xa9nam", 1, b"A title");
    let without_data = [9, 1_100_000].map(|size| bx(b"covr", &bx(b"name", &vec![9; size])));
    let [small, without_data] = without_data;
    let damaged = cat(&[u32s(&[0x100]), b"covr".to_vec(), b"\x89PNG".to_vec()]);
    let large = list_item(b"covr", 13, &vec![9; 1_100_000]);
    let limits = Limits {
        max_retained_bytes: 1_060_000,
        ..Limits::default()
    };
    for (cover, limits) in [
        (small, &Limits::default()),
        (without_data, &Limits::default()),
        (damaged, &Limits::default()),
        (large, &limits),
    ] {
        let tags = items_udta(&[title.clone(), cover]);
        let source = with_moov_children(&aac_movie(100, 10, None, false), &tags);
        let out = cut_within(&source, limits);
        assert!(has(&out, &items_udta(std::slice::from_ref(&title))));
        assert!(!has(&out, b"covr"));
    }
    let picture: [&[u8]; 2] = [b"title", b"com.apple.quicktime.artwork"];
    let short = keyed_meta(&picture[..1], 2, &[(1, 1, b"A title"), (2, 13, b"\x89PNG")]);
    assert!(!has(&cut(&tagged_twice(&[short])), b"\x89PNG"));
    let long = bx(b"\xa9cmt", &[7; 600]);
    let limits = Limits {
        max_retained_bytes: 1_000,
        ..Limits::default()
    };
    let out = cut_within(&tagged_twice(std::slice::from_ref(&long)), &limits);
    assert_eq!(out.windows(long.len()).filter(|w| *w == long).count(), 1);
}

/// The boxes of a compressed movie are not where its file has bytes for them.
#[test]
fn a_cut_of_a_compressed_movie_has_no_user_data() {
    let title = bx(b"udta", &bx(b"\xa9nam", b"\0\x05\0\0Title"));
    let plain = aac_movie(100, 100, None, false);
    let source = inserted(&plain, &[b"moov", b"trak"], plain.len(), &title);
    let at = source.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let moov = &source[at..];
    let mut cmvd = u32s(&[moov.len() as u32]);
    cmvd.extend(miniz_oxide::deflate::compress_to_vec_zlib(moov, 6));
    let cmov = bx(b"cmov", &cat(&[bx(b"dcom", b"zlib"), bx(b"cmvd", &cmvd)]));
    // The title is also where its place in the inflated movie box would be.
    let mut packed = cat(&[source[..at].to_vec(), bx(b"moov", &cmov)]);
    let end = moov.len();
    packed[end - title.len()..end].copy_from_slice(&title);
    for (source, tagged) in [(&source, true), (&packed, false)] {
        let out = cut(source);
        let source = SliceSource::new(&out);
        let movie = probe(source, &Limits::default(), &Allowlist::default()).unwrap();
        assert_eq!(!movie.tracks[0].tag_boxes().is_empty(), tagged);
    }
}

/// Keyed artwork over 1 MiB is found with its keys before or after it. Where
/// the keys do not tell what is artwork, the box is left out and named, and what
/// comes after it stays.
#[test]
fn large_keyed_artwork_stays_when_its_keys_are_whole() {
    let keys: [&[u8]; 2] = [b"com.apple.quicktime.title", b"com.apple.quicktime.artwork"];
    let picture = vec![9; 1_100_000];
    let entries: [(u32, u32, &[u8]); 2] = [(1, 1, b"Keyed title"), (2, 13, &picture)];
    let plain = aac_movie(100, 10, None, false);
    let whole = keyed_meta(&keys, 2, &entries);
    let at = |kind: &[u8]| whole.windows(4).position(|w| w == kind).unwrap() - 4;
    let (first, list) = (at(b"keys"), at(b"ilst"));
    let last = [
        &whole[..first],
        &whole[list..],
        &whole[first..list],
        &bx(b"free", &vec![0; 15 << 20]),
    ]
    .concat();
    let last = bx(b"meta", &last[8..]);
    let covr = u32::from_be_bytes(*b"covr");
    let short = keyed_meta(&keys, 3, &[entries[0], (covr, 13, &picture)]);
    let title = list_item(b"\xa9nam", 1, b"A title");
    let gapless = smpb_item(" 00000000 00000840 00000120 00000000000186A0 00000000");
    let after = items_udta(&[title.clone(), gapless]);
    let title = items_udta(&[title]);
    for (meta, kept) in [(&whole, true), (&last, true), (&short, false)] {
        let inside = [&meta[..], &after[8..]].concat();
        let udta = bx(b"udta", &inside);
        let source = with_moov_children(&plain, &udta);
        let place = source.windows(64).position(|w| w == &picture[..64]);
        let place = place.unwrap() as u64;
        let mut out = Vec::new();
        let summary = extract_audio_from(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            Rational::from_int(0),
            &[],
            KeptCovers {
                offsets: &[place],
                all_metadata: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(has(&out, meta), kept);
        assert!(has(&out, &title[8..]));
        let named = summary.uncopied_metadata.iter();
        assert_eq!(
            named.filter(|b| b.contains(&place)).count(),
            usize::from(!kept)
        );
    }
}

/// Extracts with the cover pictures at `offsets`.
fn extract_with(
    source: &[u8],
    offsets: &[u64],
    all_metadata: bool,
) -> Result<(Summary, Vec<u8>), ExtractError> {
    let mut out = Vec::new();
    let summary = extract_audio_from(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        Rational::from_int(0),
        &[],
        KeptCovers {
            offsets,
            all_metadata,
        },
        &mut out,
    )?;
    Ok((summary, out))
}

/// A caller that needs all of the metadata gets an error where a box of it
/// cannot be copied, and another caller learns which.
#[test]
fn metadata_that_cannot_be_copied_is_refused_or_named() {
    let plain = aac_movie(100, 10, None, false);
    let title = items_udta(&[list_item(b"\xa9nam", 1, b"A title")]);
    let cover = items_udta(&[list_item(b"covr", 13, &[7; 100])]);
    let empty = |count: usize| vec![bx(b"udta", &[]); count];
    let whole = keyed_meta(&[b"com.apple.quicktime.title"], 1, &[(1, 1, b"Keyed")]);
    let short = keyed_meta(&[b"com.apple.quicktime.title"], 2, &[(1, 1, b"Keyed")]);
    let large = bx(b"udta", &bx(b"free", &vec![0; 17 << 20]));
    // The box of a type states one byte more than its parent has room for.
    let over = |kind: &[u8; 4]| {
        let mut boxes = title.clone();
        let at = boxes.windows(4).position(|w| w == kind).unwrap();
        boxes[at - 1] += 1;
        boxes
    };
    for (boxes, copied) in [
        (vec![cover.clone(), over(b"\xa9nam")], false),
        (vec![cover.clone(), over(b"ilst")], false),
        (vec![cover.clone(), over(b"meta")], false),
        (vec![cover.clone(), title.clone()], true),
        (
            [vec![cover.clone()], empty(62), vec![title.clone()]].concat(),
            true,
        ),
        (
            [vec![cover.clone()], empty(63), vec![title.clone()]].concat(),
            false,
        ),
        (vec![cover.clone(), whole], true),
        (vec![cover.clone(), short], false),
        (vec![cover.clone(), large], false),
    ] {
        let source = with_moov_children(&plain, &cat(&boxes));
        let at = source.windows(100).position(|w| w == [7; 100]).unwrap() as u64;
        let (_, output) = extract_with(&source, &[at], false).unwrap();
        assert!(has(&output, &cover));
        match extract_with(&source, &[at], true) {
            Ok((_, output)) => assert!(copied && has(&output, boxes.last().unwrap())),
            Err(ExtractError::Source(Error::Unsupported { .. })) => assert!(!copied),
            Err(error) => panic!("{error}"),
        }
    }
    // Boxes of the track that are not copied.
    let short = keyed_meta(&[b"com.apple.quicktime.title"], 2, &[(1, 1, b"Keyed")]);
    for (boxes, copied) in [(title, true), (short, false), (empty(65).concat(), false)] {
        let source = inserted(&plain, &[b"moov", b"trak"], plain.len(), &boxes);
        let source = with_moov_children(&source, &cover);
        let at = source.windows(100).position(|w| w == [7; 100]).unwrap() as u64;
        assert_eq!(extract_with(&source, &[at], true).is_ok(), copied);
    }
    let boxes = [empty(66), vec![cover]].concat();
    let source = with_moov_children(&plain, &cat(&boxes));
    let at = source.windows(100).position(|w| w == [7; 100]).unwrap() as u64;
    let (summary, _) = extract_with(&source, &[at], false).unwrap();
    assert!(summary.uncopied_metadata.iter().any(|b| b.contains(&at)));
}

/// The gapless item is found, and left out, behind pictures whose boxes have
/// 64-bit sizes, also in the second box.
#[test]
fn a_gapless_item_behind_large_box_headers_is_left_out() {
    let wide = |kind: &[u8; 4], body: &[u8]| {
        let size = (body.len() as u64 + 16).to_be_bytes();
        cat(&[u32s(&[1]), kind.to_vec(), size.to_vec(), body.to_vec()])
    };
    let gapless = smpb_item(" 00000000 00000840 00000120 00000000000186A0 00000000");
    let value = cat(&[u32s(&[13, 0]), vec![7; 1_100_000]]);
    let cover = wide(b"covr", &wide(b"data", &value));
    let plain = aac_movie(100, 10, None, false);
    let first = items_udta(&[list_item(b"covr", 13, &vec![8; 1_100_000])]);
    let boxes = cat(&[first, items_udta(&[cover.clone(), gapless])]);
    let source = with_moov_children(&plain, &boxes);
    let at = source.windows(64).position(|w| w == [7; 64]).unwrap() as u64;
    let (_, output) = extract_with(&source, &[at], true).unwrap();
    assert!(!has(&output, b"iTunSMPB"));
    let whole = wide(b"covr", &bx(b"data", &value));
    assert!(has(&output, &whole) || has(&output, &cover));
    assert!(extract(&output, TrackChoice::FirstAudio).is_ok());
}

#[test]
fn keyed_artwork_is_left_out() {
    // QuickTime metadata whose second key is the artwork key, in the movie
    // and in the track.
    let keys: [&[u8]; 2] = [b"com.apple.quicktime.title", b"com.apple.quicktime.artwork"];
    let (movie_picture, track_picture) = (b"\xff\xd8\xff\xe0 keyed movie", b"\x89PNG keyed track");
    let plain = aac_movie(100, 10, None, false);
    let tracked = inserted(
        &plain,
        &[b"moov", b"trak"],
        plain.len(),
        &keyed_meta(&keys, 2, &[(1, 1, b"Track title"), (2, 13, track_picture)]),
    );
    let source = with_moov_children(
        &tracked,
        &keyed_meta(&keys, 2, &[(1, 1, b"Keyed title"), (2, 13, movie_picture)]),
    );
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_round_trip(&source, 0, &output, &summary);
    assert!(!has(&output, movie_picture) && !has(&output, track_picture));
    assert!(has(&output, b"Keyed title") && has(&output, b"Track title"));
    let read =
        coreav_isobmff::metadata::read(SliceSource::new(&output), &Limits::default()).unwrap();
    assert_eq!(read.covers().count(), 0);

    // A `keys` box that holds fewer keys than it counts: which entry is the
    // artwork cannot be told, so the whole `meta` box is left out.
    let source = with_moov_children(
        &plain,
        &keyed_meta(&keys, 3, &[(1, 1, b"Keyed title"), (2, 13, movie_picture)]),
    );
    let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert!(!has(&output, movie_picture) && !has(&output, b"Keyed title"));
    assert!(!has(&output, b"mdta"));
}

#[test]
fn a_cover_past_the_box_size_limit_is_left_out() {
    // A cover picture larger than `max_box_bytes`.
    let picture = vec![0xab; 2048];
    let source = with_moov_children(
        &aac_movie(100, 10, None, false),
        &items_udta(&[
            list_item(b"\xa9nam", 1, b"A title"),
            list_item(b"covr", 13, &picture),
        ]),
    );
    let output = extract_within(
        &source,
        &Limits {
            max_box_bytes: 1024,
            ..Limits::default()
        },
    );
    assert!(has(&output, b"A title"));
    assert!(!has(&output, b"covr") && !has(&output, &picture[..64]));
}

#[test]
fn a_gapless_item_past_the_box_count_limit_is_left_out() {
    // An `iTunSMPB` item that becomes the edit list after more items than
    // `max_total_boxes` lets a reader of every item see.
    let mut items: Vec<Vec<u8>> = (0..40)
        .map(|i| list_item(b"\xa9nam", 1, format!("Title {i}").as_bytes()))
        .collect();
    items.push(smpb_item(
        " 00000000 00000840 00000120 00000000000186A0 00000000",
    ));
    let source = with_moov_children(&aac_movie(100, 10, None, false), &items_udta(&items));
    let output = extract_within(
        &source,
        &Limits {
            max_total_boxes: 64,
            ..Limits::default()
        },
    );
    let movie = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(
        movie.tracks[0].edit_list,
        EditList::Simple {
            empty: 0,
            media_time: 2112,
            segment: 2083
        }
    );
    assert!(!has(&output, b"iTunSMPB"));
    assert!(has(&output, b"Title 39"));
}

#[test]
fn source_creation_and_modification_times_stay_distinct() {
    let dates = |file: &[u8], kind: &[u8; 4]| {
        let at = file.windows(4).position(|w| w == kind).unwrap() + 4;
        if file[at] == 1 {
            (
                u64::from_be_bytes(file[at + 4..at + 12].try_into().unwrap()),
                u64::from_be_bytes(file[at + 12..at + 20].try_into().unwrap()),
            )
        } else {
            (
                u64::from(u32::from_be_bytes(file[at + 4..at + 8].try_into().unwrap())),
                u64::from(u32::from_be_bytes(
                    file[at + 8..at + 12].try_into().unwrap(),
                )),
            )
        }
    };
    for (wide, base) in [
        (false, 100u64),
        (true, 200),
        (true, u64::from(u32::MAX) + 1),
    ] {
        let mut source = aac_movie(100, 10, None, false);
        for (i, path) in [
            vec![b"moov", b"mvhd"],
            vec![b"moov", b"trak", b"tkhd"],
            vec![b"moov", b"trak", b"mdia", b"mdhd"],
        ]
        .iter()
        .enumerate()
        {
            let kind = path.last().unwrap();
            let start = source.windows(4).position(|w| w == *kind).unwrap() - 4;
            let end =
                start + u32::from_be_bytes(source[start..start + 4].try_into().unwrap()) as usize;
            let payload = source[start + 8..end].to_vec();
            let created = dates(&source, kind).0;
            let modified = base + i as u64;
            if wide {
                let duration_at = if *kind == b"tkhd" { 20 } else { 16 };
                let mut body = vec![1, payload[1], payload[2], payload[3]];
                body.extend(created.to_be_bytes());
                body.extend(modified.to_be_bytes());
                body.extend_from_slice(&payload[12..duration_at]);
                let duration =
                    u32::from_be_bytes(payload[duration_at..duration_at + 4].try_into().unwrap());
                body.extend(u64::from(duration).to_be_bytes());
                body.extend_from_slice(&payload[duration_at + 4..]);
                source = inserted(&source, path, end, &[0; 12]);
                source[start + 8..end + 12].copy_from_slice(&body);
            } else {
                source[start + 16..start + 20].copy_from_slice(&(modified as u32).to_be_bytes());
            }
        }
        let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        let parsed = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(parsed.modification_time, base);
        assert_eq!(parsed.tracks[0].modification_time, base + 1);
        assert_eq!(parsed.tracks[0].media_modification_time, base + 2);
        for kind in [b"mvhd", b"tkhd", b"mdhd"] {
            assert_eq!(
                dates(&output, kind),
                dates(&source, kind),
                "{kind:?} {wide} {base}"
            );
        }
        for metadata in [HeaderMetadata::Clear, HeaderMetadata::MediaTime] {
            let mut output = Vec::new();
            extract_audio(
                SliceSource::new(&source),
                &Limits::default(),
                &Allowlist::default(),
                TrackChoice::FirstAudio,
                metadata,
                &mut output,
            )
            .unwrap();
            let expected = if metadata == HeaderMetadata::Clear {
                0
            } else {
                dates(&source, b"mdhd").0
            };
            for kind in [b"mvhd", b"tkhd", b"mdhd"] {
                assert_eq!(dates(&output, kind), (expected, expected));
            }
        }
    }
}

#[test]
fn cleared_header_metadata_leaves_the_audio_as_it_was() {
    let source = aac_movie(100, 10, Some((0, 1024, 2000)), false);
    let (_, copied) = extract(&source, TrackChoice::FirstAudio).unwrap();
    let mut cleared = Vec::new();
    extract_audio(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Clear,
        &mut cleared,
    )
    .unwrap();
    let probed = |data: &[u8]| {
        probe(
            SliceSource::new(data),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap()
    };
    let (copied_movie, cleared_movie) = (probed(&copied), probed(&cleared));
    let (copied_track, cleared_track) = (&copied_movie.tracks[0], &cleared_movie.tracks[0]);
    assert_eq!(copied_movie.creation_time, 0x7c25_b080);
    assert_eq!(copied_track.media_creation_time, 0x7c25_b081);
    assert_eq!(copied_track.language, Some(*b"fra"));
    assert_eq!(cleared_movie.creation_time, 0);
    assert_eq!(cleared_track.creation_time, 0);
    assert_eq!(cleared_track.media_creation_time, 0);
    assert_eq!(cleared_track.language, Some(*b"und"));
    assert_eq!(cleared.len(), copied.len());
    assert_eq!(cleared_track.edit_list, copied_track.edit_list);
    assert_eq!(cleared_movie.mvhd_duration, copied_movie.mvhd_duration);
    assert_eq!(cleared_track.mdhd_duration, copied_track.mdhd_duration);
    assert_eq!(
        packets(&cleared_movie, cleared_track, &cleared),
        packets(&copied_movie, copied_track, &copied)
    );
}

#[test]
fn the_media_creation_time_can_date_every_header() {
    let source = aac_movie(100, 10, None, false);
    let mut out = Vec::new();
    extract_audio(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::MediaTime,
        &mut out,
    )
    .unwrap();
    let movie = probe(
        SliceSource::new(&out),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    let track = &movie.tracks[0];
    assert_eq!(movie.creation_time, 0x7c25_b081);
    assert_eq!(track.creation_time, 0x7c25_b081);
    assert_eq!(track.media_creation_time, 0x7c25_b081);
    assert_eq!(track.language, Some(*b"und"));
}

#[test]
fn tracks_that_cannot_be_extracted_write_nothing() {
    let source = common::av_movie_with(common::aac_entry(), false);
    let cases = [
        (
            TrackChoice::Stream(0),
            Error::Unsupported {
                reason: "the stream is not an audio track",
            },
        ),
        (TrackChoice::Stream(2), Error::NoSuchTrack),
    ];
    for (choice, expected) in cases {
        let mut out = Vec::new();
        let result = extract_audio(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            choice,
            HeaderMetadata::Copy,
            &mut out,
        );
        assert_eq!(result, Err(ExtractError::Source(expected)), "{choice:?}");
        assert!(out.is_empty());
    }

    // A stream the allowlist drops cannot be extracted.
    let video_only = Allowlist::new(&[Codec::H264]);
    let mut out = Vec::new();
    let result = extract_audio(
        SliceSource::new(&source),
        &Limits::default(),
        &video_only,
        TrackChoice::Stream(1),
        HeaderMetadata::Copy,
        &mut out,
    );
    assert!(matches!(
        result,
        Err(ExtractError::Source(Error::CodecNotAllowed {
            track_id: 2,
            ..
        }))
    ));
    let result = extract_audio(
        SliceSource::new(&source),
        &Limits::default(),
        &video_only,
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    );
    // The allowlist dropped the only audio track: its codec is not allowed.
    assert!(matches!(
        result,
        Err(ExtractError::Source(Error::CodecNotAllowed {
            track_id: 2,
            ..
        }))
    ));
    assert!(out.is_empty());

    // Audio other than AAC is refused.
    for kind in [b"sowt", b"Opus"] {
        let source = common::av_movie(kind);
        let result = extract(&source, TrackChoice::FirstAudio);
        assert_eq!(
            result.map(|_| ()),
            Err(ExtractError::Source(Error::Unsupported {
                reason: "only AAC audio can be extracted"
            })),
            "{}",
            String::from_utf8_lossy(kind)
        );
    }
}

#[test]
fn table_limit_applies_to_the_output_tables() {
    // A constant sample size costs the parser no table bytes; the output
    // charges every size (4 bytes each, kept once two sizes differ), one run
    // (8) and three chunks (20 each for their `stsc` and `co64` entries).
    let source = aac_movie(100, 10, None, false);
    for (limit, ok) in [(468, true), (467, false)] {
        let limits = Limits {
            max_table_bytes: limit,
            ..Limits::default()
        };
        assert!(probe(SliceSource::new(&source), &limits, &Allowlist::default()).is_ok());
        let mut out = Vec::new();
        let result = extract_audio(
            SliceSource::new(&source),
            &limits,
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        );
        if ok {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(matches!(
                result,
                Err(ExtractError::Source(Error::LimitExceeded { .. }))
            ));
            assert!(out.is_empty());
        }
    }
}

#[test]
fn edit_lists_are_copied() {
    for edit in [
        None,
        Some((0, 1024, 2000)),
        Some((250, 0, 2133)),
        Some((7, 2048, 1)),
    ] {
        let source = aac_movie(100, 10, edit, false);
        let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        assert_round_trip(&source, 0, &output, &summary);
        let movie = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(movie.timescale, 1000);
        assert_eq!(movie.tracks[0].language, Some(*b"fra"));
        assert_eq!(movie.creation_time, 0x7c25_b080);
        // The movie lasts as long as the edits add up to, or as the media
        // without them (14496-12 8.6.6).
        assert_eq!(
            movie.mvhd_duration,
            match edit {
                Some((empty, _, segment)) => u64::from(empty) + u64::from(segment),
                None => 100u64 * 1024 * 1000 / 48_000,
            },
            "{edit:?}"
        );
        let expected = edit;
        match movie.tracks[0].edit_list {
            EditList::None => assert_eq!(expected, None),
            EditList::Simple {
                empty,
                media_time,
                segment,
            } => assert_eq!(
                Some((empty as u32, media_time as i32, segment as u32)),
                expected
            ),
            EditList::Multiple | EditList::Unsupported => panic!("not the simple model"),
        }
    }
}

/// [`aac_movie`] whose track carries `entries` as its edit list, each
/// `(segment duration in movie ticks, media time, rate)`. `moov` comes
/// last, so resizing it moves no sample.
fn aac_movie_with_edits(n: u32, size: u32, entries: &[(u64, i64, i32)]) -> Vec<u8> {
    aac_movie_with_edit_list(n, size, entries, false)
}

/// [`aac_movie_with_edits`], in version 1 entries (64-bit durations and
/// media times) when `wide`.
fn aac_movie_with_edit_list(n: u32, size: u32, entries: &[(u64, i64, i32)], wide: bool) -> Vec<u8> {
    let movie = aac_movie(n, size, None, false);
    let mut elst = u32s(&[entries.len() as u32]);
    for (duration, media_time, rate) in entries {
        if wide {
            elst.extend_from_slice(&duration.to_be_bytes());
            elst.extend_from_slice(&media_time.to_be_bytes());
        } else {
            elst.extend_from_slice(&u32s(&[*duration as u32, *media_time as i32 as u32]));
        }
        elst.extend_from_slice(&u32s(&[*rate as u32]));
    }
    let edts = bx(b"edts", &full(b"elst", u8::from(wide), 0, &elst));
    // Insert `edts` after `tkhd`, where the parser expects it, and grow the
    // `trak` and `moov` sizes by its length.
    let moov_at = movie.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let trak_at = movie.windows(4).position(|w| w == b"trak").unwrap() - 4;
    let mdia_at = movie.windows(4).position(|w| w == b"mdia").unwrap() - 4;
    let grow = |at: usize, out: &mut Vec<u8>| {
        let old = u32::from_be_bytes(out[at..at + 4].try_into().unwrap());
        let new = old + edts.len() as u32;
        out[at..at + 4].copy_from_slice(&new.to_be_bytes());
    };
    let mut out = movie[..mdia_at].to_vec();
    out.extend_from_slice(&edts);
    out.extend_from_slice(&movie[mdia_at..]);
    grow(trak_at, &mut out);
    grow(moov_at, &mut out);
    out
}

/// Several media edits are copied entry by entry
/// (`docs/design/edit-list-writers.md`, "M4A extraction", decision 1).
#[test]
fn several_edits_are_copied() {
    // 100 samples of 1,024 ticks at 48 kHz, movie timescale 1,000: two media
    // edits that skip 10,240 ticks of media, with an empty edit between
    // them. An empty edit presents nothing at any rate, so its rate of 0 is
    // inside the model and is copied as stored.
    let entries = [
        (1_000u64, 0i64, 0x10000i32),
        (500, -1, 0),
        (1_000, 58_368, 0x10000),
    ];
    for wide in [false, true] {
        let source = aac_movie_with_edit_list(100, 10, &entries, wide);
        let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
        assert_round_trip(&source, 0, &output, &summary);
        let movie = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(movie.timescale, 1000);
        assert_eq!(movie.tracks[0].edit_list, EditList::Multiple, "wide {wide}");
        let copied: Vec<(u64, i64, i32)> = movie.tracks[0]
            .edits
            .iter()
            .map(|e| (e.segment_duration, e.media_time, e.media_rate))
            .collect();
        assert_eq!(copied, entries, "wide {wide}");
        // The movie lasts as long as the entries add up to (14496-12 8.6.6).
        assert_eq!(movie.mvhd_duration, 2_500, "wide {wide}");
    }
}

/// The refusals of `docs/design/edit-list-writers.md`, "M4A extraction",
/// decision 2: each writes nothing.
#[test]
fn several_edits_outside_the_model_are_refused() {
    // Windows that go backwards, a media time below -1 and a media edit of
    // duration 0 are all outside the model probe applies
    // (docs/design/edit-lists.md, decision 1).
    let unit = 0x10000i32;
    let cases = [
        vec![(1_000u64, 48_000i64, unit), (1_000, 0, unit)],
        vec![(1_000, 0, unit), (1_000, -1024, unit)],
        vec![(1_000, 0, unit), (0, 58_368, unit), (1_000, 96_000, unit)],
        vec![(1_000, 0, unit), (1_000, 58_368, 0x20000)],
    ];
    for entries in &cases {
        let source = aac_movie_with_edits(100, 10, entries);
        let mut out = Vec::new();
        let result = extract_audio(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        );
        assert_eq!(
            result,
            Err(ExtractError::Source(Error::Unsupported {
                reason: "edit list outside the supported model"
            })),
            "{entries:?}"
        );
        assert!(out.is_empty());
    }
    // The same shape in order is extracted, so the refusals above are the
    // list's doing and not the writer's.
    let ordered = aac_movie_with_edits(
        100,
        10,
        &[(1_000, 0, unit), (500, -1, unit), (1_000, 58_368, unit)],
    );
    assert!(extract(&ordered, TrackChoice::FirstAudio).is_ok());
}

#[test]
fn quicktime_sound_entries_become_version_0() {
    let source = aac_movie(10, 10, None, true);
    let (summary, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_round_trip(&source, 0, &output, &summary);
    let at = output.windows(4).position(|w| w == b"mp4a").unwrap();
    // Version field of the sound sample entry (14496-12 12.2.3).
    assert_eq!(&output[at + 12..at + 14], &[0, 0]);
}

#[test]
fn chunks_hold_about_one_second() {
    // 100 samples of 1024 ticks at 48 kHz: chunks close after 47 samples.
    let source = aac_movie(100, 10, None, false);
    let (_, output) = extract(&source, TrackChoice::FirstAudio).unwrap();
    let at = output.windows(4).position(|w| w == b"stsc").unwrap();
    let entries: Vec<u32> = output[at + 8..at + 8 + 4 + 24]
        .chunks(4)
        .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(entries, [2, 1, 47, 1, 3, 6, 1]);
    let at = output.windows(4).position(|w| w == b"stco").unwrap();
    assert_eq!(&output[at + 8..at + 12], &3u32.to_be_bytes());
}

struct FailingWriter {
    left: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let n = buf.len().min(self.left);
        self.left -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_errors_are_reported() {
    let source = common::av_movie_with(common::aac_entry(), false);
    for left in [0, 30, 500] {
        let result = extract_audio(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            FailingWriter { left },
        );
        assert_eq!(result, Err(ExtractError::Write(io::ErrorKind::BrokenPipe)));
    }
}

/// A source whose sample bytes disappear after `reads` reads.
struct Shrinking<'a> {
    data: &'a [u8],
    reads: u32,
}

impl Source for Shrinking<'_> {
    fn len(&mut self) -> Result<u64, Error> {
        Ok(self.data.len() as u64)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if self.reads == 0 {
            return Err(Error::Io(io::ErrorKind::UnexpectedEof));
        }
        self.reads -= 1;
        SliceSource::new(self.data).read_exact_at(offset, buf)
    }
}

#[test]
fn read_errors_while_copying_are_reported() {
    let source = aac_movie(20, 100_000, None, false);
    // Count the reads of a successful run, then fail on each one in turn.
    let mut total = 0;
    while extract_audio(
        Shrinking {
            data: &source,
            reads: total,
        },
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        io::sink(),
    )
    .is_err()
    {
        total += 1;
        assert!(total < 10_000);
    }
    for reads in 0..total {
        let result = extract_audio(
            Shrinking {
                data: &source,
                reads,
            },
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            io::sink(),
        );
        assert_eq!(
            result,
            Err(ExtractError::Source(Error::Io(
                io::ErrorKind::UnexpectedEof
            ))),
            "{reads}"
        );
    }
}

/// Every truncation of a valid input fails cleanly or writes a valid output.
#[test]
fn truncated_inputs_are_safe() {
    let source = common::av_movie_with(common::aac_entry(), false);
    for len in 0..source.len() {
        let mut out = Vec::new();
        if extract_audio(
            SliceSource::new(&source[..len]),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        )
        .is_ok()
        {
            probe(
                SliceSource::new(&out),
                &Limits::default(),
                &Allowlist::default(),
            )
            .unwrap();
        }
    }
}

/// The fuzz property on deterministic mutations: every
/// input fails cleanly or gives an output the parser accepts, with the
/// reported samples.
fn assert_mutations_are_safe(source: &[u8], rounds: u32, seed: u64) {
    let mut state = seed | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let limits = Limits {
        max_sample_work: 1 << 20,
        max_table_bytes: 1 << 20,
        ..Limits::default()
    };
    for _ in 0..rounds {
        let mut input = source.to_vec();
        for _ in 0..1 + next() % 4 {
            let at = (next() % input.len() as u64) as usize;
            input[at] = next() as u8;
        }
        let mut out = Vec::new();
        let Ok(summary) = extract_audio(
            SliceSource::new(&input),
            &limits,
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut out,
        ) else {
            continue;
        };
        assert_eq!(summary.bytes_written, out.len() as u64);
        let movie = probe(
            SliceSource::new(&out),
            &Limits::default(),
            &Allowlist::default(),
        )
        .expect("output parses");
        let count = packets(&movie, &movie.tracks[0], &out).len();
        assert_eq!(count, summary.samples as usize);
    }
}

#[test]
fn mutated_inputs_are_safe() {
    assert_mutations_are_safe(
        &aac_movie(30, 10, Some((5, 1024, 500)), false),
        3000,
        0x2545_f491,
    );
    assert_mutations_are_safe(
        &common::av_movie_with(common::aac_entry(), false),
        3000,
        0x9e37_79b9,
    );
}

/// A JSON string literal (RFC 8259 section 7).
fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The round trip on the generated fixtures (`COREAV_FIXTURES`): every
/// AAC track of every MP4, MOV and M4A fixture is extracted and round-trips.
/// With `COREAV_EXTRACT_OUT`, the outputs and a `manifest.json` listing them
/// are written there for the black-box oracles (`scripts/extract_check.py`).
#[test]
#[ignore = "needs COREAV_FIXTURES"]
fn fixtures_round_trip() {
    let dir = std::env::var("COREAV_FIXTURES").expect("COREAV_FIXTURES");
    let out_dir = std::env::var("COREAV_EXTRACT_OUT").ok();
    if let Some(out_dir) = &out_dir {
        std::fs::create_dir_all(out_dir).unwrap();
    }
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("mp4" | "mov" | "m4a")
            )
        })
        .collect();
    entries.sort();
    let mut manifest = Vec::new();
    for path in &entries {
        let source = std::fs::read(path).unwrap();
        let Ok(movie) = probe(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
        ) else {
            continue;
        };
        for track in movie
            .tracks
            .iter()
            .filter(|t| t.description.codec == Codec::Aac)
        {
            let name = path.file_name().unwrap().to_string_lossy();
            let (summary, output) = extract(&source, TrackChoice::Stream(track.stream_index))
                .unwrap_or_else(|e| panic!("{name} stream {}: {e}", track.stream_index));
            assert_round_trip(&source, track.stream_index, &output, &summary);
            if let Some(out_dir) = &out_dir {
                let stem = path.file_stem().unwrap().to_string_lossy();
                let output_path =
                    Path::new(out_dir).join(format!("{stem}.{}.m4a", track.stream_index));
                std::fs::write(&output_path, &output).unwrap();
                manifest.push(format!(
                    "{{\"source\": {}, \"stream_index\": {}, \"output\": {}}}",
                    json_string(&path.display().to_string()),
                    track.stream_index,
                    json_string(&output_path.display().to_string())
                ));
            }
            eprintln!(
                "{name} stream {}: {} samples",
                track.stream_index, summary.samples
            );
        }
    }
    assert!(!manifest.is_empty() || out_dir.is_none(), "no AAC fixtures");
    if let Some(out_dir) = &out_dir {
        std::fs::write(
            Path::new(out_dir).join("manifest.json"),
            format!("[\n{}\n]\n", manifest.join(",\n")),
        )
        .unwrap();
    }
}

/// A source that counts the reads that reach it.
struct Counting<'a> {
    data: &'a [u8],
    reads: u32,
}

impl Source for Counting<'_> {
    fn len(&mut self) -> Result<u64, Error> {
        Ok(self.data.len() as u64)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.reads += 1;
        SliceSource::new(self.data).read_exact_at(offset, buf)
    }
}

#[test]
fn samples_are_copied_through_a_read_window() {
    // 1,000 samples of 30 bytes (30 KB, inside one 64 KiB window): without
    // the window an unbuffered source sees one read per sample.
    let source = aac_movie(1000, 30, None, false);
    let mut counting = Counting {
        data: &source,
        reads: 0,
    };
    let mut out = Vec::new();
    let summary = extract_audio(
        &mut counting,
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    )
    .unwrap();
    assert!(counting.reads < 50, "{} reads", counting.reads);
    assert_round_trip(&source, 0, &out, &summary);
    // Samples larger than the window are copied through it in pieces.
    let source = aac_movie(3, 70_000, None, false);
    let (summary, out) = extract(&source, TrackChoice::FirstAudio).unwrap();
    assert_round_trip(&source, 0, &out, &summary);
}

/// A source whose reads that lie wholly inside `[from, to)` fail, as a
/// failing disk or network would.
struct FailsInside<'a> {
    data: &'a [u8],
    from: u64,
    to: u64,
}

impl Source for FailsInside<'_> {
    fn len(&mut self) -> Result<u64, Error> {
        Ok(self.data.len() as u64)
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if offset >= self.from && offset + buf.len() as u64 <= self.to {
            return Err(Error::Io(io::ErrorKind::Other));
        }
        SliceSource::new(self.data).read_exact_at(offset, buf)
    }
}

#[test]
fn a_failed_read_of_the_gapless_item_is_an_error() {
    let source = with_moov_children(
        &aac_movie(100, 10, None, false),
        &smpb_udta(" 00000000 00000840 00000120 00000000000186A0 00000000"),
    );
    let udta = source.windows(4).position(|w| w == b"udta").unwrap() as u64 - 4;
    let size = u64::from(u32::from_be_bytes(
        source[udta as usize..udta as usize + 4].try_into().unwrap(),
    ));
    // Probe reads the whole movie box at once; only the item's own reads,
    // inside the `udta` payload, fail.
    let failing = || FailsInside {
        data: &source,
        from: udta + 8,
        to: udta + size,
    };
    let movie = probe(failing(), &Limits::default(), &Allowlist::default()).unwrap();
    assert_eq!(
        movie.itunes_gapless(failing()),
        Err(Error::Io(io::ErrorKind::Other))
    );
    assert!(
        movie
            .itunes_gapless(SliceSource::new(&source))
            .unwrap()
            .is_some()
    );
    // Before, the failure read as "no item" and the output silently lost
    // its edit list; now the extraction fails.
    let mut out = Vec::new();
    let result = extract_audio(
        failing(),
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        &mut out,
    );
    assert_eq!(
        result,
        Err(ExtractError::Source(Error::Io(io::ErrorKind::Other)))
    );
    // A malformed item is still no item, never an error.
    let malformed = with_moov_children(
        &aac_movie(100, 10, None, false),
        &smpb_udta(" 00000000 zz 00000120 00000000000186A0 00000000"),
    );
    let movie = probe(
        SliceSource::new(&malformed),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(movie.itunes_gapless(SliceSource::new(&malformed)), Ok(None));
    // An item past the fourth box is not looked for.
    for (boxes, found) in [(3, true), (4, false)] {
        let item = smpb_udta(" 00000000 00000840 00000120 00000000000186A0 00000000");
        let children = [bx(b"udta", &[]).repeat(boxes), item].concat();
        let source = with_moov_children(&aac_movie(100, 10, None, false), &children);
        let (limits, allowlist) = (Limits::default(), Allowlist::default());
        let movie = probe(SliceSource::new(&source), &limits, &allowlist).unwrap();
        let item = movie.itunes_gapless(SliceSource::new(&source)).unwrap();
        assert_eq!(item.is_some(), found);
    }
}

/// A source that records the advice it gets.
struct Advised<'a> {
    data: SliceSource<'a>,
    advice: Vec<(u64, u64)>,
}

impl coreav_isobmff::Source for Advised<'_> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        self.data.len()
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
        self.data.read_exact_at(offset, buf)
    }

    fn will_read(&mut self, offset: u64, len: u64) {
        self.advice.push((offset, len));
    }
}

#[test]
fn the_copy_pass_advises_where_it_starts_and_how_much_it_copies() {
    let source = common::av_movie_with(common::aac_entry(), false);
    let mut advised = Advised {
        data: SliceSource::new(&source),
        advice: Vec::new(),
    };
    let summary = extract_audio(
        &mut advised,
        &Limits::default(),
        &Allowlist::default(),
        TrackChoice::FirstAudio,
        HeaderMetadata::Copy,
        io::sink(),
    )
    .unwrap();
    let movie = probe(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    let track = &movie.tracks[summary.stream_index];
    let all = packets(&movie, track, &source);
    let end = all
        .iter()
        .map(|p| p.offset + u64::from(p.size))
        .max()
        .unwrap();
    assert_eq!(advised.advice, vec![(all[0].offset, end - all[0].offset)]);
}

/// What a remote source that can skip bytes sees: its reads and its
/// advice, in order.
#[derive(Debug, PartialEq)]
enum Seen {
    Read(u64, u64),
    Regions(Vec<(u64, u64)>),
    Extent(u64, u64),
}

struct Skipping<'a> {
    data: SliceSource<'a>,
    seen: Vec<Seen>,
}

impl coreav_isobmff::Source for Skipping<'_> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        self.data.len()
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
        self.seen.push(Seen::Read(offset, buf.len() as u64));
        self.data.read_exact_at(offset, buf)
    }

    fn will_read(&mut self, offset: u64, len: u64) {
        self.seen.push(Seen::Extent(offset, len));
    }

    fn will_read_regions(&mut self, regions: &[(u64, u64)]) {
        self.seen.push(Seen::Regions(regions.to_vec()));
    }

    fn wants_regions(&mut self) -> bool {
        true
    }
}

/// An AAC track of `chunks` chunks of `per_chunk` samples of `size` bytes,
/// each chunk followed by `gap` bytes of other data, the movie box last.
fn interleaved_aac(chunks: u32, per_chunk: u32, size: u32, gap: u32) -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    let base = (ftyp.len() + 8) as u32;
    for c in 0..chunks {
        offsets.push(base + data.len() as u32);
        data.extend((0..per_chunk * size).map(|i| (i % 251) as u8 ^ c as u8));
        data.extend(std::iter::repeat_n(0xEE, gap as usize));
    }
    let moov = aac_moov_chunks(chunks * per_chunk, size, None, false, per_chunk, &offsets);
    cat(&[ftyp, bx(b"mdat", &data), moov])
}

#[test]
fn a_source_that_skips_bytes_is_told_exactly_what_the_copy_pass_reads() {
    // (chunks, samples per chunk, sample size, gap): gaps larger and
    // smaller than the 64 KiB window, none, and samples larger than it.
    for (chunks, per_chunk, size, gap) in [
        (12, 40, 300, 200_000),
        (12, 40, 300, 30_000),
        (6, 10, 500, 0),
        (5, 2, 70_000, 100_000),
        (40, 3, 700, 1_000_000),
    ] {
        let file = interleaved_aac(chunks, per_chunk, size, gap);
        let mut expected = Vec::new();
        extract_audio(
            SliceSource::new(&file),
            &Limits::default(),
            &Allowlist::default(),
            TrackChoice::FirstAudio,
            HeaderMetadata::Copy,
            &mut expected,
        )
        .unwrap();
        for buffered in [false, true] {
            let mut skipping = Skipping {
                data: SliceSource::new(&file),
                seen: Vec::new(),
            };
            let mut out = Vec::new();
            if buffered {
                extract_audio(
                    coreav_isobmff::BufferedSource::new(&mut skipping),
                    &Limits::default(),
                    &Allowlist::default(),
                    TrackChoice::FirstAudio,
                    HeaderMetadata::Copy,
                    &mut out,
                )
            } else {
                extract_audio(
                    &mut skipping,
                    &Limits::default(),
                    &Allowlist::default(),
                    TrackChoice::FirstAudio,
                    HeaderMetadata::Copy,
                    &mut out,
                )
            }
            .unwrap();
            assert_eq!(out, expected, "{chunks} x {per_chunk} x {size}, gap {gap}");
            // Region advice, the pass's reads, then the end of the advice;
            // never the extent.
            let start = skipping
                .seen
                .iter()
                .position(|s| matches!(s, Seen::Regions(r) if !r.is_empty()))
                .unwrap();
            let Seen::Regions(regions) = &skipping.seen[start] else {
                unreachable!()
            };
            assert_eq!(skipping.seen.last(), Some(&Seen::Regions(vec![])));
            assert!(!skipping.seen.iter().any(|s| matches!(s, Seen::Extent(..))));
            let reads: Vec<(u64, u64)> = skipping.seen[start + 1..skipping.seen.len() - 1]
                .iter()
                .map(|s| match s {
                    Seen::Read(offset, len) => (*offset, *len),
                    other => panic!("{other:?} during the pass"),
                })
                .collect();
            // The reads cover exactly the regions: each read inside one,
            // every region byte read.
            let mut union: Vec<(u64, u64)> = Vec::new();
            for &(offset, len) in &reads {
                assert!(
                    regions
                        .iter()
                        .any(|&(o, l)| offset >= o && offset + len <= o + l),
                    "read {offset}+{len} outside {regions:?}"
                );
                match union.last_mut() {
                    Some(last) if offset <= last.0 + last.1 => {
                        last.1 = (offset + len).max(last.0 + last.1) - last.0;
                    }
                    _ => union.push((offset, len)),
                }
            }
            assert_eq!(&union, regions, "gap {gap}, buffered {buffered}");
            // Regions in increasing order, apart from each other.
            assert!(regions.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0));
            let advised: u64 = regions.iter().map(|r| r.1).sum();
            if gap >= 100_000 {
                assert_eq!(regions.len() as u32, chunks, "one region per chunk");
                // The samples, and at most one window past each chunk.
                let audio = u64::from(chunks * per_chunk * size);
                assert!(advised <= audio + u64::from(chunks) * (64 << 10));
            }
            if gap == 0 {
                assert_eq!(regions.len(), 1);
            }
        }
    }
}
