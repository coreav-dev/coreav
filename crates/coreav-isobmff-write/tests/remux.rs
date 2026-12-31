//! Full-file remux round trips (`docs/design/remux.md`): every output is
//! probed by `coreav-isobmff`; each kept stream's samples, times and edit
//! list must equal the source's, the movie box must come first, and every
//! box left out must be reported.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;

use coreav_isobmff::{
    Allowlist, Budget, Codec, EditList, Error, FourCc, LimitKind, Limits, Movie, Packet,
    SliceSource, Source, TrackKind, probe,
};
use coreav_isobmff_write::{
    BoxDropReason, Chapter, Chapters, Cleared, ClearedField, ExtractError, Keep, Metadata,
    MetadataKind, OnUnsupported, RemuxOptions, RemuxSummary, StreamTimecode, Timecode,
    TrackDropReason, remux_mp4, sanitize_mp4,
};
use std::io::{self, Write};
use std::path::Path;

use common::{bx, cat, full, u32s};

// ------------------------------------------------------------- builders

#[derive(Clone, Copy)]
struct S {
    size: u32,
    duration: u32,
    offset: i32,
    sync: bool,
}

#[derive(Clone)]
enum Kind {
    /// H.264 with this sample entry type.
    Video([u8; 4]),
    /// AAC; QuickTime version 1 sound entry with the `esds` in `wave` and a
    /// `chan` box when `quicktime`.
    Aac { quicktime: bool },
    /// Little-endian 16-bit PCM (`sowt`).
    Pcm,
    /// An audio sample entry of this type holding this configuration box.
    Sound([u8; 4], Vec<u8>),
    /// QuickTime timecode.
    Timecode,
}

#[derive(Clone)]
struct T {
    kind: Kind,
    timescale: u32,
    samples: Vec<S>,
    /// `(duration in movie ticks, media time, rate)`.
    edits: Vec<(u32, i32, u32)>,
    /// The media header's language field as stored.
    language: u16,
    /// Boxes appended to the `trak`, `stbl` and the sample entry.
    trak_extra: Vec<Vec<u8>>,
    stbl_extra: Vec<Vec<u8>>,
    entry_extra: Vec<Vec<u8>>,
    /// Track header flags, layer and alternate group.
    flags: u32,
    alternate_group: u16,
    /// A version 1 track header.
    tkhd_v1: bool,
    /// `hdlr` after `minf` in `mdia`.
    hdlr_last: bool,
    /// Boxes appended inside QuickTime's `wave`.
    wave_extra: Vec<Vec<u8>>,
    /// The visual entry's depth.
    depth: u16,
}

struct F {
    major: [u8; 4],
    tracks: Vec<T>,
    /// Boxes after `ftyp`, and at the end of `moov`.
    top_extra: Vec<Vec<u8>>,
    moov_extra: Vec<Vec<u8>>,
    mdat_first: bool,
}

const UND: u16 = 0x55c4;

fn video(frames: usize, gop: usize) -> T {
    let samples = (0..frames)
        .map(|n| {
            let in_gop = n % gop;
            S {
                size: 40 + (n as u32 % 13),
                duration: 512,
                offset: match in_gop {
                    0 => 1024,
                    k if k % 3 == 1 => 2048,
                    _ => 512,
                },
                sync: in_gop == 0,
            }
        })
        .collect();
    T {
        kind: Kind::Video(*b"avc1"),
        timescale: 12_800,
        samples,
        edits: vec![((frames as u32) * 40, 1024, 0x10000)],
        language: UND,
        trak_extra: Vec::new(),
        stbl_extra: Vec::new(),
        entry_extra: vec![bx(b"pasp", &u32s(&[1, 1])), bx(b"fiel", &[1, 0])],
        flags: 3,
        alternate_group: 0,
        tkhd_v1: false,
        hdlr_last: false,
        wave_extra: Vec::new(),
        depth: 0x18,
    }
}

fn aac(frames: usize, quicktime: bool) -> T {
    T {
        kind: Kind::Aac { quicktime },
        timescale: 48_000,
        samples: (0..frames)
            .map(|n| S {
                size: 20 + (n as u32 % 5),
                duration: 1024,
                offset: 0,
                sync: true,
            })
            .collect(),
        edits: vec![(1000 * frames as u32 * 1024 / 48_000 - 44, 2112, 0x10000)],
        language: UND,
        trak_extra: Vec::new(),
        stbl_extra: Vec::new(),
        entry_extra: Vec::new(),
        flags: 3,
        alternate_group: 1,
        tkhd_v1: false,
        hdlr_last: false,
        wave_extra: Vec::new(),
        depth: 0x18,
    }
}

fn other(kind: Kind, n: usize) -> T {
    let (timescale, duration, size) = match kind {
        Kind::Pcm => (48_000, 1024, 4096),
        _ => (25, 100, 4),
    };
    T {
        kind,
        timescale,
        samples: (0..n)
            .map(|_| S {
                size,
                duration,
                offset: 0,
                sync: true,
            })
            .collect(),
        edits: Vec::new(),
        language: UND,
        trak_extra: Vec::new(),
        stbl_extra: Vec::new(),
        entry_extra: Vec::new(),
        flags: 3,
        alternate_group: 0,
        tkhd_v1: false,
        hdlr_last: false,
        wave_extra: Vec::new(),
        depth: 0x18,
    }
}

fn file(tracks: Vec<T>) -> F {
    F {
        major: *b"isom",
        tracks,
        top_extra: Vec::new(),
        moov_extra: Vec::new(),
        mdat_first: true,
    }
}

fn esds() -> Vec<u8> {
    full(
        b"esds",
        0,
        0,
        &[
            3, 25, 0, 1, 0, 4, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0xfa, 0, 0, 0, 0xfa, 0, 5, 2, 0x11,
            0x90, 6, 1, 2,
        ],
    )
}

fn sample_entry(t: &T) -> Vec<u8> {
    let sound = |kind: &[u8; 4], version: u16, extra: &[Vec<u8>]| {
        let mut body = vec![0u8; 6];
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(&version.to_be_bytes());
        body.extend_from_slice(&[0u8; 6]);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&16u16.to_be_bytes());
        body.extend_from_slice(&[0u8; 4]);
        body.extend_from_slice(&(t.timescale << 16).to_be_bytes());
        if version == 1 {
            body.extend_from_slice(&u32s(&[1024, 0, 0, 2]));
        }
        for e in extra {
            body.extend_from_slice(e);
        }
        for e in &t.entry_extra {
            body.extend_from_slice(e);
        }
        bx(kind, &body)
    };
    match &t.kind {
        Kind::Video(kind) => {
            let mut body = vec![0u8; 6];
            body.extend_from_slice(&1u16.to_be_bytes());
            // QuickTime version, revision and vendor.
            body.extend_from_slice(&[0, 0, 0, 0, b'a', b'p', b'p', b'l']);
            body.extend_from_slice(&[0u8; 8]);
            body.extend_from_slice(&320u16.to_be_bytes());
            body.extend_from_slice(&240u16.to_be_bytes());
            body.extend_from_slice(&[0u8; 14]);
            // A compressor name.
            let mut name = [0u8; 32];
            name[0] = 5;
            name[1..6].copy_from_slice(b"H.264");
            body.extend_from_slice(&name);
            body.extend_from_slice(&t.depth.to_be_bytes());
            body.extend_from_slice(&[0xff, 0xff]);
            body.extend_from_slice(&bx(b"avcC", &[1, 100, 0, 30, 0xff, 0xe0, 0]));
            for e in &t.entry_extra {
                body.extend_from_slice(e);
            }
            bx(kind, &body)
        }
        Kind::Aac { quicktime: false } => sound(b"mp4a", 0, &[esds()]),
        Kind::Aac { quicktime: true } => {
            let mut frma = b"mp4a".to_vec();
            frma.splice(0..0, [0, 0, 0, 12, b'f', b'r', b'm', b'a']);
            let wave = bx(
                b"wave",
                &cat(&[vec![frma, esds()], t.wave_extra.clone(), vec![vec![0; 8]]].concat()),
            );
            let chan = full(b"chan", 0, 0, &u32s(&[0x0065_0002, 0, 0]));
            sound(b"mp4a", 1, &[wave, chan])
        }
        Kind::Pcm => sound(b"sowt", 0, &[]),
        Kind::Sound(kind, config) => sound(kind, 0, std::slice::from_ref(config)),
        Kind::Timecode => bx(b"tmcd", &[0u8; 26]),
    }
}

fn handler(t: &T) -> &'static [u8; 4] {
    match t.kind {
        Kind::Video(_) => b"vide",
        Kind::Aac { .. } | Kind::Pcm | Kind::Sound(..) => b"soun",
        Kind::Timecode => b"tmcd",
    }
}

fn trak(t: &T, id: u32, chunk_offset: u32) -> Vec<u8> {
    let n = t.samples.len() as u32;
    let media: u32 = t.samples.iter().map(|s| s.duration).sum();
    let mut tkhd = if t.tkhd_v1 {
        let mut v1 = vec![
            0, 0, 0, 0, 0x7c, 0x25, 0xb0, 0x80, 0, 0, 0, 0, 0x7c, 0x25, 0xb0, 0x80,
        ];
        v1.extend_from_slice(&u32s(&[id, 0, 0, 0]));
        v1
    } else {
        u32s(&[0x7c25_b080, 0x7c25_b080, id, 0, 0])
    };
    tkhd.extend_from_slice(&[0u8; 8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&t.alternate_group.to_be_bytes());
    tkhd.extend_from_slice(&[1, 0, 0, 0]);
    tkhd.extend_from_slice(&u32s(&[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]));
    let video = matches!(t.kind, Kind::Video(_));
    tkhd.extend_from_slice(&u32s(if video {
        &[320 << 16, 240 << 16]
    } else {
        &[0, 0]
    }));
    let mut mdhd = u32s(&[0x7c25_b081, 0x7c25_b081, t.timescale, media]);
    mdhd.extend_from_slice(&t.language.to_be_bytes());
    mdhd.extend_from_slice(&[0, 0]);
    let mut hdlr = u32s(&[0]);
    hdlr.extend_from_slice(handler(t));
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut stsd = u32s(&[1]);
    stsd.extend_from_slice(&sample_entry(t));
    let mut stts = Vec::new();
    for s in &t.samples {
        stts.extend_from_slice(&u32s(&[1, s.duration]));
    }
    let mut stsz = u32s(&[0, n]);
    for s in &t.samples {
        stsz.extend_from_slice(&s.size.to_be_bytes());
    }
    let mut stbl = vec![
        full(b"stsd", 0, 0, &stsd),
        full(b"stts", 0, 0, &[u32s(&[n]), stts].concat()),
    ];
    if t.samples.iter().any(|s| s.offset != 0) {
        let mut ctts = u32s(&[n]);
        for s in &t.samples {
            ctts.extend_from_slice(&u32s(&[1, s.offset as u32]));
        }
        let version = u8::from(t.samples.iter().any(|s| s.offset < 0));
        stbl.push(full(b"ctts", version, 0, &ctts));
    }
    stbl.push(full(b"stsc", 0, 0, &u32s(&[1, 1, n, 1])));
    stbl.push(full(b"stsz", 0, 0, &stsz));
    stbl.push(full(b"stco", 0, 0, &u32s(&[1, chunk_offset])));
    if t.samples.iter().any(|s| !s.sync) {
        let sync: Vec<u32> = (1..=n)
            .filter(|i| t.samples[*i as usize - 1].sync)
            .collect();
        stbl.push(full(
            b"stss",
            0,
            0,
            &[u32s(&[sync.len() as u32]), u32s(&sync)].concat(),
        ));
    }
    stbl.extend(t.stbl_extra.iter().cloned());
    let dref = full(
        b"dref",
        0,
        0,
        &[u32s(&[1]), full(b"url ", 0, 1, &[])].concat(),
    );
    let media_header = match t.kind {
        Kind::Video(_) => full(b"vmhd", 0, 1, &[0; 8]),
        Kind::Aac { .. } | Kind::Pcm | Kind::Sound(..) => full(b"smhd", 0, 0, &[0; 4]),
        Kind::Timecode => full(b"nmhd", 0, 0, &[]),
    };
    let minf = bx(
        b"minf",
        &cat(&[
            media_header,
            bx(b"dinf", &dref),
            bx(b"stbl", &stbl.concat()),
        ]),
    );
    let mdia = if t.hdlr_last {
        bx(
            b"mdia",
            &cat(&[full(b"mdhd", 0, 0, &mdhd), minf, full(b"hdlr", 0, 0, &hdlr)]),
        )
    } else {
        bx(
            b"mdia",
            &cat(&[full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf]),
        )
    };
    let mut parts = vec![full(b"tkhd", u8::from(t.tkhd_v1), t.flags, &tkhd)];
    if !t.edits.is_empty() {
        let mut elst = u32s(&[t.edits.len() as u32]);
        for (duration, time, rate) in &t.edits {
            elst.extend_from_slice(&u32s(&[*duration, *time as u32, *rate]));
        }
        parts.push(bx(b"edts", &full(b"elst", 0, 0, &elst)));
    }
    parts.push(mdia);
    parts.extend(t.trak_extra.iter().cloned());
    bx(b"trak", &parts.concat())
}

/// The file: `ftyp`, the extra top-level boxes, then `mdat` and `moov` in
/// the order asked, each track's samples in one chunk.
fn build(f: &F) -> Vec<u8> {
    let mut brands = f.major.to_vec();
    brands.extend_from_slice(&[0, 0, 2, 0]);
    brands.extend_from_slice(&f.major);
    let head = cat(&[vec![bx(b"ftyp", &brands)], f.top_extra.clone()].concat());
    let moov = |offsets: &[u32]| -> Vec<u8> {
        let mut mvhd = u32s(&[0x7c25_b07f, 0x7c25_b07f, 1000, 10_000]);
        mvhd.extend_from_slice(&[0u8; 80]);
        let mut body = full(b"mvhd", 0, 0, &mvhd);
        for (i, t) in f.tracks.iter().enumerate() {
            body.extend_from_slice(&trak(t, i as u32 + 1, offsets[i]));
        }
        for extra in &f.moov_extra {
            body.extend_from_slice(extra);
        }
        bx(b"moov", &body)
    };
    let moov_len = moov(&vec![0; f.tracks.len()]).len() as u32;
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    let mut at = head.len() as u32 + 8 + if f.mdat_first { 0 } else { moov_len };
    for (i, t) in f.tracks.iter().enumerate() {
        offsets.push(at);
        for (n, s) in t.samples.iter().enumerate() {
            data.extend((0..s.size).map(|b| (b as usize + n * 7 + i * 101) as u8));
            at += s.size;
        }
    }
    let mdat = bx(b"mdat", &data);
    let moov = moov(&offsets);
    if f.mdat_first {
        cat(&[head, mdat, moov])
    } else {
        cat(&[head, moov, mdat])
    }
}

// ------------------------------------------------------------- checks

fn remux(source: &[u8], options: &RemuxOptions) -> Result<(RemuxSummary, Vec<u8>), ExtractError> {
    let mut out = Vec::new();
    let summary = remux_mp4(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        options,
        &mut out,
    )?;
    assert_eq!(summary.bytes_written, out.len() as u64);
    Ok((summary, out))
}

fn packets(data: &[u8], movie: &Movie, index: usize) -> Vec<Packet> {
    let limits = Limits::default();
    let mut budget = Budget::new(&limits);
    movie
        .packets(index, SliceSource::new(data), &limits, &mut budget)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn bytes(data: &[u8], packet: &Packet) -> Vec<u8> {
    let mut buf = vec![0; packet.size as usize];
    SliceSource::new(data)
        .read_exact_at(packet.offset, &mut buf)
        .unwrap();
    buf
}

/// Top-level box types, in order.
fn top_level(data: &[u8]) -> Vec<[u8; 4]> {
    let mut at = 0;
    let mut kinds = Vec::new();
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let size = if size == 1 {
            u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize
        } else {
            size
        };
        kinds.push(data[at + 4..at + 8].try_into().unwrap());
        at += size;
    }
    kinds
}

/// The output has the movie box first, and each kept stream's samples,
/// times, edit list, language and codec configuration equal the source's.
fn assert_round_trip(source: &[u8], output: &[u8], summary: &RemuxSummary) {
    assert_copied(source, output, summary, None);
}

/// [`assert_round_trip`] for an output sanitized keeping `keep`: the
/// matrix, language and creation times follow `keep`.
/// An HEVC configuration (ISO/IEC 14496-15 8.3.3.1) with only its VPS, SPS
/// and PPS arrays.
fn hevc_parameter_sets(config: &[u8]) -> Vec<u8> {
    let mut out = config[..22].to_vec();
    let mut arrays = Vec::new();
    let mut at = 23;
    for _ in 0..config[22] {
        let start = at;
        let nal_type = config[at] & 0x3f;
        let count = u16::from_be_bytes([config[at + 1], config[at + 2]]);
        at += 3;
        for _ in 0..count {
            at += 2 + usize::from(u16::from_be_bytes([config[at], config[at + 1]]));
        }
        if (32..=34).contains(&nal_type) {
            arrays.push(&config[start..at]);
        }
    }
    out.push(arrays.len() as u8);
    out.extend(arrays.concat());
    out
}

/// An H.264 configuration (ISO/IEC 14496-15 5.3.3.1.2) cut after its PPS
/// array when its profile carries no chroma format and bit depth fields.
fn avc_without_extras(config: &mut Vec<u8>) {
    if matches!(config[1], 100 | 110 | 122 | 144) {
        return;
    }
    let mut at = 6;
    for mask in [0x1f, 0xff] {
        let count = config[at - 1] & mask;
        for _ in 0..count {
            at += 2 + usize::from(u16::from_be_bytes([config[at], config[at + 1]]));
        }
        at += 1;
    }
    config.truncate(at - 1);
}

fn assert_copied(source: &[u8], output: &[u8], summary: &RemuxSummary, keep: Option<Keep>) {
    assert_eq!(top_level(output), [*b"ftyp", *b"moov", *b"mdat"]);
    let limits = Limits::default();
    let src = probe(SliceSource::new(source), &limits, &Allowlist::default()).unwrap();
    let out = probe(SliceSource::new(output), &limits, &Allowlist::default()).unwrap();
    assert_eq!(out.tracks.len(), summary.tracks.len());
    assert!(!out.fragmented);
    if src.has_fragments() {
        // A common multiple of the movie and media timescales.
        assert_eq!(out.timescale % src.timescale, 0);
    } else {
        assert_eq!(out.timescale, src.timescale);
    }
    for (i, kept) in summary.tracks.iter().enumerate() {
        let s = src
            .tracks
            .iter()
            .find(|t| t.stream_index == kept.stream_index)
            .unwrap();
        let o = &out.tracks[i];
        assert_eq!(o.track_id, kept.track_id);
        assert_eq!(kept.track_id, i as u32 + 1);
        assert_eq!(kept.source_track_id, s.track_id);
        assert_eq!(o.kind, s.kind);
        assert_eq!(o.timescale, s.timescale);
        assert_eq!(o.description.codec, s.description.codec);
        let mut config = s.description.codec_config.clone();
        let mut entry_boxes = s.description.entry_boxes.clone();
        if keep.is_some() {
            // Sanitized: an HEVC configuration keeps only its parameter
            // sets, an H.264 one nothing past the fields of its profile, a
            // `colr` only coded colour parameters.
            if let Some(c) = config.as_mut().filter(|c| &c.kind.0 == b"hvcC") {
                c.data = hevc_parameter_sets(&c.data);
            }
            if let Some(c) = config.as_mut().filter(|c| &c.kind.0 == b"avcC") {
                avc_without_extras(&mut c.data);
            }
            entry_boxes
                .retain(|b| &b.kind.0 != b"colr" || matches!(&b.data[..4], b"nclx" | b"nclc"));
        }
        assert_eq!(o.description.codec_config, config);
        assert_eq!(o.description.entry_boxes, entry_boxes);
        assert_eq!(o.description.channels, s.description.channels);
        assert_eq!(o.description.sample_rate, s.description.sample_rate);
        let keep = keep.unwrap_or(Keep {
            rotation: true,
            language: true,
            creation_times: true,
            gapless: true,
            kinds: true,
        });
        let unity = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
        assert_eq!(o.matrix, if keep.rotation { s.matrix } else { unity });
        assert_eq!(o.presentation_size, s.presentation_size);
        let created = |t: u64| if keep.creation_times { t } else { 0 };
        assert_eq!(o.creation_time, created(s.creation_time));
        assert_eq!(o.media_creation_time, created(s.media_creation_time));
        if let Some(code) = s.language {
            let expected = if code.iter().all(u8::is_ascii_lowercase) && keep.language {
                code
            } else {
                *b"und"
            };
            assert_eq!(o.language, Some(expected));
        }
        if !src.has_fragments() {
            assert_eq!(o.mdhd_duration, s.mdhd_duration);
        }
        let from = packets(source, &src, s.index);
        let to = packets(output, &out, o.index);
        assert_eq!(to.len(), from.len());
        assert_eq!(kept.samples as usize, from.len());
        let first = from[0].dts;
        if first == 0 && !src.has_fragments() {
            assert_eq!(o.edit_list, s.edit_list);
        }
        for (a, b) in from.iter().zip(&to) {
            assert_eq!(b.size, a.size);
            assert_eq!(b.duration, a.duration);
            assert_eq!(b.keyframe, a.keyframe);
            assert_eq!(b.dts, a.dts - first);
            assert_eq!(b.cts - b.dts, a.cts - a.dts);
            if a.pts.is_some() {
                assert_eq!(b.pts, a.pts, "sample {}", a.sample);
                assert_eq!(b.presented, a.presented);
            }
            assert_eq!(bytes(output, b), bytes(source, a));
        }
    }
}

fn paths(summary: &RemuxSummary) -> Vec<String> {
    summary
        .dropped_boxes
        .iter()
        .map(|b| {
            b.path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect()
}

// ------------------------------------------------------------- tests

#[test]
fn the_movie_box_moves_to_the_front() {
    let source = build(&file(vec![video(50, 25), aac(95, false)]));
    assert_eq!(top_level(&source), [*b"ftyp", *b"mdat", *b"moov"]);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert!(!summary.source_moov_first);
    assert_eq!(summary.tracks.len(), 2);
    assert_eq!(summary.tracks[0].kind, TrackKind::Video);
    assert_eq!(summary.tracks[1].codec, Codec::Aac);
    assert_eq!(summary.tracks[1].samples, 95);
    assert_eq!(summary.tracks[1].duration, 95 * 1024);
    assert!(summary.dropped_tracks.is_empty());
    assert!(summary.dropped_boxes.is_empty(), "{:?}", paths(&summary));
    // A remux of the output gives the same bytes.
    let (again, twice) = remux(&output, &RemuxOptions::default()).unwrap();
    assert!(again.source_moov_first);
    assert_eq!(twice, output);
}

#[test]
fn mapped_inputs_keep_each_files_samples_and_track_order() {
    use coreav_isobmff_write::{InputStream, remux_mp4_inputs};
    let first = build(&file(vec![video(50, 25), aac(95, false)]));
    let mut second = first.clone();
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    let movie = probe(SliceSource::new(&first), &limits, &allowlist).unwrap();
    for index in 0..movie.tracks.len() {
        for packet in packets(&first, &movie, index) {
            for byte in &mut second
                [packet.offset as usize..(packet.offset + u64::from(packet.size)) as usize]
            {
                *byte ^= 0x5a;
            }
        }
    }
    let maps = [
        InputStream {
            input: 1,
            stream: 1,
        },
        InputStream {
            input: 0,
            stream: 0,
        },
        InputStream {
            input: 1,
            stream: 0,
        },
        InputStream {
            input: 0,
            stream: 1,
        },
        InputStream {
            input: 1,
            stream: 1,
        },
    ];
    let mut output = Vec::new();
    let summary = remux_mp4_inputs(
        vec![SliceSource::new(&first), SliceSource::new(&second)],
        &maps,
        &[],
        &limits,
        &allowlist,
        &mut output,
    )
    .unwrap();
    let result = probe(SliceSource::new(&output), &limits, &allowlist).unwrap();
    assert_eq!(result.tracks.len(), maps.len());
    assert_eq!(summary.bytes_written, output.len() as u64);
    for (index, selected) in maps.iter().enumerate() {
        let source = if selected.input == 0 { &first } else { &second };
        let original = packets(source, &movie, selected.stream);
        let copied = packets(&output, &result, index);
        assert_eq!(copied.len(), original.len());
        for (a, b) in copied.iter().zip(&original) {
            assert_eq!(bytes(&output, a), bytes(source, b));
            assert_eq!(a.dts, b.dts);
            assert_eq!(a.pts, b.pts);
            assert_eq!(a.duration, b.duration);
        }
    }
}

#[test]
fn mapped_input_policies_preserve_defaults_and_apply_source_timing_admission() {
    use coreav_isobmff_write::{
        InputStream, RemuxInputsOptions, remux_mp4_inputs, remux_mp4_inputs_with_options,
    };
    let first = build(&file(vec![video(50, 25), aac(95, false)]));
    let second = first.clone();
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    let compatibility = RemuxInputsOptions {
        interleave_packets: true,
        rebuild_durations: true,
        ..coreav_isobmff_write::RemuxInputsOptions::default()
    };
    for maps in [
        vec![
            InputStream {
                input: 0,
                stream: 0,
            },
            InputStream {
                input: 1,
                stream: 1,
            },
        ],
        vec![
            InputStream {
                input: 1,
                stream: 0,
            },
            InputStream {
                input: 1,
                stream: 1,
            },
        ],
        vec![
            InputStream {
                input: 0,
                stream: 1,
            },
            InputStream {
                input: 1,
                stream: 1,
            },
        ],
    ] {
        let mut native = Vec::new();
        remux_mp4_inputs(
            vec![SliceSource::new(&first), SliceSource::new(&second)],
            &maps,
            &[],
            &limits,
            &allowlist,
            &mut native,
        )
        .unwrap();
        let mut defaulted = Vec::new();
        remux_mp4_inputs_with_options(
            vec![SliceSource::new(&first), SliceSource::new(&second)],
            &maps,
            &[],
            &limits,
            &allowlist,
            &RemuxInputsOptions::default(),
            &mut defaulted,
        )
        .unwrap();
        assert_eq!(native, defaulted);
    }
    let maps = [
        InputStream {
            input: 0,
            stream: 0,
        },
        InputStream {
            input: 1,
            stream: 1,
        },
    ];
    let mut exact = Vec::new();
    remux_mp4_inputs_with_options(
        vec![SliceSource::new(&first), SliceSource::new(&second)],
        &maps,
        &[],
        &limits,
        &allowlist,
        &compatibility,
        &mut exact,
    )
    .unwrap();
    let result = probe(SliceSource::new(&exact), &limits, &allowlist).unwrap();
    assert_eq!(result.tracks.len(), 2);
    for (index, track) in result.tracks.iter().enumerate() {
        let copied = packets(&exact, &result, index);
        assert!(!copied.is_empty());
        assert_eq!(
            track.mdhd_duration,
            copied.iter().map(|p| u64::from(p.duration)).sum::<u64>()
        );
    }
    for input in [0, 1] {
        for declared in [0u32, 10_000, 100_000] {
            let mut changed = first.clone();
            for kind in [b"mdhd", b"tkhd"] {
                let positions: Vec<_> = changed
                    .windows(4)
                    .enumerate()
                    .filter_map(|(at, bytes)| {
                        (bytes == kind).then_some(at + if kind == b"mdhd" { 20 } else { 24 })
                    })
                    .collect();
                for at in positions {
                    changed[at..at + 4].copy_from_slice(&declared.to_be_bytes());
                }
            }
            let sources = if input == 0 {
                vec![SliceSource::new(&changed), SliceSource::new(&second)]
            } else {
                vec![SliceSource::new(&first), SliceSource::new(&changed)]
            };
            let mut rebuilt = Vec::new();
            remux_mp4_inputs_with_options(
                sources,
                &maps,
                &[],
                &limits,
                &allowlist,
                &compatibility,
                &mut rebuilt,
            )
            .unwrap();
            assert_eq!(rebuilt, exact, "input {input}, declaration {declared}");
        }
    }
    let mut unequal = second.clone();
    let header = unequal
        .windows(4)
        .position(|bytes| bytes == b"mvhd")
        .unwrap();
    unequal[header + 16..header + 20].copy_from_slice(&2000u32.to_be_bytes());
    for bad in [unequal, common::fragmented_movie(Some(2048), None)] {
        let mut output = Vec::new();
        let result = remux_mp4_inputs_with_options(
            vec![SliceSource::new(&first), SliceSource::new(&bad)],
            &maps,
            &[],
            &limits,
            &allowlist,
            &compatibility,
            &mut output,
        );
        assert!(matches!(
            result,
            Err(ExtractError::Source(Error::Unsupported { .. }))
        ));
        assert!(output.is_empty());
    }
    for limited in [
        Limits {
            max_table_bytes: 1,
            ..Limits::default()
        },
        Limits {
            max_sample_work: 1,
            ..Limits::default()
        },
        Limits {
            max_retained_bytes: 1,
            ..Limits::default()
        },
    ] {
        let mut output = Vec::new();
        let result = remux_mp4_inputs_with_options(
            vec![SliceSource::new(&first), SliceSource::new(&second)],
            &maps,
            &[],
            &limited,
            &allowlist,
            &compatibility,
            &mut output,
        );
        assert!(matches!(
            result,
            Err(ExtractError::Source(Error::LimitExceeded { .. }))
        ));
        assert!(output.is_empty());
    }
    let mut ambiguous = video(50, 25);
    ambiguous.samples[0].offset = 4096;
    let mut trimmed = video(50, 25);
    trimmed.edits = vec![(100, 0, 0x10000)];
    let mut inexact = video(50, 25);
    inexact.edits = vec![(1, -1, 0x10000), (2000, 0, 0x10000)];
    let malformed = [ambiguous, trimmed, inexact];
    for track in malformed {
        let bad = build(&file(vec![track, aac(95, false)]));
        for input in [0, 1] {
            let mut output = Vec::new();
            let sources = if input == 0 {
                vec![SliceSource::new(&bad), SliceSource::new(&second)]
            } else {
                vec![SliceSource::new(&first), SliceSource::new(&bad)]
            };
            let selected = [
                InputStream { input, stream: 0 },
                InputStream {
                    input: 1 - input,
                    stream: 1,
                },
            ];
            let result = remux_mp4_inputs_with_options(
                sources,
                &selected,
                &[],
                &limits,
                &allowlist,
                &compatibility,
                &mut output,
            );
            assert!(
                matches!(result, Err(ExtractError::Source(Error::Unsupported { .. }))),
                "{result:?}"
            );
            assert!(output.is_empty());
        }
    }
}

#[test]
fn mapped_inputs_refuse_invalid_sources_before_writing() {
    use coreav_isobmff_write::{InputStream, remux_mp4_inputs};
    let first = build(&file(vec![video(10, 5)]));
    let mut different_clock = first.clone();
    let mvhd = different_clock
        .windows(4)
        .position(|bytes| bytes == b"mvhd")
        .unwrap();
    different_clock[mvhd + 16..mvhd + 20].copy_from_slice(&2000u32.to_be_bytes());
    for (second, input) in [(&first, 2), (&different_clock, 1)] {
        let mut output = Vec::new();
        let result = remux_mp4_inputs(
            vec![SliceSource::new(&first), SliceSource::new(second)],
            &[InputStream { input, stream: 0 }],
            &[],
            &Limits::default(),
            &Allowlist::default(),
            &mut output,
        );
        assert!(result.is_err());
        assert!(output.is_empty());
    }
}

#[test]
fn a_compressed_movie_is_not_copied() {
    // The movie box last, replaced by a QuickTime compressed movie box
    // (docs/design/compressed-movie.md): probe reads it, the copy does not.
    let source = build(&file(vec![video(10, 5)]));
    let at = source.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    let moov = &source[at..];
    let mut cmvd = (moov.len() as u32).to_be_bytes().to_vec();
    cmvd.extend(miniz_oxide::deflate::compress_to_vec_zlib(moov, 6));
    let cmov = bx(b"cmov", &cat(&[bx(b"dcom", b"zlib"), bx(b"cmvd", &cmvd)]));
    let packed = cat(&[source[..at].to_vec(), bx(b"moov", &cmov)]);
    let movie = probe(
        SliceSource::new(&packed),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert!(movie.compressed);
    let unsupported = Error::Unsupported {
        reason: "compressed movie box (cmov): its boxes cannot be copied",
    };
    assert_eq!(
        remux(&packed, &RemuxOptions::default()).unwrap_err(),
        ExtractError::Source(unsupported.clone())
    );
    let mut out = Vec::new();
    let sanitized = sanitize_mp4(
        SliceSource::new(&packed),
        &Limits::default(),
        &Allowlist::default(),
        Keep::default(),
        &mut out,
    );
    assert_eq!(sanitized.unwrap_err(), ExtractError::Source(unsupported));
    assert!(out.is_empty());
}

#[test]
fn track_header_fields_and_entry_boxes_are_copied() {
    let mut v = video(10, 5);
    v.entry_extra.push(bx(b"dvvC", &[1, 0, 2, 3]));
    let mut a = aac(10, false);
    a.entry_extra.push(full(b"chnl", 0, 0, &[1, 2]));
    a.flags = 1;
    let source = build(&file(vec![v, a]));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let find = |kind: &[u8; 4]| output.windows(4).position(|w| w == kind);
    // Every child of the video entry, in order.
    let (pasp, fiel, dvvc) = (find(b"pasp"), find(b"fiel"), find(b"dvvC"));
    assert!(pasp < fiel && fiel < dvvc, "{pasp:?} {fiel:?} {dvvc:?}");
    assert!(find(b"chnl").is_some());
    // The compressor name is copied, QuickTime's vendor field is not.
    assert!(find(b"appl").is_none() && find(b"H.26").is_some());
    // Flags 1 and alternate group 1 of the audio track header.
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.tracks.len(), 2);
    let tkhd = output
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"tkhd")
        .map(|(i, _)| i)
        .nth(1)
        .unwrap();
    assert_eq!(&output[tkhd + 4..tkhd + 8], &[0, 0, 0, 1]);
    assert_eq!(&output[tkhd + 4 + 4 + 20 + 8..][..4], &[0, 0, 0, 1]);
}

#[test]
fn version_1_track_headers_and_any_mdia_order() {
    let mut v = video(10, 5);
    v.tkhd_v1 = true;
    v.flags = 1;
    v.alternate_group = 3;
    v.hdlr_last = true;
    v.depth = 0x20;
    let mut a = aac(10, true);
    a.tkhd_v1 = true;
    a.flags = 7;
    a.alternate_group = 1;
    a.hdlr_last = true;
    let source = build(&file(vec![v, a]));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    // Flags and alternate groups of both track headers.
    let tkhds: Vec<usize> = output
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"tkhd")
        .map(|(i, _)| i)
        .collect();
    let fields = |at: usize| {
        let version = output[at + 4];
        let flags = u32::from_be_bytes(output[at + 4..at + 8].try_into().unwrap()) & 0xff_ffff;
        let group = at + 4 + 4 + if version == 1 { 32 } else { 20 } + 8 + 2;
        (
            flags,
            u16::from_be_bytes(output[group..group + 2].try_into().unwrap()),
        )
    };
    assert_eq!(fields(tkhds[0]), (1, 3));
    assert_eq!(fields(tkhds[1]), (7, 1));
    // The sample entries were read although `hdlr` comes last: the video
    // entry keeps its children and depth, the sound entry its children.
    // (The first `avc1` is the brand in `ftyp`.)
    let stsd = output.windows(4).position(|w| w == b"stsd").unwrap();
    let avc1 = stsd
        + output[stsd..]
            .windows(4)
            .position(|w| w == b"avc1")
            .unwrap();
    assert_eq!(&output[avc1 + 4 + 74..avc1 + 4 + 76], &[0, 0x20]);
    assert!(output.windows(4).any(|w| w == b"avcC"));
    assert!(output.windows(4).any(|w| w == b"pasp"));
    assert!(output.windows(4).any(|w| w == b"esds"));
}

#[test]
fn wave_contents_are_reported() {
    let mut a = aac(10, true);
    a.wave_extra = vec![bx(b"enda", &[0, 1])];
    let source = build(&file(vec![video(10, 5), a]));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert_eq!(
        paths(&summary),
        [
            "moov/trak/mdia/minf/stbl/stsd/mp4a/wave/enda",
            "moov/trak/mdia/minf/stbl/stsd/mp4a/chan"
        ]
    );
}

#[test]
fn edit_lists_count_against_retained_bytes() {
    let mut v = video(10, 5);
    v.edits = (0..2000).map(|_| (1, 1024, 0x10000)).collect();
    let source = build(&file(vec![v]));
    let run = |max_retained_bytes| {
        remux_mp4(
            SliceSource::new(&source),
            &Limits {
                max_retained_bytes,
                ..Limits::default()
            },
            &Allowlist::default(),
            &RemuxOptions::default(),
            &mut Vec::new(),
        )
    };
    assert!(run(1 << 20).is_ok());
    assert!(matches!(
        run(64 << 10),
        Err(ExtractError::Source(Error::LimitExceeded {
            limit: LimitKind::RetainedBytes,
            ..
        }))
    ));
}

#[test]
fn quicktime_movies_become_mp4() {
    let mut a = aac(40, true);
    // QuickTime's Macintosh language code 2: German.
    a.language = 2;
    let mut v = video(30, 10);
    v.language = 0x7fff;
    let mut f = file(vec![v, a]);
    f.major = *b"qt  ";
    f.top_extra.push(bx(b"wide", &[]));
    let source = build(&f);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert_eq!(&output[8..12], b"isom");
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.major_brand, Some(FourCc(*b"isom")));
    assert_eq!(out.tracks[0].language, Some(*b"und"));
    assert_eq!(out.tracks[1].language, Some(*b"deu"));
    // A version 0 sound entry with the configuration box; `wave` is not
    // copied, `chan` is reported.
    let mp4a = output.windows(4).position(|w| w == b"mp4a").unwrap();
    assert_eq!(&output[mp4a + 4 + 8..mp4a + 4 + 10], &[0, 0]);
    assert_eq!(&output[mp4a + 4 + 28 + 4..mp4a + 4 + 28 + 8], b"esds");
    assert!(!output.windows(4).any(|w| w == b"chan" || w == b"wave"));
    assert_eq!(paths(&summary), ["moov/trak/mdia/minf/stbl/stsd/mp4a/chan"]);
    assert_eq!(summary.dropped_boxes[0].stream_index, Some(1));
}

#[test]
fn metadata_boxes_are_copied_and_the_rest_reported() {
    let udta = bx(b"udta", &bx(b"\xa9xyz", b"\0\x11\0\0+37.5+127.0/"));
    let meta = bx(
        b"meta",
        &cat(&[
            full(b"hdlr", 0, 0, b"\0\0\0\0mdta\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            bx(b"keys", &[0; 8]),
        ]),
    );
    let mut v = video(10, 5);
    v.trak_extra = vec![
        bx(b"tref", &bx(b"tmcd", &u32s(&[3]))),
        bx(b"udta", &bx(b"name", b"camera")),
    ];
    v.stbl_extra = vec![
        full(b"sdtp", 0, 0, &[0x20; 10]),
        full(b"saiz", 0, 0, &[0; 5]),
    ];
    let mut f = file(vec![v, aac(10, false)]);
    f.moov_extra = vec![full(b"iods", 0, 0, &[0x10; 7]), udta.clone(), meta.clone()];
    f.top_extra = vec![bx(b"free", &[0; 4]), bx(b"uuid", &[7; 20])];
    let source = build(&f);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|w| w == needle);
    assert!(contains(&udta) && contains(&meta));
    assert!(contains(&bx(b"udta", &bx(b"name", b"camera"))));
    assert!(contains(&full(b"sdtp", 0, 0, &[0x20; 10])));
    assert_eq!(
        paths(&summary),
        [
            "uuid",
            "moov/iods",
            "moov/trak/mdia/minf/stbl/saiz",
            "moov/trak/tref"
        ]
    );
    assert_eq!(summary.dropped_boxes[0].stream_index, None);
    assert_eq!(summary.dropped_boxes[0].size, 28);
    assert_eq!(summary.dropped_boxes[2].stream_index, Some(0));
    assert!(
        summary
            .dropped_boxes
            .iter()
            .all(|b| b.reason == BoxDropReason::NotCarried)
    );
    assert_eq!(summary.dropped_boxes_not_listed, 0);
    // Metadata beyond `max_retained_bytes` is left out and reported; below
    // it, a box larger than `max_box_bytes` (cover art, say) is copied.
    let big = bx(b"udta", &bx(b"\xa9cmt", &vec![b'x'; 1 << 20]));
    f.moov_extra = vec![big.clone(), meta.clone()];
    let source = build(&f);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(output.windows(big.len()).any(|w| w == big));
    assert!(
        summary
            .dropped_boxes
            .iter()
            .all(|b| b.reason == BoxDropReason::NotCarried)
    );
    let mut output = Vec::new();
    let summary = remux_mp4(
        SliceSource::new(&source),
        &Limits {
            max_retained_bytes: 64 << 10,
            ..Limits::default()
        },
        &Allowlist::default(),
        &RemuxOptions::default(),
        &mut output,
    )
    .unwrap();
    assert_round_trip(&source, &output, &summary);
    let large: Vec<_> = summary
        .dropped_boxes
        .iter()
        .filter(|b| b.reason == BoxDropReason::TooLarge)
        .map(|b| (b.path.clone(), b.size))
        .collect();
    assert_eq!(
        large,
        [(vec![FourCc(*b"moov"), FourCc(*b"udta")], (1 << 20) + 16)]
    );
    assert!(output.windows(meta.len()).any(|w| w == meta));
}

#[test]
fn streams_mp4_cannot_carry_are_dropped_and_reported() {
    let source = build(&file(vec![
        other(Kind::Timecode, 1),
        video(10, 5),
        other(Kind::Pcm, 4),
        aac(10, false),
    ]));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let kept: Vec<usize> = summary.tracks.iter().map(|t| t.stream_index).collect();
    assert_eq!(kept, [1, 3]);
    let dropped: Vec<_> = summary
        .dropped_tracks
        .iter()
        .map(|d| (d.stream_index, d.track_id, d.reason))
        .collect();
    assert_eq!(
        dropped,
        [
            (
                0,
                1,
                TrackDropReason::Unsupported {
                    reason: "timecode tracks are not copied to MP4"
                }
            ),
            (
                2,
                3,
                TrackDropReason::Unsupported {
                    reason: "PCM audio is not copied to MP4"
                }
            ),
        ]
    );
    // Failing instead writes nothing.
    let mut out = Vec::new();
    let fail = RemuxOptions {
        on_unsupported: OnUnsupported::Fail,
        ..RemuxOptions::default()
    };
    let result = remux_mp4(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
        &fail,
        &mut out,
    );
    assert_eq!(
        result,
        Err(ExtractError::Source(Error::Unsupported {
            reason: "timecode tracks are not copied to MP4"
        }))
    );
    assert!(out.is_empty());
    // Choosing streams.
    let only = |streams: Vec<usize>| RemuxOptions {
        streams: Some(streams),
        ..RemuxOptions::default()
    };
    let (summary, output) = remux(&source, &only(vec![3])).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert_eq!(summary.tracks.len(), 1);
    assert_eq!(
        summary
            .dropped_tracks
            .iter()
            .map(|d| d.reason)
            .collect::<Vec<_>>(),
        [
            TrackDropReason::NotSelected,
            TrackDropReason::NotSelected,
            TrackDropReason::NotSelected
        ]
    );
    assert!(matches!(
        remux(&source, &only(vec![2])),
        Err(ExtractError::Source(Error::Unsupported { .. }))
    ));
    assert_eq!(
        remux(&source, &only(vec![4])),
        Err(ExtractError::Source(Error::NoSuchTrack))
    );
    // A stream the allowlist drops is reported; naming it fails.
    let mut out = Vec::new();
    let summary = remux_mp4(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::new(&[Codec::H264]),
        &RemuxOptions::default(),
        &mut out,
    )
    .unwrap();
    assert_eq!(summary.tracks.len(), 1);
    assert!(
        summary
            .dropped_tracks
            .iter()
            .any(|d| d.stream_index == 3 && d.reason == TrackDropReason::CodecNotAllowed)
    );
    let named = remux_mp4(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::new(&[Codec::H264]),
        &only(vec![3]),
        &mut Vec::new(),
    );
    assert!(matches!(
        named,
        Err(ExtractError::Source(Error::CodecNotAllowed { .. }))
    ));
    // Nothing to copy: the reason of the first stream.
    let pcm = build(&file(vec![other(Kind::Pcm, 3)]));
    assert_eq!(
        remux(&pcm, &RemuxOptions::default()),
        Err(ExtractError::Source(Error::Unsupported {
            reason: "PCM audio is not copied to MP4"
        }))
    );
}

/// Named streams are written in the order named, a stream named twice as
/// two tracks with the same samples, as `ffmpeg` writes its `-map`s.
#[test]
fn named_streams_keep_their_order_and_repeats() {
    let source = build(&file(vec![video(30, 10), aac(40, false)]));
    let named = |streams: Vec<usize>| RemuxOptions {
        streams: Some(streams),
        ..RemuxOptions::default()
    };
    let (summary, output) = remux(&source, &named(vec![1, 0, 0])).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert_eq!(
        summary
            .tracks
            .iter()
            .map(|t| t.stream_index)
            .collect::<Vec<_>>(),
        [1, 0, 0]
    );
    assert!(summary.dropped_tracks.is_empty());
    // Each source box is reported once, in file order, however often and
    // in whatever order its stream is named.
    let mut tracks = vec![video(30, 10), aac(40, false)];
    for t in &mut tracks {
        t.trak_extra = vec![bx(b"zzzz", &[0; 4])];
    }
    let marked = build(&file(tracks));
    let (summary, _) = remux(&marked, &named(vec![1, 0, 0])).unwrap();
    let reported: Vec<_> = summary
        .dropped_boxes
        .iter()
        .map(|b| (b.stream_index, b.offset))
        .collect();
    assert_eq!(reported.len(), 2);
    assert!(reported.windows(2).all(|w| w[0].1 < w[1].1));
    assert_eq!(
        reported.iter().map(|r| r.0).collect::<Vec<_>>(),
        [Some(0), Some(1)]
    );
    // More named streams than an output may hold fail before any is
    // planned.
    let most = Limits::default().max_tracks as usize;
    assert!(matches!(
        remux(&source, &named(vec![0; most + 1])),
        Err(ExtractError::Source(Error::LimitExceeded {
            limit: LimitKind::Tracks,
            ..
        }))
    ));
    let (summary, _) = remux(&source, &named(vec![1])).unwrap();
    assert_eq!(
        summary
            .dropped_tracks
            .iter()
            .map(|d| (d.stream_index, d.reason))
            .collect::<Vec<_>>(),
        [(0, TrackDropReason::NotSelected)]
    );
}

#[test]
fn flac_alac_ac3_and_eac3_keep_their_sample_entries() {
    // FLAC's STREAMINFO (RFC 9639 8.2): 1,152-sample blocks, 48 kHz, two
    // channels, 16 bits, 6,912 samples, an MD5 signature.
    let mut streaminfo = vec![0x04, 0x80, 0x04, 0x80, 0, 0, 20, 0, 0, 40];
    streaminfo.extend([0x0B, 0xB8, 0x02, 0xF0, 0, 0, 0x1B, 0]);
    streaminfo.extend([0x5A; 16]);
    // The Apple Lossless magic cookie: 4,096-sample frames, 16 bits, two
    // channels at 48 kHz.
    let cookie = [
        0, 0, 0x10, 0, 0, 16, 40, 10, 14, 2, 0, 0xFF, 0, 0, 0, 40, 0, 0, 0xFA, 0, 0, 0, 0xBB, 0x80,
    ];
    let entries = [
        (
            *b"fLaC",
            full(b"dfLa", 0, 0, &cat(&[vec![0x80, 0, 0, 34], streaminfo])),
            1152,
        ),
        (*b"alac", full(b"alac", 0, 0, &cookie), 4096),
        // ETSI TS 102 366 F.4 and F.6: 48 kHz stereo.
        (*b"ac-3", bx(b"dac3", &[0x10, 0x10, 0x00]), 1536),
        (*b"ec-3", bx(b"dec3", &[0x02, 0x00, 0x20, 0x04, 0x00]), 1536),
    ];
    let tracks = entries
        .into_iter()
        .map(|(kind, config, frame)| {
            let mut t = other(Kind::Sound(kind, config), 6);
            t.timescale = 48_000;
            for (n, s) in t.samples.iter_mut().enumerate() {
                s.duration = frame;
                s.size = 30 + n as u32;
            }
            t
        })
        .collect();
    let source = build(&file(tracks));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(summary.dropped_tracks.is_empty(), "{summary:?}");
    assert_eq!(summary.tracks.len(), 4);
    assert_round_trip(&source, &output, &summary);
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    let codecs: Vec<Codec> = out.tracks.iter().map(|t| t.description.codec).collect();
    assert_eq!(codecs, [Codec::Flac, Codec::Alac, Codec::Ac3, Codec::Eac3]);
}

#[test]
fn edit_lists_are_copied_as_stored() {
    let mut v = video(30, 10);
    // An empty edit, a dwell (rate 0) and two media edits: outside the
    // parser's presentation model, copied entry for entry.
    v.edits = vec![
        (200, -1, 0x10000),
        (400, 1024, 0),
        (500, 2048, 0x10000),
        (300, 5120, 0x10000),
    ];
    let mut a = aac(30, false);
    a.edits = Vec::new();
    let source = build(&file(vec![v, a]));
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let elst = |data: &[u8]| {
        let at = data.windows(4).position(|w| w == b"elst").unwrap();
        let size = u32::from_be_bytes(data[at - 4..at].try_into().unwrap()) as usize;
        data[at..at - 4 + size].to_vec()
    };
    assert_eq!(elst(&output), elst(&source));
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.tracks[0].edit_list, EditList::Unsupported);
    assert_eq!(out.tracks[1].edit_list, EditList::None);
}

#[test]
fn timecodes_that_do_not_fit_are_left_out() {
    let mut short = video(3, 1);
    short.edits.clear();
    let source = build(&file(vec![short.clone()]));
    let rate = coreav_isobmff::Rational::from_int(25);
    let copy = |source: &[u8], streams: usize, max_tracks: u32, timecodes: bool| {
        let timecode = Timecode::parse("10:00:00:12", rate).unwrap();
        let options = RemuxOptions {
            streams: Some(vec![0; streams]),
            timecodes: (0..if timecodes { streams } else { 0 })
                .map(|stream| StreamTimecode { stream, timecode })
                .collect(),
            rebuild_durations: true,
            ..RemuxOptions::default()
        };
        let limits = Limits {
            max_tracks,
            ..Limits::default()
        };
        let mut output = Vec::new();
        let sources = SliceSource::new(source);
        remux_mp4(
            sources,
            &limits,
            &Allowlist::default(),
            &options,
            &mut output,
        )
        .unwrap();
        output
    };
    let tracks = |output: &[u8]| output.windows(4).filter(|word| word == b"trak").count();
    assert_eq!(tracks(&copy(&source, 2, 4, true)), 4);
    assert!(copy(&source, 2, 3, true) == copy(&source, 2, 3, false));
    assert!(copy(&source, 3, 3, true) == copy(&source, 3, 3, false));

    // In the timecode's clock, twice as fine, one sample cannot last as long
    // as this video.
    let mut long = short;
    long.timescale = 5_000;
    for sample in &mut long.samples {
        sample.duration = 1 << 30;
    }
    let source = build(&file(vec![long]));
    assert!(copy(&source, 1, 4, true) == copy(&source, 1, 4, false));
}

/// The bytes of a chapter's sample: its title, which UTF-8 follows.
fn chapter_sample(title: &str) -> Vec<u8> {
    let length = u16::try_from(title.len()).unwrap().to_be_bytes();
    let encoding = bx(b"encd", &u32s(&[0x100]));
    cat(&[length.to_vec(), title.as_bytes().to_vec(), encoding])
}

#[test]
fn chapters_become_a_text_track_before_the_timecodes() {
    let source = build(&file(vec![video(50, 25), aac(90, false)]));
    let timecode = StreamTimecode {
        stream: 0,
        timecode: Timecode::parse("10:00:00:12", coreav_isobmff::Rational::from_int(25)).unwrap(),
    };
    let within = |chapters: &[(u64, u64, &str)], timecodes: usize, limits: Limits| {
        let options = RemuxOptions {
            chapters: chapters
                .iter()
                .map(|(start, end, title)| Chapter {
                    start_ns: start * 1_000,
                    end_ns: end.saturating_mul(1_000),
                    title: Some((*title).to_owned()),
                    replaced: false,
                })
                .collect(),
            timecodes: vec![timecode; timecodes],
            ..RemuxOptions::default()
        };
        let (allowlist, mut output) = (Allowlist::default(), Vec::new());
        let source = SliceSource::new(&source);
        let summary = remux_mp4(source, &limits, &allowlist, &options, &mut output)?;
        assert_eq!(summary.bytes_written, output.len() as u64);
        Ok::<_, ExtractError>(output)
    };
    let copy = |chapters: &[(u64, u64, &str)], timecodes: usize, max_tracks: u32| {
        let limits = Limits {
            max_tracks,
            ..Limits::default()
        };
        within(chapters, timecodes, limits).unwrap()
    };
    let listed = Allowlist::new(&[
        Codec::H264,
        Codec::Aac,
        Codec::QuickTimeText,
        Codec::Timecode,
    ]);
    let parsed =
        |output: &[u8]| probe(SliceSource::new(output), &Limits::default(), &listed).unwrap();
    let plain = copy(&[], 0, 4);
    let long = "\u{e9}".repeat(40_000);
    let cut = "\u{e9}".repeat(32_767);
    // The first starts at 0, a gap belongs to the chapter before it, one that
    // starts too early has no length, and a title is cut between characters.
    let chapters = [
        (300_000, 900_000, "one"),
        (1_200_003, 1_500_000, ""),
        (1_100_000, 1_600_000, "early"),
        (1_500_000, 1_800_010, &long),
    ];
    let expected = [
        (0, 230_401, "one"),
        (230_401, 0, ""),
        (230_401, 57_599, "early"),
        (288_000, 57_602, &cut),
    ];
    // In milliseconds, up to the end of the last one.
    let whole = EditList::Simple {
        empty: 0,
        media_time: 0,
        segment: 1_801,
    };
    for timecodes in [0, 1] {
        let output = copy(&chapters, timecodes, 4);
        let movie = parsed(&output);
        assert_eq!(movie.tracks.len(), 3 + timecodes);
        // The common clock of 12,800 and 48,000 ticks per second.
        assert_eq!(movie.tracks[2].timescale, 192_000);
        assert_eq!(movie.chapter_tracks, [3]);
        assert_eq!(movie.tracks[2].edit_list, whole);
        let samples = packets(&output, &movie, 2);
        let read: Vec<_> = samples
            .iter()
            .map(|p| (p.dts, p.duration, bytes(&output, p)))
            .collect();
        let wanted = expected.map(|(at, duration, title)| (at, duration, chapter_sample(title)));
        assert_eq!(read, wanted);
        let reference = |kind: &[u8; 4], id: u32| bx(kind, &u32s(&[id]));
        let chap = bx(b"tref", &reference(b"chap", 3));
        let both = bx(
            b"tref",
            &cat(&[reference(b"chap", 3), reference(b"tmcd", 4)]),
        );
        let count = |what: &[u8]| output.windows(what.len()).filter(|w| *w == what).count();
        assert_eq!((count(&chap), count(&both)), (2 - timecodes, timecodes));
        let first = samples.iter().map(|p| p.offset).max().unwrap();
        let before = parsed(&plain);
        for track in 0..2 {
            let (kept, same) = (
                packets(&output, &movie, track),
                packets(&plain, &before, track),
            );
            assert_eq!(kept.len(), same.len());
            for (a, b) in kept.iter().zip(&same) {
                assert!(a.offset > first);
                assert_eq!((a.dts, a.cts, a.duration), (b.dts, b.cts, b.duration));
                assert_eq!(bytes(&output, a), bytes(&plain, b));
            }
            assert_eq!(
                movie.tracks[track].edit_list,
                before.tracks[track].edit_list
            );
        }
    }

    // A sample of 2^31 ticks or more gets a coarser clock.
    let hours = copy(
        &[
            (0, 14_400_000_000, "hours"),
            (14_400_000_000, 14_400_000_020, ""),
        ],
        0,
        4,
    );
    let movie = parsed(&hours);
    assert_eq!(movie.tracks[2].timescale, 96_000);
    assert_eq!(packets(&hours, &movie, 2)[0].duration, 1_382_400_000);

    // What does not fit is left out, and the timecode does not depend on it.
    assert!(copy(&chapters, 0, 2) == plain);
    assert!(copy(&[(0, u64::MAX, "ever")], 0, 4) == plain);
    assert!(copy(&[(0, 0, "never")], 0, 4) == plain);
    assert!(copy(&chapters, 1, 3) == copy(&chapters, 0, 3));
    assert!(copy(&[(0, u64::MAX, "ever")], 1, 4) == copy(&[], 1, 4));
    let tables = |max_table_bytes: u64| Limits {
        max_table_bytes,
        ..Limits::default()
    };
    let least = (0..10_000).find(|bytes| within(&[], 0, tables(*bytes)).is_ok());
    let many: Vec<_> = (0..2_000).map(|n| (n, n + 1, "x")).collect();
    assert!(within(&many, 0, tables(least.unwrap())).unwrap() == plain);
    assert_eq!(parsed(&copy(&many, 0, 4)).chapter_tracks, [3]);
}

/// The payload of a Nero list of these starts in 100 ns and titles.
fn nero_payload(chapters: &[(u64, &str)]) -> Vec<u8> {
    let mut list = vec![1, 0, 0, 0, 0, 0, 0, 0, chapters.len() as u8];
    for (start, title) in chapters {
        list.extend(start.to_be_bytes());
        list.push(title.len() as u8);
        list.extend(title.as_bytes());
    }
    list
}

#[test]
fn a_nero_list_of_the_chapters_replaces_the_source_s() {
    let name = bx(b"name", b"kept");
    let stale = bx(b"chpl", &nero_payload(&[(7, "stale")]));
    let user_data = |boxes: &[Vec<u8>]| bx(b"udta", &boxes.concat());
    let spec = |extra: Option<Vec<u8>>| {
        let mut spec = file(vec![video(50, 25)]);
        spec.moov_extra.extend(extra);
        build(&spec)
    };
    let ends = [0; 4].to_vec();
    let tagged = spec(Some(user_data(&[
        stale.clone(),
        name.clone(),
        stale,
        ends.clone(),
    ])));
    let plain = spec(None);
    let chapter = |n: u64, title: Option<&str>| Chapter {
        start_ns: n * 1_000 + 99,
        end_ns: (n + 1) * 1_000,
        title: title.map(str::to_owned),
        replaced: false,
    };
    let copy = |source: &[u8], list: Vec<Chapter>, nero_list: bool, max_tracks: u32| {
        let options = RemuxOptions {
            chapters: Chapters {
                list,
                nero_list,
                clock: None,
            },
            ..RemuxOptions::default()
        };
        let limits = Limits {
            max_tracks,
            ..Limits::default()
        };
        let mut output = Vec::new();
        let allowlist = Allowlist::default();
        let source = SliceSource::new(source);
        remux_mp4(source, &limits, &allowlist, &options, &mut output).unwrap();
        output
    };
    let count = |output: &[u8], what: &[u8]| {
        let found = output.windows(what.len()).filter(|w| *w == what);
        found.count()
    };
    let listed = |chapters: &[(u64, &str)]| bx(b"chpl", &nero_payload(chapters));
    let two = || vec![chapter(0, Some("one")), chapter(40, None)];
    let list = listed(&[(0, "one"), (400, "")]);
    let kept = [name, ends].concat();
    for (source, expected) in [
        (&tagged, user_data(&[list.clone(), kept.clone()])),
        (&plain, user_data(&[list])),
    ] {
        let output = copy(source, two(), true, 2);
        assert_eq!((count(&output, &expected), count(&output, b"chpl")), (1, 1));
        assert_eq!(count(&output, b"trak"), 2);
    }
    // Without a title they are in the list alone, which holds 255 of them.
    let untitled: Vec<_> = (0..300).map(|n| chapter(n, None)).collect();
    let output = copy(&tagged, untitled, true, 2);
    let all: Vec<_> = (0..255).map(|n| (n * 10, "")).collect();
    assert_eq!(
        (count(&output, &listed(&all)), count(&output, b"trak")),
        (1, 1)
    );
    // A title is cut between characters.
    let long = "\u{e9}".repeat(200);
    let output = copy(&plain, vec![chapter(0, Some(&long))], true, 2);
    assert_eq!(count(&output, &listed(&[(0, &"\u{e9}".repeat(127))])), 1);
    // The source's list is stale also when no chapter is left, or no track of
    // them fits.
    for (chapters, max_tracks) in [(vec![], 2), (two(), 1)] {
        let output = copy(&tagged, chapters, true, max_tracks);
        assert_eq!(count(&output, &user_data(std::slice::from_ref(&kept))), 1);
        assert_eq!((count(&output, b"chpl"), count(&output, b"trak")), (0, 1));
    }
    let output = copy(&tagged, two(), false, 2);
    assert_eq!((count(&output, b"chpl"), count(&output, b"trak")), (2, 2));
}

#[test]
fn a_chapter_clock_of_zero_is_none() {
    let source = build(&file(vec![video(50, 25)]));
    let copy = |clock: Option<u32>| {
        let list = vec![Chapter {
            start_ns: 0,
            end_ns: 1_000_000_000,
            title: Some("one".to_owned()),
            replaced: false,
        }];
        let options = RemuxOptions {
            chapters: Chapters {
                list,
                clock,
                nero_list: false,
            },
            ..RemuxOptions::default()
        };
        let mut output = Vec::new();
        remux_mp4(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            &options,
            &mut output,
        )
        .unwrap();
        output
    };
    assert_eq!(copy(Some(0)), copy(None));
    assert_ne!(copy(Some(1_000)), copy(None));
}

#[test]
fn video_origin_changes_only_the_presentation_mapping() {
    let mut v = video(50, 25);
    v.edits.clear();
    v.timescale = 12_288;
    v.language = 0x15c7;
    v.trak_extra
        .push(bx(b"udta", &bx(b"name", b"retained title")));
    let source = build(&file(vec![v]));
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    let input = probe(SliceSource::new(&source), &limits, &allowlist).unwrap();
    let from = packets(&source, &input, 0);
    let start = from.iter().map(|p| p.cts).min().unwrap();
    let end = from
        .iter()
        .map(|p| p.cts + i64::from(p.duration))
        .max()
        .unwrap();
    let options = RemuxOptions {
        origin: coreav_isobmff::Rational::new(83_333, 1_000_000),
        ..RemuxOptions::default()
    };
    let (summary, output) = remux(&source, &options).unwrap();
    let out = probe(SliceSource::new(&output), &limits, &allowlist).unwrap();
    assert_eq!(out.timescale, 1_536_000);
    assert_eq!(out.tracks[0].mdhd_duration, input.tracks[0].mdhd_duration);
    assert_eq!(out.tracks[0].language, input.tracks[0].language);
    assert_eq!(out.tracks[0].description, input.tracks[0].description);
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 0,
            media_time: start,
            segment: (end - start) as u64 * 125,
        }
    );
    assert_eq!(summary.tracks[0].samples as usize, from.len());
    assert!(
        output
            .windows(b"retained title".len())
            .any(|w| w == b"retained title")
    );
    let to = packets(&output, &out, 0);
    assert_eq!(from.len(), to.len());
    for (a, b) in from.iter().zip(&to) {
        assert_eq!(
            (a.dts, a.cts, a.duration, a.keyframe),
            (b.dts, b.cts, b.duration, b.keyframe)
        );
        assert_eq!(
            b.pts,
            a.pts.and_then(
                |pts| pts.checked_add(coreav_isobmff::Rational::from_int(-i128::from(start)))
            )
        );
        assert_eq!(bytes(&source, a), bytes(&output, b));
        assert!(b.presented);
    }
    let (native_summary, native) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &native, &native_summary);
}

#[test]
fn video_origin_refuses_ineligible_sources_before_writing() {
    use coreav_isobmff::Rational;
    let mut plain = video(50, 25);
    plain.edits.clear();
    let origin = Rational::new(2, 25).unwrap();
    let mut wide = plain.clone();
    wide.timescale = u32::MAX;
    for (source, origin) in [
        (build(&file(vec![video(50, 25)])), origin),
        (build(&file(vec![plain.clone(), aac(50, false)])), origin),
        (build(&file(vec![aac(50, false)])), origin),
        (common::fragmented_movie(Some(2048), None), origin),
        (build(&file(vec![plain.clone()])), Rational::from_int(0)),
        (build(&file(vec![plain.clone()])), Rational::from_int(-1)),
        (
            build(&file(vec![plain.clone()])),
            Rational { num: 1, den: 0 },
        ),
        (
            build(&file(vec![plain.clone()])),
            Rational::from_int(i128::MAX),
        ),
        (build(&file(vec![plain])), Rational::new(3, 25).unwrap()),
        (build(&file(vec![wide])), origin),
    ] {
        let mut output = Vec::new();
        let result = remux_mp4(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            &RemuxOptions {
                origin: Some(origin),
                ..RemuxOptions::default()
            },
            &mut output,
        );
        assert!(
            matches!(result, Err(ExtractError::Source(Error::Unsupported { .. }))),
            "{result:?}"
        );
        assert!(output.is_empty());
    }
}

#[test]
fn an_origin_shortens_the_delay_of_every_stream() {
    use coreav_isobmff::Rational;
    let mut edited = video(50, 25);
    edited.edits.insert(0, (1500, -1, 0x10000));
    let mut unedited = video(50, 25);
    unedited.edits.clear();
    let mut sound = aac(95, false);
    sound.edits.insert(0, (1250, -1, 0x10000));
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    let read = |data: &[u8]| probe(SliceSource::new(data), &limits, &allowlist).unwrap();
    for (tracks, origin, delays) in [
        // The first stream to start loses its empty edit, and the other
        // keeps the difference.
        (
            vec![edited.clone(), sound.clone()],
            Rational::new(5, 4).unwrap(),
            [Rational::new(1, 4).unwrap(), Rational::from_int(0)],
        ),
        // Without an edit list a stream starts at its first composition
        // time, here 0.08 s.
        (
            vec![unedited.clone(), edited.clone()],
            Rational::new(1, 25).unwrap(),
            [
                Rational::new(1, 25).unwrap(),
                Rational::new(73, 50).unwrap(),
            ],
        ),
    ] {
        let source = build(&file(tracks));
        let (summary, output) = remux(
            &source,
            &RemuxOptions {
                origin: Some(origin),
                ..RemuxOptions::default()
            },
        )
        .unwrap();
        let (input, out) = (read(&source), read(&output));
        assert_eq!(summary.tracks.len(), 2);
        for (i, delay) in delays.into_iter().enumerate() {
            let track = &out.tracks[i];
            assert_eq!(
                track.presentation_offset(out.timescale).unwrap(),
                Rational::new(delay.num * i128::from(track.timescale), delay.den).unwrap(),
                "track {i}"
            );
            assert_eq!(
                track.edits.iter().filter(|e| e.media_time == -1).count(),
                usize::from(delay.num != 0),
                "track {i}"
            );
            let (from, to) = (packets(&source, &input, i), packets(&output, &out, i));
            assert_eq!(from.len(), to.len());
            let shift = Rational::new(-origin.num * i128::from(track.timescale), origin.den);
            for (a, b) in from.iter().zip(&to) {
                assert_eq!(
                    (a.dts, a.cts, a.duration, a.keyframe, a.presented),
                    (b.dts, b.cts, b.duration, b.keyframe, b.presented)
                );
                assert_eq!(b.pts, a.pts.and_then(|pts| pts.checked_add(shift?)));
                assert_eq!(bytes(&source, a), bytes(&output, b));
            }
        }
    }
}

/// A file can start less than half a tick of another stream's clock after 0.
#[test]
fn an_origin_below_half_a_tick_moves_nothing() {
    let mut late = video(50, 25);
    late.edits.insert(0, (1500, -1, 0x10000));
    let source = build(&file(vec![late]));
    let copy = |origin| {
        let options = RemuxOptions {
            origin,
            rebuild_durations: true,
            ..RemuxOptions::default()
        };
        remux(&source, &options).unwrap().1
    };
    let tiny = coreav_isobmff::Rational::new(1, 1_000_000).unwrap();
    assert_eq!(copy(Some(tiny)), copy(None));
}

#[test]
fn every_input_has_its_own_origin() {
    use coreav_isobmff::Rational;
    use coreav_isobmff_write::{
        InputStream, RemuxInputsOptions, remux_mp4_inputs, remux_mp4_inputs_with_options,
    };
    let late = |by: u32| {
        let mut v = video(50, 25);
        v.edits.insert(0, (by, -1, 0x10000));
        build(&file(vec![v]))
    };
    let (first, second, zero) = (late(500), late(750), build(&file(vec![video(50, 25)])));
    let streams = [0, 1].map(|input| InputStream { input, stream: 0 });
    let (limits, allowlist) = (Limits::default(), Allowlist::default());
    let copy = |sources: [&[u8]; 2], origins: Vec<Rational>| {
        let mut out = Vec::new();
        remux_mp4_inputs_with_options(
            sources.map(SliceSource::new).to_vec(),
            &streams,
            &[],
            &limits,
            &allowlist,
            &RemuxInputsOptions {
                rebuild_durations: true,
                origins,
                ..RemuxInputsOptions::default()
            },
            &mut out,
        )
        .map(|_| out)
    };
    let starts = |data: &[u8]| -> Vec<u64> {
        let out = probe(SliceSource::new(data), &limits, &allowlist).unwrap();
        let empty = |t: &coreav_isobmff::Track| match t.edit_list {
            EditList::Simple { empty, .. } => empty * 1000 / u64::from(out.timescale),
            _ => panic!("{:?}", t.edit_list),
        };
        out.tracks.iter().map(empty).collect()
    };
    let half = Rational::new(1, 2).unwrap();
    let both = copy([&first, &second], vec![half, half]).unwrap();
    assert_eq!(starts(&both), [0, 250]);
    let one = copy([&zero, &second], vec![Rational::from_int(0), half]).unwrap();
    assert_eq!(starts(&one), [0, 250]);
    // Origins of 0 change nothing.
    let zeros = copy([&zero, &zero], vec![Rational::from_int(0); 2]).unwrap();
    assert_eq!(zeros, copy([&zero, &zero], Vec::new()).unwrap());
    let mut native = Vec::new();
    remux_mp4_inputs(
        vec![SliceSource::new(&first), SliceSource::new(&second)],
        &streams,
        &[],
        &limits,
        &allowlist,
        &mut native,
    )
    .unwrap();
    assert_eq!(starts(&native), [500, 750]);
    assert!(copy([&first, &zero], vec![half, half]).is_err());
}

#[test]
fn the_first_track_of_each_type_is_enabled_only_on_request() {
    let off = |mut track: T| {
        track.flags = 2;
        track
    };
    let on = |track: T| track;
    let (v, a) = (|| video(10, 5), || aac(10, false));
    for (tracks, expected) in [
        (vec![off(v()), off(a()), off(v()), off(a())], [3, 3, 2, 2]),
        (vec![off(v()), off(a()), on(v()), on(a())], [2, 2, 3, 3]),
        (vec![on(v()), off(a()), off(v()), off(a())], [3, 3, 2, 2]),
    ] {
        let source = build(&file(tracks));
        for enable_first_tracks in [false, true] {
            let options = RemuxOptions {
                enable_first_tracks,
                ..RemuxOptions::default()
            };
            let (_, output) = remux(&source, &options).unwrap();
            let flags = |bytes: &[u8]| -> Vec<u8> {
                let headers = bytes.windows(8).filter(|w| w.starts_with(b"tkhd"));
                headers.map(|w| w[7]).collect()
            };
            if enable_first_tracks {
                assert_eq!(flags(&output), expected);
            } else {
                assert_eq!(flags(&output), flags(&source));
            }
        }
    }
}

/// A movie timescale of 31 bits has ticks of less than a nanosecond. An edit
/// written as half as many of them as it had can end one off the media's end.
#[test]
fn an_edit_a_tick_off_on_a_fine_clock_covers_the_media() {
    let copy_of = |mut track: T, clock: u32, edits| {
        track.edits = edits;
        let mut source = build(&file(vec![track]));
        let at = source.windows(4).position(|kind| kind == b"mvhd").unwrap() + 16;
        source[at..at + 4].copy_from_slice(&clock.to_be_bytes());
        let options = RemuxOptions {
            rebuild_durations: true,
            ..RemuxOptions::default()
        };
        let (_, output) = remux(&source, &options).ok()?;
        let at = output.windows(4).position(|kind| kind == b"mvhd").unwrap() + 16;
        assert_eq!(output[at..at + 4], clock.to_be_bytes());
        let movie = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        );
        let edits = movie.unwrap().tracks[0].edits.clone();
        edits.last().map(|edit| edit.segment_duration)
    };
    let copy = |clock, edits| {
        let mut video = video(26, 10);
        for sample in &mut video.samples {
            sample.offset = 0;
        }
        copy_of(video, clock, edits)
    };
    let edit = |ticks| vec![(ticks, 0, 0x10000)];
    // 1.04 seconds are 1,560,000,012.48 ticks.
    for ticks in 1_560_000_012..=1_560_000_014 {
        assert!(copy(1_500_000_012, edit(ticks)).is_some(), "{ticks}");
    }
    let late = vec![(1, -1, 0x10000), (1_560_000_012, 0, 0x10000)];
    assert!(copy(1_500_000_012, late).is_some());
    // Two ticks and more are cut or added, and one of a coarser clock is.
    for ticks in [1_560_000_010, 1_560_000_011, 1_560_000_015] {
        assert!(copy(1_500_000_012, edit(ticks)).is_none(), "{ticks}");
    }
    assert!(copy(1_000_000_000, edit(1_040_000_000)).is_some());
    for ticks in [1_039_999_999, 1_040_000_001] {
        assert!(copy(1_000_000_000, edit(ticks)).is_none(), "{ticks}");
    }
    // A source's timescale above 31 bits is copied with its edits.
    let kept = copy(3_000_000_025, edit(3_120_000_026));
    assert_eq!(kept, Some(3_120_000_026));
    assert_eq!(copy(3_000_000_025, edit(3_120_000_025)), None);

    // AAC can end inside its last frame, which starts after 27,584 samples, and
    // an edit past its end is cut to it, at 894,000,007.15 ticks.
    let sound = |clock, ticks| copy_of(aac(30, false), clock, vec![(ticks, 2112, 0x10000)]);
    assert_eq!(sound(1_440_000_000, 827_519_999), None);
    assert_eq!(sound(1_440_000_000, 827_520_000), Some(827_520_000));
    assert_eq!(sound(48_000, 27_584), None);
    assert_eq!(sound(48_000, 27_585), Some(27_585));
    assert_eq!(sound(1_500_000_012, 900_000_000), Some(894_000_008));
}

/// The common multiple of these clocks, 3,996,000,000, needs 32 bits, and
/// FFmpeg reads 31.
#[test]
fn a_fragmented_source_with_a_coarse_movie_timescale_gets_a_readable_one() {
    let mut source = fragmented_aac(&[4800, 4800 + 2048]);
    for (kind, clock) in [(b"mvhd", 999u32), (b"mdhd", 4_000_000)] {
        let at = source.windows(4).position(|w| w == kind).unwrap() + 16;
        source[at..at + 4].copy_from_slice(&clock.to_be_bytes());
    }
    let (_, output) = remux(&source, &RemuxOptions::default()).unwrap();
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.timescale, 1_998_000_000);
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 2_397_600,
            media_time: 0,
            segment: 2_045_952,
        }
    );
}

#[test]
fn a_finer_movie_timescale_keeps_every_edit_exact() {
    use coreav_isobmff_write::{InputStream, RemuxInputsOptions, remux_mp4_inputs_with_options};
    let mut first = build(&file(vec![video(50, 25)]));
    let mut audio = aac(95, false);
    audio.edits = vec![(95_001, 2112, 0x10000)];
    let mut second = build(&file(vec![audio]));
    let clock = second.windows(4).position(|kind| kind == b"mvhd").unwrap() + 16;
    assert_eq!(second[clock..clock + 4], 1000u32.to_be_bytes());
    second[clock..clock + 4].copy_from_slice(&48_000u32.to_be_bytes());
    let duration = |bytes: &[u8]| bytes.windows(4).position(|kind| kind == b"tkhd").unwrap() + 24;
    for (bytes, ticks) in [(&mut first, 2000u32), (&mut second, 95_001)] {
        let at = duration(bytes);
        bytes[at..at + 4].copy_from_slice(&ticks.to_be_bytes());
    }
    let (limits, allowlist) = (Limits::default(), Allowlist::default());
    let streams = [0, 1].map(|input| InputStream { input, stream: 0 });
    let copy = |movie_timescale: Option<u32>, rebuild_durations: bool| {
        let mut out = Vec::new();
        remux_mp4_inputs_with_options(
            vec![SliceSource::new(&first), SliceSource::new(&second)],
            &streams,
            &[],
            &limits,
            &allowlist,
            &RemuxInputsOptions {
                rebuild_durations,
                movie_timescale,
                ..RemuxInputsOptions::default()
            },
            &mut out,
        )
        .map(|_| out)
    };
    let out = copy(Some(48_000), true).unwrap();
    let movie = probe(SliceSource::new(&out), &limits, &allowlist).unwrap();
    assert_eq!(movie.timescale, 48_000);
    let lengths: Vec<u64> = movie
        .tracks
        .iter()
        .map(|track| match track.edit_list {
            EditList::Simple { segment, .. } => segment,
            _ => panic!("{:?}", track.edit_list),
        })
        .collect();
    assert_eq!(lengths, [2000 * 48, 95_001]);
    // Copied track durations change with the clock of their own input.
    let kept = copy(Some(48_000), false).unwrap();
    let headers = kept.windows(4).enumerate();
    let durations: Vec<[u8; 4]> = headers
        .filter(|(_, kind)| kind == b"tkhd")
        .map(|(at, _)| kept[at + 24..at + 28].try_into().unwrap())
        .collect();
    assert_eq!(durations, [2000 * 48, 95_001u32].map(u32::to_be_bytes));
    // Unequal timescales, and one that is no multiple of the first input's.
    assert!(copy(None, true).is_err());
    assert!(copy(Some(1500), true).is_err());
}

#[test]
fn a_later_input_may_have_a_coarser_movie_timescale() {
    use coreav_isobmff::Rational;
    use coreav_isobmff_write::{InputStream, RemuxInputsOptions, remux_mp4_inputs_with_options};
    let field = |bytes: &[u8], kind: &[u8; 4], at: usize| {
        bytes.windows(4).position(|name| name == kind).unwrap() + at
    };
    let mut first = build(&file(vec![video(50, 25)]));
    let mut late = aac(93, false);
    late.edits = vec![(613, -1, 0x10000), (1984, 0, 0x10000)];
    let mut second = build(&file(vec![late]));
    let ticks = field(&second, b"tkhd", 24);
    second[ticks..ticks + 4].copy_from_slice(&2597u32.to_be_bytes());
    let mut copy = |clock: u32, origins: Vec<Rational>| {
        for (kind, at, value) in [(b"mvhd", 16, clock), (b"elst", 12, 2 * clock)] {
            let at = field(&first, kind, at);
            first[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
        let mut out = Vec::new();
        let written = remux_mp4_inputs_with_options(
            vec![SliceSource::new(&first), SliceSource::new(&second)],
            &[0, 1].map(|input| InputStream { input, stream: 0 }),
            &[],
            &Limits::default(),
            &Allowlist::default(),
            &RemuxInputsOptions {
                origins,
                ..RemuxInputsOptions::default()
            },
            &mut out,
        );
        written.map(|_| out.clone()).map_err(|_| out.len())
    };
    // The copied duration is in the ticks of the second input's own clock.
    let out = copy(48_000, Vec::new()).unwrap();
    let headers = out.windows(4).enumerate();
    let audio = headers
        .filter(|(_, kind)| kind == b"tkhd")
        .nth(1)
        .unwrap()
        .0;
    assert_eq!(out[audio + 24..audio + 28], (2597 * 48u32).to_be_bytes());
    // An origin between two ticks raises the clock, here to 6,000,000 and
    // then above 2^31 - 1.
    let origin = vec![Rational::from_int(0), Rational::new(1, 48_000).unwrap()];
    assert!(copy(1_000_000, origin.clone()).is_ok());
    assert_eq!(copy(1_000_000_000, origin), Err(0));
}

#[test]
fn video_origin_requires_the_first_decoded_sample_to_present_first() {
    let mut video = video(77, 25);
    video.edits.clear();
    video.samples[0].offset = 4096;
    let source = build(&file(vec![video]));
    let (summary, native) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &native, &summary);
    let mut output = Vec::new();
    let result = remux_mp4(
        SliceSource::new(&source),
        &Limits::default(),
        &Allowlist::default(),
        &RemuxOptions {
            origin: coreav_isobmff::Rational::new(3, 25),
            ..RemuxOptions::default()
        },
        &mut output,
    );
    assert!(matches!(
        result,
        Err(ExtractError::Source(Error::Unsupported { .. }))
    ));
    assert!(output.is_empty());
}

#[test]
fn video_origin_rebuilds_only_its_own_declared_media_duration() {
    for declared in [10_000u32, 100_000] {
        let mut video = video(77, 25);
        video.edits.clear();
        let mut source = build(&file(vec![video]));
        let at = source
            .windows(4)
            .position(|bytes| bytes == b"mdhd")
            .unwrap()
            + 20;
        source[at..at + 4].copy_from_slice(&declared.to_be_bytes());
        let (summary, native) = remux(&source, &RemuxOptions::default()).unwrap();
        assert_round_trip(&source, &native, &summary);
        let (_, normalized) = remux(
            &source,
            &RemuxOptions {
                origin: coreav_isobmff::Rational::new(2, 25),
                ..RemuxOptions::default()
            },
        )
        .unwrap();
        let read = |data: &[u8]| {
            probe(
                SliceSource::new(data),
                &Limits::default(),
                &Allowlist::default(),
            )
            .unwrap()
        };
        let input = read(&source);
        let output = read(&normalized);
        assert_eq!(input.tracks[0].mdhd_duration, u64::from(declared));
        assert_eq!(output.tracks[0].mdhd_duration, 77 * 512);
        let from = packets(&source, &input, 0);
        let to = packets(&normalized, &output, 0);
        assert_eq!(from.len(), to.len());
        for (a, b) in from.iter().zip(&to) {
            assert_eq!(
                (a.dts, a.cts, a.duration, a.keyframe),
                (b.dts, b.cts, b.duration, b.keyframe)
            );
            assert_eq!(bytes(&source, a), bytes(&normalized, b));
        }
    }
}

#[test]
fn video_origin_keeps_table_work_and_source_error_classification() {
    let mut v = video(50, 25);
    v.edits.clear();
    let source = build(&file(vec![v]));
    let options = RemuxOptions {
        origin: coreav_isobmff::Rational::new(2, 25),
        ..RemuxOptions::default()
    };
    for limits in [
        Limits {
            max_table_bytes: 0,
            ..Limits::default()
        },
        Limits {
            max_sample_work: 0,
            ..Limits::default()
        },
        Limits {
            max_box_bytes: 0,
            ..Limits::default()
        },
    ] {
        let mut output = Vec::new();
        let result = remux_mp4(
            SliceSource::new(&source),
            &limits,
            &Allowlist::default(),
            &options,
            &mut output,
        );
        assert!(
            matches!(
                result,
                Err(ExtractError::Source(Error::LimitExceeded { .. }))
            ),
            "{result:?}"
        );
        assert!(output.is_empty());
    }
    assert_eq!(
        remux_mp4(
            Shrinking {
                data: &source,
                reads: 0
            },
            &Limits::default(),
            &Allowlist::default(),
            &options,
            io::sink()
        ),
        Err(ExtractError::Source(Error::Io(
            io::ErrorKind::UnexpectedEof
        )))
    );
    assert_eq!(
        remux_mp4(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            &options,
            FailingWriter { left: 0 }
        ),
        Err(ExtractError::Write(io::ErrorKind::BrokenPipe))
    );
    let minimum = (0..1024)
        .find(|bytes| {
            remux_mp4(
                SliceSource::new(&source),
                &Limits {
                    max_retained_bytes: *bytes,
                    ..Limits::default()
                },
                &Allowlist::default(),
                &RemuxOptions::default(),
                io::sink(),
            )
            .is_ok()
        })
        .unwrap();
    assert!(matches!(
        remux_mp4(
            SliceSource::new(&source),
            &Limits {
                max_retained_bytes: minimum,
                ..Limits::default()
            },
            &Allowlist::default(),
            &options,
            io::sink()
        ),
        Err(ExtractError::Source(Error::LimitExceeded {
            limit: LimitKind::RetainedBytes,
            ..
        }))
    ));
    let reads = |options: &RemuxOptions| {
        let mut reader = Shrinking {
            data: &source,
            reads: u32::MAX,
        };
        remux_mp4(
            &mut reader,
            &Limits::default(),
            &Allowlist::default(),
            options,
            io::sink(),
        )
        .unwrap();
        u32::MAX - reader.reads
    };
    let count = reads(&options);
    assert_eq!(count, reads(&RemuxOptions::default()));
    assert_eq!(
        remux_mp4(
            Shrinking {
                data: &source,
                reads: count - 1
            },
            &Limits::default(),
            &Allowlist::default(),
            &options,
            io::sink()
        ),
        Err(ExtractError::Source(Error::Io(
            io::ErrorKind::UnexpectedEof
        )))
    );
}

#[test]
fn rebuilt_durations_keep_samples_edits_and_native_header_policy() {
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    for declared in [10_000u32, 100_000, 0] {
        let mut source = build(&file(vec![video(50, 25), aac(50, false)]));
        let media_headers: Vec<usize> = source
            .windows(4)
            .enumerate()
            .filter_map(|(i, b)| (b == b"mdhd").then_some(i + 20))
            .collect();
        let track_headers: Vec<usize> = source
            .windows(4)
            .enumerate()
            .filter_map(|(i, b)| (b == b"tkhd").then_some(i + 24))
            .collect();
        for at in &media_headers {
            source[*at..*at + 4].copy_from_slice(&declared.to_be_bytes());
        }
        for at in &track_headers {
            source[*at..*at + 4].copy_from_slice(&123u32.to_be_bytes());
        }
        let input = probe(SliceSource::new(&source), &limits, &allowlist).unwrap();
        let (_, output) = remux(
            &source,
            &RemuxOptions {
                rebuild_durations: true,
                ..RemuxOptions::default()
            },
        )
        .unwrap();
        let written = probe(SliceSource::new(&output), &limits, &allowlist).unwrap();
        assert_eq!(written.timescale, input.timescale);
        for index in 0..2 {
            let from = packets(&source, &input, index);
            let to = packets(&output, &written, index);
            assert_eq!(from.len(), to.len());
            assert_eq!(
                written.tracks[index].edit_list,
                input.tracks[index].edit_list
            );
            assert_eq!(
                written.tracks[index].mdhd_duration,
                from.iter().map(|p| u64::from(p.duration)).sum::<u64>()
            );
            for (a, b) in from.iter().zip(&to) {
                assert_eq!(
                    (a.dts, a.cts, a.duration, a.keyframe, a.pts),
                    (b.dts, b.cts, b.duration, b.keyframe, b.pts)
                );
                assert_eq!(bytes(&source, a), bytes(&output, b));
            }
        }
        let (_, native) = remux(&source, &RemuxOptions::default()).unwrap();
        for at in native
            .windows(4)
            .enumerate()
            .filter_map(|(i, b)| (b == b"tkhd").then_some(i + 24))
        {
            assert_eq!(
                u32::from_be_bytes(native[at..at + 4].try_into().unwrap()),
                123
            );
        }
        if declared != 0 {
            assert!(
                probe(SliceSource::new(&native), &limits, &allowlist)
                    .unwrap()
                    .tracks
                    .iter()
                    .all(|track| track.mdhd_duration == u64::from(declared))
            );
        }
    }
}

#[test]
fn rebuilding_durations_does_not_add_source_reads_or_bypass_limits() {
    let source = build(&file(vec![video(50, 25), aac(50, false)]));
    let options = RemuxOptions {
        rebuild_durations: true,
        ..RemuxOptions::default()
    };
    let reads = |options: &RemuxOptions| {
        let mut reader = Shrinking {
            data: &source,
            reads: u32::MAX,
        };
        remux_mp4(
            &mut reader,
            &Limits::default(),
            &Allowlist::default(),
            options,
            io::sink(),
        )
        .unwrap();
        u32::MAX - reader.reads
    };
    let count = reads(&options);
    assert_eq!(count, reads(&RemuxOptions::default()));
    for limits in [
        Limits {
            max_sample_work: 0,
            ..Limits::default()
        },
        Limits {
            max_table_bytes: 0,
            ..Limits::default()
        },
        Limits {
            max_retained_bytes: 0,
            ..Limits::default()
        },
    ] {
        let mut output = Vec::new();
        assert!(matches!(
            remux_mp4(
                SliceSource::new(&source),
                &limits,
                &Allowlist::default(),
                &options,
                &mut output
            ),
            Err(ExtractError::Source(Error::LimitExceeded { .. }))
        ));
        assert!(output.is_empty());
    }
    assert_eq!(
        remux_mp4(
            Shrinking {
                data: &source,
                reads: count - 1
            },
            &Limits::default(),
            &Allowlist::default(),
            &options,
            io::sink()
        ),
        Err(ExtractError::Source(Error::Io(
            io::ErrorKind::UnexpectedEof
        )))
    );
}

#[test]
fn rebuilt_durations_refuse_unmodeled_edits_and_ambiguous_video_starts() {
    let mut unordered = video(50, 25);
    unordered.samples[0].offset = 4096;
    let mut unmodeled = video(50, 25);
    unmodeled.edits = vec![(500, 1024, 0), (500, 2048, 0x10000)];
    let mut several = video(50, 25);
    several.edits = vec![(500, 1024, 0x10000), (500, 10_000, 0x10000)];
    for track in [unordered, unmodeled, several] {
        let source = build(&file(vec![track, aac(50, false)]));
        assert!(remux(&source, &RemuxOptions::default()).is_ok());
        let mut output = Vec::new();
        assert!(matches!(
            remux_mp4(
                SliceSource::new(&source),
                &Limits::default(),
                &Allowlist::default(),
                &RemuxOptions {
                    rebuild_durations: true,
                    ..RemuxOptions::default()
                },
                &mut output
            ),
            Err(ExtractError::Source(Error::Unsupported { .. }))
        ));
        assert!(output.is_empty());
    }
}

#[test]
fn rebuilt_durations_refuse_shortened_and_extended_simple_edits() {
    let mut fractional = video(77, 77);
    fractional.timescale = 12_288;
    for sample in &mut fractional.samples {
        sample.offset = 1024;
    }
    fractional.edits = vec![(3208, 1024, 0x10000)];
    let mut cases = vec![fractional];
    for (mut track, segment) in [
        (video(50, 25), 1000),
        (video(50, 25), 5000),
        (aac(100, false), 1000),
        (aac(100, false), 5000),
    ] {
        track.edits[0].0 = segment;
        cases.push(track);
    }
    for track in cases {
        let source = build(&file(vec![track]));
        assert!(remux(&source, &RemuxOptions::default()).is_ok());
        let mut output = Vec::new();
        assert!(matches!(
            remux_mp4(
                SliceSource::new(&source),
                &Limits::default(),
                &Allowlist::default(),
                &RemuxOptions {
                    rebuild_durations: true,
                    ..RemuxOptions::default()
                },
                &mut output
            ),
            Err(ExtractError::Source(Error::Unsupported { .. }))
        ));
        assert!(output.is_empty());
    }
}

#[test]
fn rebuilt_durations_clamp_exact_extended_aac_edits_without_changing_samples() {
    let mut track = aac(100, false);
    track.edits = vec![(5000, 1600, 0x10000)];
    let source = build(&file(vec![track]));
    let (_, output) = remux(
        &source,
        &RemuxOptions {
            rebuild_durations: true,
            ..RemuxOptions::default()
        },
    )
    .unwrap();
    let limits = Limits::default();
    let allowlist = Allowlist::default();
    let input = probe(SliceSource::new(&source), &limits, &allowlist).unwrap();
    let written = probe(SliceSource::new(&output), &limits, &allowlist).unwrap();
    assert_eq!(
        written.tracks[0].edit_list,
        EditList::Simple {
            empty: 0,
            media_time: 1600,
            segment: 2100,
        }
    );
    let from = packets(&source, &input, 0);
    let to = packets(&output, &written, 0);
    assert_eq!(from.len(), to.len());
    for (a, b) in from.iter().zip(to) {
        assert_eq!((a.dts, a.cts, a.duration), (b.dts, b.cts, b.duration));
        assert_eq!(bytes(&source, a), bytes(&output, &b));
    }
    let (_, native) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_eq!(
        probe(SliceSource::new(&native), &limits, &allowlist)
            .unwrap()
            .tracks[0]
            .edit_list,
        input.tracks[0].edit_list
    );
}

/// An Opus encoder pads its last packet, whose sample keeps the whole length:
/// the edit states where the sound ends.
#[test]
fn rebuilt_durations_keep_an_opus_edit_that_ends_inside_the_last_packet() {
    let opus = |clock: u32, packets: usize, segment: u32| {
        let mut config = vec![0, 2];
        config.extend(312u16.to_be_bytes());
        config.extend(48_000u32.to_be_bytes());
        config.extend([0, 0, 0]);
        let mut track = aac(50, false);
        track.kind = Kind::Sound(*b"Opus", bx(b"dOps", &config));
        track.samples = (0..packets)
            .map(|n| S {
                size: 20 + n as u32 % 5,
                duration: 960,
                offset: 0,
                sync: true,
            })
            .collect();
        track.edits = vec![(segment, 312, 0x10000)];
        let mut source = build(&file(vec![track]));
        let mvhd = source.windows(4).position(|b| b == b"mvhd").unwrap();
        source[mvhd + 16..mvhd + 20].copy_from_slice(&clock.to_be_bytes());
        source
    };
    let options = RemuxOptions {
        rebuild_durations: true,
        ..RemuxOptions::default()
    };
    // The last of 50 packets is shown from 973.5 to 993.5 ms, which is from
    // sample 46,728 to 47,688, and a single one up to 13.5 ms.
    for (clock, packets_in, segment) in [
        (1000, 50, 974),
        (1000, 50, 994),
        (1000, 1, 1),
        (1000, 1, 14),
        (48_000, 50, 46_729),
        (48_000, 50, 47_688),
        (48_000, 1, 1),
        (48_000, 1, 648),
    ] {
        let source = opus(clock, packets_in, segment);
        let (_, output) = remux(&source, &options).unwrap();
        let limits = Limits::default();
        let written = probe(SliceSource::new(&output), &limits, &Allowlist::default()).unwrap();
        assert_eq!(
            written.tracks[0].edit_list,
            EditList::Simple {
                empty: 0,
                media_time: 312,
                segment: segment.into(),
            }
        );
        let copied = packets(&output, &written, 0);
        assert_eq!(copied.len(), packets_in);
        assert!(copied.iter().all(|packet| packet.duration == 960));
        assert_eq!(
            written.tracks[0].mdhd_duration,
            960 * u64::try_from(packets_in).unwrap()
        );
    }
    for (clock, packets, segment) in [
        (1000, 50, 973),
        (1000, 50, 995),
        (1000, 1, 15),
        (48_000, 50, 46_728),
        (48_000, 50, 47_689),
        (48_000, 1, 649),
    ] {
        assert!(
            matches!(
                remux(&opus(clock, packets, segment), &options),
                Err(ExtractError::Source(Error::Unsupported { .. }))
            ),
            "{clock} {packets} {segment}"
        );
    }
}

/// Sound can start inside the last packet, but an edit that starts where the
/// media ends presents nothing.
#[test]
fn rebuilt_durations_keep_an_aac_edit_that_starts_before_the_media_ends() {
    // The last packet lasts from sample 50,176 to 51,200.
    for (start, kept) in [
        (50_176, true),
        (50_500, true),
        (51_200, false),
        (51_201, false),
    ] {
        for segment in [1, 14] {
            let mut track = aac(50, false);
            track.edits = vec![(segment, start, 0x10000)];
            let copied = remux(
                &build(&file(vec![track])),
                &RemuxOptions {
                    rebuild_durations: true,
                    ..RemuxOptions::default()
                },
            );
            if kept {
                let (_, output) = copied.unwrap();
                let written = probe(
                    SliceSource::new(&output),
                    &Limits::default(),
                    &Allowlist::default(),
                )
                .unwrap();
                assert_eq!(
                    written.tracks[0].edit_list,
                    EditList::Simple {
                        empty: 0,
                        media_time: start.into(),
                        segment: segment.into(),
                    }
                );
            } else {
                assert!(
                    matches!(copied, Err(ExtractError::Source(Error::Unsupported { .. }))),
                    "{start} {segment}"
                );
            }
        }
    }
}

#[test]
fn fragmented_sources_are_flattened() {
    for edit in [None, Some((0, 1024)), Some((80, 1024))] {
        let source = common::fragmented_movie(Some(2048), edit);
        let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
        assert_round_trip(&source, &output, &summary);
        let out = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(out.tracks[0].sample_count, 4);
        // A last edit of duration 0 lasts to the end of the media: 1,024
        // ticks at 12,800 Hz, exactly 80 ticks of the 1,000 Hz movie
        // timescale, which is kept since nothing rounds in it.
        assert_eq!(out.timescale, 1_000);
        if let Some((0, _)) = edit {
            assert_eq!(
                out.tracks[0].edit_list,
                EditList::Simple {
                    empty: 0,
                    media_time: 1024,
                    segment: 80,
                }
            );
        }
    }
    // Fragments with a base decode time: the start becomes an empty edit,
    // so every sample keeps its presentation time.
    let source = fragmented_aac(&[4800, 4800 + 2048]);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    // 4,096 ticks at 48 kHz are 85.33 ms: the movie timescale becomes
    // 48,000, the least common multiple of 1,000 and 48,000, so the edits
    // are exact.
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 4_800,
            media_time: 0,
            segment: 4_096,
        }
    );
    // A gap between fragments cannot be stored as durations.
    assert_eq!(
        remux(&fragmented_aac(&[0, 4096]), &RemuxOptions::default()),
        Err(ExtractError::Source(Error::Unsupported {
            reason: "a gap or an overlap between decode times"
        }))
    );
}

#[test]
fn fragmented_late_start_with_b_frames_presents_every_frame() {
    // Decoded from 2 s with no edit list, frames reordered: the frame
    // presented last ends 512 ticks after the decode durations do, and the
    // media edit must reach it (ISO/IEC 14496-12 8.6.1.3, 8.6.6).
    let source = fragmented_reordered(2 * common::TIMESCALE);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(
        out.tracks[0].edit_list,
        EditList::Simple {
            empty: 2_000,
            media_time: 0,
            segment: 200,
        }
    );
    // Decoded from 0 the source needs no edit list, and neither does the
    // output: a composition end that would round in the movie timescale
    // (2,592 ticks at 12,800 Hz are 202.5 ms) leaves that timescale alone.
    let source = fragmented_reordered_with(0, [512, 1568, 0, 0], None);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.timescale, 1_000);
    assert_eq!(out.tracks[0].edit_list, EditList::None);
}

#[test]
fn an_edit_to_the_end_of_fragments_with_b_frames_presents_every_frame() {
    // The edit skips the composition offset of 512 ticks, as `ffmpeg` writes
    // it for a recording. The frames end at 2,560, 512 ticks after the
    // decode durations do. A start inside a frame moves only the start.
    for (media_time, segment) in [(512, 160), (640, 150), (0, 200)] {
        let source = fragmented_reordered_with(0, [512, 1536, 0, 0], Some((0, media_time)));
        let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
        assert_round_trip(&source, &output, &summary);
        let out = probe(
            SliceSource::new(&output),
            &Limits::default(),
            &Allowlist::default(),
        )
        .unwrap();
        assert_eq!(out.timescale, 1_000);
        assert_eq!(
            out.tracks[0].edit_list,
            EditList::Simple {
                empty: 0,
                media_time: media_time.into(),
                segment,
            }
        );
    }
}

#[test]
fn the_frame_shown_last_ends_an_edit_to_the_end_of_fragments() {
    // Sample durations and composition offsets of an I, P, B, B order, and
    // where the edit ends in media ticks. The decode durations around a gap
    // are not how long the last frame is shown, and one of 0 still shows it.
    for (durations, offsets, media_time, end) in [
        ([512, 512, 5120, 512], [512, 6144, 2048, 0], 512, 7168),
        ([512, 5120, 512, 512], [512, 6656, 512, 512], 512, 7680),
        ([512, 512, 512, 5120], [512, 1536, 0, 0], 512, 2560),
        ([512, 512, 512, 0], [0; 4], 0, 2048),
        ([512, 512, 512, 5120], [0; 4], 0, 6656),
    ] {
        let source = fragmented_with(0, durations, offsets, Some((0, media_time)));
        let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
        assert_round_trip(&source, &output, &summary);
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
                media_time: media_time.into(),
                segment: (end - media_time as u64) * 1_000 / 12_800,
            },
            "{durations:?}"
        );
    }
}

#[test]
fn a_length_that_no_movie_timescale_holds_is_rounded_up() {
    // The first stream's delay needs 64,000 ticks a second, and no 32-bit
    // multiple holds the second's length: it ends past its last frame's start.
    let edited = fragmented_reordered_with(0, [512, 1536, 0, 0], Some((0, 512)));
    let source = both_fragmented([(&fragmented_reordered(5), 12_800), (&edited, 999_983)]);
    let (_, output) = remux(&source, &RemuxOptions::default()).unwrap();
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.timescale, 64_000);
    let edits: Vec<_> = out
        .tracks
        .iter()
        .map(|t| t.edits[0].segment_duration)
        .collect();
    assert_eq!(edits, [25, 132]);
}

#[test]
fn a_length_to_the_end_of_fragments_gets_a_finer_movie_timescale() {
    use coreav_isobmff_write::{InputStream, RemuxInputsOptions, remux_mp4_inputs_with_options};
    // The decode durations would end both edits exactly at the movie
    // timescale; the frame presented last does not. A chosen timescale grows
    // only up to 31 bits, and the length is rounded up beyond.
    for (durations, offsets, chosen, timescale, length) in [
        ([512; 4], [512, 1537, 0, 0], None, 64_000, 2_049 * 5),
        (
            [512, 512, 512, 11_776],
            [512, 12_000, 0, 0],
            Some(50_001_000),
            50_001_000,
            48_875_978,
        ),
    ] {
        let source = fragmented_with(0, durations, offsets, Some((0, 512)));
        let (limits, allowlist) = (Limits::default(), Allowlist::default());
        let mut output = Vec::new();
        remux_mp4_inputs_with_options(
            vec![SliceSource::new(&source)],
            &[InputStream {
                input: 0,
                stream: 0,
            }],
            &[],
            &limits,
            &allowlist,
            &RemuxInputsOptions {
                movie_timescale: chosen,
                ..RemuxInputsOptions::default()
            },
            &mut output,
        )
        .unwrap();
        let out = probe(SliceSource::new(&output), &limits, &allowlist).unwrap();
        assert_eq!(out.timescale, timescale);
        assert_eq!(out.tracks[0].edits[0].segment_duration, length);
    }
}

/// One movie of the tracks of two fragmented movies, with these media
/// timescales.
fn both_fragmented(movies: [(&[u8], u32); 2]) -> Vec<u8> {
    let part = |movie: &[u8], kind: &[u8; 4]| {
        let at = movie.windows(4).position(|w| w == kind).unwrap() - 4;
        let size = u32::from_be_bytes(movie[at..at + 4].try_into().unwrap());
        movie[at..at + size as usize].to_vec()
    };
    let set = |mut bytes: Vec<u8>, kind: &[u8; 4], at: usize, value: u32| {
        let start = bytes.windows(4).position(|w| w == kind).unwrap() + at;
        bytes[start..start + 4].copy_from_slice(&value.to_be_bytes());
        bytes
    };
    let (mut head, mut defaults, mut fragments) =
        (part(movies[0].0, b"mvhd"), Vec::new(), Vec::new());
    for (id, (movie, timescale)) in (1..).zip(movies) {
        head.extend(set(
            set(part(movie, b"trak"), b"tkhd", 16, id),
            b"mdhd",
            16,
            timescale,
        ));
        defaults.extend(set(part(movie, b"trex"), b"trex", 8, id));
        fragments.extend(set(part(movie, b"moof"), b"tfhd", 8, id));
        fragments.extend(part(movie, b"mdat"));
    }
    head.extend(bx(b"mvex", &defaults));
    cat(&[part(movies[0].0, b"ftyp"), bx(b"moov", &head), fragments])
}

/// `common::fragmented_movie`'s movie with its one fragment decoded from
/// `base` (`tfdt`) and composition offsets of an I, P, B, B order: decode
/// times 0, 512, 1,024 and 1,536 after `base`, composition times 512,
/// 2,048, 1,024 and 1,536, so the frames end at 2,560 while the decode
/// durations add up to 2,048.
fn fragmented_reordered(base: u32) -> Vec<u8> {
    fragmented_reordered_with(base, [512, 1536, 0, 0], None)
}

/// `fragmented_reordered` with other composition offsets and an edit list,
/// in movie and media ticks.
fn fragmented_reordered_with(base: u32, offsets: [u32; 4], edit: Option<(u32, i32)>) -> Vec<u8> {
    fragmented_with(base, [512; 4], offsets, edit)
}

/// `fragmented_reordered_with` with other sample durations.
fn fragmented_with(
    base: u32,
    durations: [u32; 4],
    offsets: [u32; 4],
    edit: Option<(u32, i32)>,
) -> Vec<u8> {
    let movie = common::fragmented_movie(None, edit);
    let at = movie.windows(4).position(|w| w == b"moof").expect("a moof") - 4;
    let tfhd = full(b"tfhd", 0, 0x02_0000, &u32s(&[1]));
    let tfdt = full(b"tfdt", 0, 0, &u32s(&[base]));
    // trun: data offset, a duration and a composition offset per sample.
    let traf_len = 8 + tfhd.len() + tfdt.len() + 52;
    let moof_len = 8 + 16 + traf_len;
    let samples = durations.iter().zip(offsets).flat_map(|(d, o)| [*d, o]);
    let fields: Vec<u32> = [4, (moof_len + 8) as u32]
        .into_iter()
        .chain(samples)
        .collect();
    let trun = full(b"trun", 0, 0x901, &u32s(&fields));
    let moof = bx(
        b"moof",
        &cat(&[
            full(b"mfhd", 0, 0, &u32s(&[1])),
            bx(b"traf", &cat(&[tfhd, tfdt, trun])),
        ]),
    );
    assert_eq!(moof.len(), moof_len);
    cat(&[movie[..at].to_vec(), moof, bx(b"mdat", &[0xAB; 400])])
}

/// A fragmented AAC movie: one fragment of two 10-byte samples of 1024
/// ticks per base decode time.
fn fragmented_aac(base_times: &[u32]) -> Vec<u8> {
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
    let moov = bx(
        b"moov",
        &cat(&[
            full(b"mvhd", 0, 0, &mvhd),
            bx(b"trak", &cat(&[full(b"tkhd", 0, 3, &tkhd), mdia])),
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
fn table_bytes_are_limited_across_streams() {
    let source = build(&file(vec![video(400, 25), aac(400, false)]));
    let run = |max_table_bytes| {
        remux_mp4(
            SliceSource::new(&source),
            &Limits {
                max_table_bytes,
                ..Limits::default()
            },
            &Allowlist::default(),
            &RemuxOptions::default(),
            &mut Vec::new(),
        )
    };
    assert!(run(1 << 20).is_ok());
    assert!(matches!(
        run(4000),
        Err(ExtractError::Source(Error::LimitExceeded {
            limit: LimitKind::TableBytes,
            ..
        }))
    ));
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
    let source = build(&file(vec![video(20, 5), aac(20, false)]));
    for left in [0, 30, 500, 2000] {
        let result = remux_mp4(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            &RemuxOptions::default(),
            FailingWriter { left },
        );
        assert_eq!(result, Err(ExtractError::Write(io::ErrorKind::BrokenPipe)));
    }
}

/// A source whose reads fail after `reads` reads.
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
fn read_errors_are_reported() {
    let source = build(&file(vec![video(20, 5), aac(20, false)]));
    let run = |reads| {
        remux_mp4(
            Shrinking {
                data: &source,
                reads,
            },
            &Limits::default(),
            &Allowlist::default(),
            &RemuxOptions::default(),
            io::sink(),
        )
    };
    let mut total = 0;
    while run(total).is_err() {
        total += 1;
        assert!(total < 10_000);
    }
    for reads in 0..total {
        assert_eq!(
            run(reads),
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
    let source = build(&file(vec![video(8, 4), aac(8, true)]));
    for len in 0..source.len() {
        let mut out = Vec::new();
        if let Ok(summary) = remux_mp4(
            SliceSource::new(&source[..len]),
            &Limits::default(),
            &Allowlist::default(),
            &RemuxOptions::default(),
            &mut out,
        ) {
            assert_round_trip(&source[..len], &out, &summary);
        }
    }
}

/// The fuzz property on deterministic mutations: every input fails cleanly
/// or gives an output the parser accepts, with every sample of the kept
/// streams.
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
        let Ok(summary) = remux_mp4(
            SliceSource::new(&input),
            &limits,
            &Allowlist::default(),
            &RemuxOptions::default(),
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
        assert_eq!(movie.tracks.len(), summary.tracks.len());
        for (track, kept) in movie.tracks.iter().zip(&summary.tracks) {
            assert_eq!(
                packets(&out, &movie, track.index).len(),
                kept.samples as usize
            );
        }
    }
}

#[test]
fn mutated_inputs_are_safe() {
    let mut f = file(vec![other(Kind::Timecode, 1), video(12, 4), aac(12, true)]);
    f.moov_extra = vec![bx(b"udta", &bx(b"\xa9xyz", b"\0\x05\0\0+1+2/"))];
    assert_mutations_are_safe(&build(&f), 3000, 0x2545_f491);
    assert_mutations_are_safe(
        &common::fragmented_movie(Some(2048), None),
        2000,
        0x9e37_79b9,
    );
}

// ------------------------------------------------------------- sanitization

fn sanitize(source: &[u8], keep: Keep) -> (RemuxSummary, Vec<u8>) {
    let mut out = Vec::new();
    let summary = sanitize_mp4(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        keep,
        &mut out,
    )
    .unwrap();
    assert_eq!(summary.bytes_written, out.len() as u64);
    assert_copied(source, &out, &summary, Some(keep));
    (summary, out)
}

/// QuickTime metadata keys (`keys`) and values (`ilst`): one item per key,
/// its type the key's 1-based index.
fn quicktime_meta(keys: &[&str]) -> Vec<u8> {
    let mut entries = u32s(&[0, keys.len() as u32]);
    let mut items = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        entries.extend_from_slice(&((key.len() + 8) as u32).to_be_bytes());
        entries.extend_from_slice(b"mdta");
        entries.extend_from_slice(key.as_bytes());
        let data = bx(b"data", &cat(&[u32s(&[1, 0]), b"value".to_vec()]));
        items.extend_from_slice(&bx(&(i as u32 + 1).to_be_bytes(), &data));
    }
    bx(
        b"meta",
        &cat(&[
            full(b"hdlr", 0, 0, b"\0\0\0\0mdta\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            bx(b"keys", &entries),
            bx(b"ilst", &items),
        ]),
    )
}

/// A camera-like movie: location, device and date metadata at every level.
fn camera_movie() -> Vec<u8> {
    let mut v = video(20, 10);
    v.language = 0x2df2; // "kor"
    v.trak_extra = vec![bx(b"udta", &bx(b"\xa9mak", b"\0\x05\0\0Maker"))];
    v.entry_extra.push(bx(b"uuid", &[7; 24]));
    v.stbl_extra = vec![full(b"sdtp", 0, 0, &[0x20; 20])];
    let mut a = aac(20, false);
    a.entry_extra.push(full(b"chnl", 0, 0, &[1, 2]));
    a.entry_extra.push(bx(b"vend", &[1, 2, 3, 4]));
    let mut f = file(vec![v, a]);
    // A rotation of 90 degrees.
    let udta = bx(
        b"udta",
        &cat(&[
            bx(b"\xa9xyz", b"\0\x11\0\0+37.5+127.0/"),
            bx(b"\xa9mod", b"\0\x05\0\0Model"),
            bx(b"\xa9day", b"\0\x04\0\x002026"),
            bx(b"\xa9nam", b"\0\x05\0\0Title"),
        ]),
    );
    f.moov_extra = vec![
        udta,
        quicktime_meta(&[
            "com.apple.quicktime.location.ISO6709",
            "com.apple.quicktime.make",
            "com.apple.quicktime.model",
            "com.apple.quicktime.creationdate",
        ]),
    ];
    f.top_extra = vec![bx(b"uuid", &[9; 40])];
    let mut source = build(&f);
    // Rotate the video track header's matrix by a quarter turn.
    let tkhd = source.windows(4).position(|w| w == b"tkhd").unwrap();
    let matrix = tkhd + 4 + 4 + 20 + 8 + 8;
    source[matrix..matrix + 36].copy_from_slice(&u32s(&[
        0,
        0x10000,
        0,
        0xffff_0000,
        0,
        0,
        0,
        0,
        0x4000_0000,
    ]));
    source
}

#[test]
fn sanitizing_removes_metadata_and_reports_it() {
    let source = camera_movie();
    let (summary, output) = sanitize(&source, Keep::default());
    let kinds = box_tree(&output);
    for kind in [b"udta", b"meta", b"keys", b"ilst", b"uuid", b"vend"] {
        assert!(!kinds.contains(kind), "{}", String::from_utf8_lossy(kind));
    }
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|w| w == needle);
    for gone in [
        &b"udta"[..],
        b"meta",
        b"keys",
        b"\xa9xyz",
        b"\xa9mak",
        b"+37.5",
        b"Maker",
        b"location",
        b"vend",
        b"H.264",
    ] {
        assert!(!contains(gone), "{}", String::from_utf8_lossy(gone));
    }
    // Kept: structural and allowlisted boxes.
    for kept in [&b"avcC"[..], b"pasp", b"fiel", b"chnl", b"esds", b"sdtp"] {
        assert!(contains(kept), "{}", String::from_utf8_lossy(kept));
    }
    let by_path = |path: &str| {
        summary
            .dropped_boxes
            .iter()
            .filter(|b| {
                b.path
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("/")
                    == path
            })
            .map(|b| (b.reason, b.kind, b.name.clone()))
            .collect::<Vec<_>>()
    };
    let sanitized = BoxDropReason::Sanitized;
    assert_eq!(by_path("moov/udta"), [(sanitized, None, None)]);
    assert_eq!(
        by_path("moov/udta/\\xa9xyz"),
        [(sanitized, Some(MetadataKind::Location), None)]
    );
    assert_eq!(
        by_path("moov/udta/\\xa9mod"),
        [(sanitized, Some(MetadataKind::Device), None)]
    );
    assert_eq!(
        by_path("moov/udta/\\xa9day"),
        [(sanitized, Some(MetadataKind::Date), None)]
    );
    assert_eq!(
        by_path("moov/udta/\\xa9nam"),
        [(sanitized, Some(MetadataKind::Other), None)]
    );
    let keys: Vec<_> = by_path("moov/meta/keys")
        .into_iter()
        .map(|(_, kind, name)| (kind.unwrap(), name.unwrap()))
        .collect();
    assert_eq!(
        keys,
        [
            (
                MetadataKind::Location,
                "com.apple.quicktime.location.ISO6709".to_string()
            ),
            (MetadataKind::Device, "com.apple.quicktime.make".to_string()),
            (
                MetadataKind::Device,
                "com.apple.quicktime.model".to_string()
            ),
            (
                MetadataKind::Date,
                "com.apple.quicktime.creationdate".to_string()
            ),
        ]
    );
    // Keyed items are named by their key.
    let items: Vec<_> = summary
        .dropped_boxes
        .iter()
        .filter(|b| b.path.len() == 4 && b.path[2] == FourCc(*b"ilst"))
        .map(|b| b.name.clone().unwrap())
        .collect();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0], "com.apple.quicktime.location.ISO6709");
    assert_eq!(
        by_path("moov/trak/udta/\\xa9mak"),
        [(sanitized, Some(MetadataKind::Device), None)]
    );
    assert_eq!(
        by_path("moov/trak/mdia/minf/stbl/stsd/avc1/uuid"),
        [(sanitized, Some(MetadataKind::Other), None)]
    );
    assert_eq!(
        by_path("moov/trak/mdia/minf/stbl/stsd/mp4a/vend"),
        [(sanitized, Some(MetadataKind::Other), None)]
    );
    assert_eq!(by_path("uuid"), [(BoxDropReason::NotCarried, None, None)]);
    // Cleared fields: creation times everywhere, the compressor name; the
    // rotation and the language are kept by default.
    assert_eq!(
        summary.cleared,
        [
            Cleared {
                stream_index: None,
                field: ClearedField::CreationTime
            },
            Cleared {
                stream_index: Some(0),
                field: ClearedField::CompressorName
            },
            Cleared {
                stream_index: Some(0),
                field: ClearedField::CreationTime
            },
            Cleared {
                stream_index: Some(1),
                field: ClearedField::CreationTime
            },
        ]
    );
    let out = probe(
        SliceSource::new(&output),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap();
    assert_eq!(out.creation_time, 0);
    assert_eq!(out.tracks[0].rotation, Some(90));
    assert_eq!(out.tracks[0].language, Some(*b"kor"));
}

#[test]
fn sanitizing_can_clear_rotation_and_language_too() {
    let source = camera_movie();
    let (summary, _) = sanitize(&source, Keep::NOTHING);
    let fields: Vec<_> = summary
        .cleared
        .iter()
        .filter(|c| c.stream_index == Some(0))
        .map(|c| c.field)
        .collect();
    assert_eq!(
        fields,
        [
            ClearedField::CompressorName,
            ClearedField::Rotation,
            ClearedField::Language,
            ClearedField::CreationTime
        ]
    );
    // Keeping the dates as well.
    let (summary, _) = sanitize(
        &source,
        Keep {
            creation_times: true,
            ..Keep::default()
        },
    );
    assert!(
        summary
            .cleared
            .iter()
            .all(|c| c.field == ClearedField::CompressorName)
    );
}

/// A free-form item (`----`): namespace, name, UTF-8 value.
fn freeform(mean: &str, name: &str, value: &str) -> Vec<u8> {
    bx(
        b"----",
        &cat(&[
            full(b"mean", 0, 0, mean.as_bytes()),
            full(b"name", 0, 0, name.as_bytes()),
            bx(b"data", &cat(&[u32s(&[1, 0]), value.as_bytes().to_vec()])),
        ]),
    )
}

#[test]
fn sanitizing_keeps_gapless_information_and_track_kinds() {
    let mut a = aac(20, false);
    a.trak_extra = vec![bx(
        b"udta",
        &cat(&[
            full(b"kind", 0, 0, b"urn:mpeg:dash:role:2011\0forced-subtitle\0"),
            // Not from the vocabulary: removed, even when printable.
            full(b"kind", 0, 0, b"urn:x\0\xa9here\0"),
            full(b"kind", 0, 0, b"urn:mpeg:dash:role:2011\0Alice at +37.7\0"),
            bx(b"\xa9nam", b"\0\x05\0\0Title"),
        ]),
    )];
    let mut f = file(vec![video(20, 10), a]);
    let ilst = cat(&[
        // Another field than the canonical zeros: written as zero.
        freeform(
            "com.apple.iTunes",
            "iTunSMPB",
            " 00000000 00000840 000001C0 0000000000A1E7DC DEADBEEF 00000000",
        ),
        freeform("com.example", "Location", "+37.5+127.0/"),
        // A name that could hold a value itself is not repeated.
        freeform("com.example", "lat=+37.7749 owner=Alice", "x"),
        bx(
            b"\xa9nam",
            &bx(b"data", &cat(&[u32s(&[1, 0]), b"Title".to_vec()])),
        ),
    ]);
    f.moov_extra = vec![bx(
        b"udta",
        &cat(&[
            // Kinds describe tracks: removed at the movie level.
            full(b"kind", 0, 0, b"urn:mpeg:dash:role:2011\0main\0"),
            full(
                b"meta",
                0,
                0,
                &cat(&[
                    full(b"hdlr", 0, 0, b"\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0"),
                    bx(b"ilst", &ilst),
                ]),
            ),
        ]),
    )];
    let source = build(&f);
    let (summary, output) = sanitize(&source, Keep::default());
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|w| w == needle);
    let canonical = format!(
        " 00000000 00000840 000001C0 0000000000A1E7DC{}",
        " 00000000".repeat(8)
    );
    assert!(contains(canonical.as_bytes()));
    assert!(contains(b"urn:mpeg:dash:role:2011\0forced-subtitle\0"));
    for gone in [
        &b"DEADBEEF"[..],
        b"Title",
        b"+37.5",
        b"com.example",
        b"urn:x",
        b"Alice",
        b"\0main\0",
    ] {
        assert!(!contains(gone), "{}", String::from_utf8_lossy(gone));
    }
    let named: Vec<_> = summary
        .dropped_boxes
        .iter()
        .filter_map(|b| b.name.clone().map(|n| (b.kind, n)))
        .collect();
    assert_eq!(
        named,
        [(Some(MetadataKind::Location), "Location".to_string())]
    );
    let paths: Vec<_> = summary
        .dropped_boxes
        .iter()
        .map(|b| {
            b.path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect();
    assert_eq!(
        paths.iter().filter(|p| *p == "moov/trak/udta/kind").count(),
        2
    );
    assert_eq!(paths.iter().filter(|p| *p == "moov/udta/kind").count(), 1);
    // Both free-form items are listed; only the identifier is named.
    assert_eq!(
        paths
            .iter()
            .filter(|p| *p == "moov/udta/meta/ilst/----")
            .count(),
        2
    );
    assert!(paths.iter().any(|p| p == "moov/udta/meta/ilst/----"));
    assert!(!paths.iter().any(|p| p.ends_with("iTunSMPB")));
    // The output's own tree: a track `udta` with the kind, a movie `udta`
    // with one item; nothing kept with `Keep::NOTHING`.
    assert_eq!(
        box_tree(&output).iter().filter(|k| *k == b"udta").count(),
        2
    );
    let (_, output) = sanitize(&source, Keep::NOTHING);
    assert!(!box_tree(&output).contains(b"udta"));
    let (_, again) = sanitize(&sanitize(&source, Keep::default()).1, Keep::default());
    assert!(
        again
            .windows(canonical.len())
            .any(|w| w == canonical.as_bytes())
    );
}

#[test]
fn sanitizing_rewrites_allowlisted_boxes_that_can_hold_text() {
    let mut v = video(20, 10);
    // An ICC profile naming the device, and a spherical video header naming
    // the camera; coded colour parameters stay.
    v.entry_extra.push(bx(b"colr", b"profICC: Maker Model X"));
    v.entry_extra.push(bx(
        b"sv3d",
        &cat(&[
            full(b"svhd", 0, 0, b"Camera 360 v1.2\0"),
            bx(b"proj", &full(b"prhd", 0, 0, &[0; 12])),
        ]),
    ));
    let mut w = video(20, 10);
    w.entry_extra.push(bx(b"colr", b"nclx\0\x01\0\x01\0\x01\0"));
    let source = build(&file(vec![v, w]));
    let (summary, output) = sanitize(&source, Keep::default());
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|w| w == needle);
    assert!(!contains(b"Maker Model"));
    assert!(!contains(b"Camera 360"));
    assert!(contains(b"nclx"));
    assert!(contains(b"prhd"));
    assert!(summary.dropped_boxes.iter().any(|b| {
        b.stream_index == Some(0)
            && b.path.last() == Some(&FourCc(*b"colr"))
            && b.reason == BoxDropReason::Sanitized
    }));
    assert!(summary.cleared.contains(&Cleared {
        stream_index: Some(0),
        field: ClearedField::SphericalSource
    }));
}

#[test]
fn sanitized_reports_and_their_memory_are_bounded() {
    // 600 user data items: 256 listed, the rest counted.
    let items: Vec<Vec<u8>> = (0..600).map(|_| bx(b"\xa9nam", b"\0\x01\0\0x")).collect();
    let mut f = file(vec![video(20, 10)]);
    f.moov_extra = vec![bx(b"udta", &items.concat())];
    let source = build(&f);
    let (summary, _) = sanitize(&source, Keep::default());
    assert_eq!(summary.dropped_boxes.len(), 256);
    assert!(summary.dropped_boxes_not_listed >= 600 - 256);
    // Each key of a `keys` box counts against max_total_boxes.
    let keys: Vec<String> = (0..200).map(|i| format!("k{i}")).collect();
    let names: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut f = file(vec![video(20, 10)]);
    f.moov_extra = vec![quicktime_meta(&names)];
    let source = build(&f);
    let limits = Limits {
        max_total_boxes: 150,
        ..Limits::default()
    };
    let error = sanitize_mp4(
        SliceSource::new(&source),
        &limits,
        &Allowlist::default(),
        Keep::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ExtractError::Source(Error::LimitExceeded {
            limit: LimitKind::TotalBoxes,
            ..
        })
    ));
}

#[test]
fn sanitized_mutations_are_safe() {
    let source = camera_movie();
    let mut state = 0x5bd1_e995u64;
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
    for _ in 0..3000 {
        let mut input = source.clone();
        for _ in 0..1 + next() % 4 {
            let at = (next() % input.len() as u64) as usize;
            input[at] = next() as u8;
        }
        let mut out = Vec::new();
        let Ok(summary) = sanitize_mp4(
            SliceSource::new(&input),
            &limits,
            &Allowlist::default(),
            Keep::default(),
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
        assert_eq!(movie.tracks.len(), summary.tracks.len());
        // No metadata box in the box tree; sample data is copied as is, and
        // a damaged chunk offset can make it overlap the source's boxes.
        let kinds = box_tree(&out);
        assert!(
            !kinds
                .iter()
                .any(|k| matches!(k, b"udta" | b"meta" | b"keys" | b"ilst")),
            "{kinds:?}"
        );
    }
}

/// Every box type of the movie box's tree, containers walked.
fn box_tree(data: &[u8]) -> Vec<[u8; 4]> {
    fn walk(data: &[u8], at: usize, end: usize, out: &mut Vec<[u8; 4]>) {
        let mut at = at;
        while at + 8 <= end {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
            if size < 8 || at + size > end {
                return;
            }
            out.push(kind);
            if matches!(
                &kind,
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"dinf"
            ) {
                walk(data, at + 8, at + size, out);
            }
            if &kind == b"stsd" {
                // The entry and its children after the fixed fields.
                let entry = at + 16;
                let entry_size = u32::from_be_bytes(data[entry..entry + 4].try_into().unwrap());
                let fixed = if matches!(&data[entry + 4..entry + 8], b"mp4a" | b"Opus") {
                    36
                } else {
                    86
                };
                out.push(data[entry + 4..entry + 8].try_into().unwrap());
                walk(data, entry + fixed, entry + entry_size as usize, out);
            }
            at += size;
        }
    }
    let mut out = Vec::new();
    walk(data, 0, data.len(), &mut out);
    out
}

// ------------------------------------------------------------- fixtures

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

/// Fixtures that must remux when they were generated.
const REQUIRED: &[&str] = &[
    "basic.mp4",
    "basic.mov",
    "faststart.mp4",
    "fragmented.mp4",
    "fragmented_moov.mp4",
    "edit_list.mp4",
    "negative_cts.mp4",
    "multitrack.mp4",
    "timecode.mov",
    "hevc_hvc1.mp4",
    "hevc_hev1.mp4",
    "vp9.mp4",
    "av1.mp4",
    "audio_opus.mp4",
    "audio_mp3.mp4",
    "audio_aac.m4a",
    "rotate_ccw90.mp4",
    "color_bt2020_pq.mp4",
    "remux_metadata.mov",
    "remux_metadata.mp4",
];

/// Every MP4, MOV and M4A fixture is remuxed; each output round-trips. With
/// `COREAV_REMUX_OUT` the outputs and a manifest for
/// `scripts/remux_check.py` are written there.
#[test]
#[ignore = "needs COREAV_FIXTURES"]
fn fixtures_round_trip() {
    fixtures("COREAV_REMUX_OUT", None);
}

/// The same with sanitization keeping what it keeps by default
/// (`docs/design/sanitize.md`); outputs go to `COREAV_SANITIZE_OUT`.
#[test]
#[ignore = "needs COREAV_FIXTURES"]
fn fixtures_sanitize_round_trip() {
    fixtures("COREAV_SANITIZE_OUT", Some(Keep::default()));
}

fn fixtures(out_var: &str, keep: Option<Keep>) {
    let dir = std::env::var("COREAV_FIXTURES").expect("COREAV_FIXTURES");
    let out_dir = std::env::var(out_var).ok();
    if let Some(out_dir) = &out_dir {
        std::fs::create_dir_all(out_dir).unwrap();
    }
    let generated = std::fs::read_to_string(Path::new(&dir).join("MANIFEST")).unwrap_or_default();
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
    let mut done = std::collections::BTreeSet::new();
    for path in &entries {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let source = std::fs::read(path).unwrap();
        let options = RemuxOptions {
            metadata: keep.map_or(Metadata::Copy, Metadata::Sanitize),
            ..RemuxOptions::default()
        };
        let invalid = common::INVALID_STREAMS.contains(&name.as_str());
        let (summary, output) = match remux(&source, &options) {
            Ok(done) => {
                assert!(!invalid, "{name}: written");
                done
            }
            Err(error) => {
                assert!(!REQUIRED.contains(&name.as_str()), "{name}: {error}");
                assert!(
                    !invalid || matches!(error, ExtractError::Source(Error::InvalidStream { .. })),
                    "{name}: {error}"
                );
                eprintln!("{name}: refused: {error}");
                continue;
            }
        };
        assert_copied(&source, &output, &summary, keep);
        done.insert(name.clone());
        eprintln!(
            "{name}: {} streams kept, {} dropped, {} boxes dropped",
            summary.tracks.len(),
            summary.dropped_tracks.len(),
            summary.dropped_boxes.len()
        );
        if let Some(out_dir) = &out_dir {
            let output_path = Path::new(out_dir).join(format!(
                "{name}.{}.mp4",
                if keep.is_some() { "sanitized" } else { "remux" }
            ));
            std::fs::write(&output_path, &output).unwrap();
            let streams: Vec<String> = summary
                .tracks
                .iter()
                .map(|t| {
                    format!(
                        "{{\"stream_index\": {}, \"track_id\": {}, \"source_track_id\": {}}}",
                        t.stream_index, t.track_id, t.source_track_id
                    )
                })
                .collect();
            let dropped: Vec<String> = summary
                .dropped_tracks
                .iter()
                .map(|d| d.stream_index.to_string())
                .collect();
            let keep = keep.map_or("null".to_string(), |k| {
                let names: Vec<&str> = [
                    (k.rotation, "\"rotation\""),
                    (k.language, "\"language\""),
                    (k.creation_times, "\"dates\""),
                    (k.gapless, "\"gapless\""),
                    (k.kinds, "\"kinds\""),
                ]
                .into_iter()
                .filter_map(|(on, name)| on.then_some(name))
                .collect();
                format!("[{}]", names.join(", "))
            });
            manifest.push(format!(
                "{{\"source\": {}, \"output\": {}, \"streams\": [{}], \"dropped_streams\": [{}], \"keep\": {}}}",
                json_string(&path.display().to_string()),
                json_string(&output_path.display().to_string()),
                streams.join(", "),
                dropped.join(", "),
                keep,
            ));
        }
    }
    for name in REQUIRED {
        if generated.contains(&format!("generated {name}")) {
            assert!(done.contains(*name), "{name} was not remuxed");
        }
    }
    if let Some(out_dir) = &out_dir {
        std::fs::write(
            Path::new(out_dir).join("manifest.json"),
            format!("[\n{}\n]\n", manifest.join(",\n")),
        )
        .unwrap();
    }
}

/// `left_out_covers` takes cover pictures out of the copied item lists: a
/// `data` box of an item that keeps another, an item that keeps none (an
/// `ilst` item, or a QuickTime keyed one), each listed as dropped; every
/// other box is copied as stored. An offset that starts no `data` value
/// fails before anything is written. A box over 1 MiB is read without its
/// pictures, with the same output.
#[test]
fn left_out_covers_leave_the_copied_item_lists() {
    for padding in [0, 1_100_000] {
        covers_leave_the_item_lists(padding);
    }
}

fn covers_leave_the_item_lists(padding: usize) {
    let picture = |head: &[u8]| cat(&[head.to_vec(), vec![0; padding]]);
    let data = |kind: u32, value: &[u8]| bx(b"data", &cat(&[u32s(&[kind, 0]), value.to_vec()]));
    let (jpeg, png, art) = (
        data(13, &picture(&[0xFF, 0xD8, 1])),
        data(14, &picture(&[0x89, b'P', 2])),
        data(13, &picture(&[0xFF, 0xD8, 3])),
    );
    let title = bx(b"\xa9nam", &data(1, b"title"));
    let udta = bx(
        b"udta",
        &full(
            b"meta",
            0,
            0,
            &cat(&[
                full(b"hdlr", 0, 0, b"\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0"),
                bx(
                    b"ilst",
                    &cat(&[
                        title.clone(),
                        bx(b"covr", &cat(&[jpeg.clone(), png.clone()])),
                    ]),
                ),
            ]),
        ),
    );
    let key = "com.apple.quicktime.artwork";
    let keys = cat(&[
        u32s(&[0, 1, key.len() as u32 + 8]),
        b"mdta".to_vec(),
        key.as_bytes().to_vec(),
    ]);
    let meta = bx(
        b"meta",
        &cat(&[
            full(b"hdlr", 0, 0, b"\0\0\0\0mdta\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            bx(b"keys", &keys),
            bx(b"ilst", &bx(&1u32.to_be_bytes(), &art)),
        ]),
    );
    let mut f = file(vec![video(10, 5), aac(10, false)]);
    f.moov_extra = vec![udta, meta];
    let source = build(&f);
    let value =
        |data: &[u8]| source.windows(data.len()).position(|w| w == data).unwrap() as u64 + 16;
    let contains = |output: &[u8], needle: &[u8]| output.windows(needle.len()).any(|w| w == needle);
    let left_out = |offsets: Vec<u64>| {
        remux(
            &source,
            &RemuxOptions {
                left_out_covers: offsets,
                ..RemuxOptions::default()
            },
        )
    };

    let (summary, output) = left_out(vec![value(&jpeg)]).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert!(contains(&output, &bx(b"covr", &png)) && contains(&output, &title));
    assert!(!contains(&output, &jpeg) && contains(&output, &art));
    assert_eq!(paths(&summary), ["moov/udta/meta/ilst/covr/data"]);
    assert_eq!(summary.dropped_boxes[0].offset, value(&jpeg) - 16);
    assert_eq!(summary.dropped_boxes[0].reason, BoxDropReason::NotCarried);

    let (summary, output) = left_out(vec![value(&art), value(&png), value(&jpeg)]).unwrap();
    assert_round_trip(&source, &output, &summary);
    assert!(contains(&output, &bx(b"ilst", &title)) && contains(&output, &bx(b"keys", &keys)));
    assert!(!contains(&output, &jpeg) && !contains(&output, &png) && !contains(&output, &art));
    assert_eq!(summary.dropped_boxes.len(), 2);
    assert_eq!(paths(&summary)[0], "moov/udta/meta/ilst/covr");

    let (_, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(contains(&output, &jpeg) && contains(&output, &png) && contains(&output, &art));
    for offsets in [vec![value(&jpeg) + 1], vec![0]] {
        assert!(matches!(
            left_out(offsets),
            Err(ExtractError::Source(Error::NoSuchTrack))
        ));
    }
}

/// The item list of a `udta` box with these items.
fn listed(items: &[Vec<u8>]) -> Vec<u8> {
    let handler = full(b"hdlr", 0, 0, b"\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0");
    let list = bx(b"ilst", &cat(items));
    bx(b"udta", &full(b"meta", 0, 0, &cat(&[handler, list])))
}

fn with_movie_boxes(extra: Vec<Vec<u8>>) -> Vec<u8> {
    let mut f = file(vec![video(10, 5), aac(10, false)]);
    f.moov_extra = extra;
    build(&f)
}

/// An output holds 16 MiB of pictures from boxes over 1 MiB, in their order,
/// and every tag beside them.
#[test]
fn covers_past_the_limit_leave_the_tags() {
    let data = |value: Vec<u8>| bx(b"data", &cat(&[u32s(&[13, 0]), value]));
    let cover = |mark: u8, size: usize| bx(b"covr", &data(vec![mark; size]));
    let title = bx(b"\xa9nam", &data(b"title".to_vec()));
    let comment = bx(b"\xa9cmt", &data(vec![b'c'; 2 << 20]));
    let (most, more) = (cover(1, 15 << 20), cover(2, (1 << 20) + 1));
    let last = cover(3, 1 << 20);
    let items = [
        most.clone(),
        title.clone(),
        more.clone(),
        last.clone(),
        comment.clone(),
    ];
    let source = with_movie_boxes(vec![listed(&items)]);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert_round_trip(&source, &output, &summary);
    let kept = listed(&[most, title, last, comment]);
    assert!(output.windows(kept.len()).any(|w| w == kept));
    assert_eq!(paths(&summary), ["moov/udta/meta/ilst/covr"]);
    let gone = &summary.dropped_boxes[0];
    let at = source.windows(more.len()).position(|w| w == more).unwrap();
    assert_eq!((gone.offset, gone.size), (at as u64, more.len() as u64));
    assert_eq!(gone.reason, BoxDropReason::TooLarge);
}

/// Only the pictures that stay count against the 16 MiB.
#[test]
fn a_left_out_cover_takes_no_room() {
    let cover = |mark: u8| {
        let value = cat(&[u32s(&[13, 0]), vec![mark; 10 << 20]]);
        bx(b"covr", &bx(b"data", &value))
    };
    let source = with_movie_boxes(vec![listed(&[cover(1), cover(2)])]);
    let at = source.windows(64).position(|w| w == [1; 64]).unwrap();
    let options = RemuxOptions {
        left_out_covers: vec![at as u64],
        ..RemuxOptions::default()
    };
    let (_, output) = remux(&source, &options).unwrap();
    let kept = listed(&[cover(2)]);
    assert!(output.windows(kept.len()).any(|w| w == kept));
}

/// What one metadata box takes of the limits does not depend on another, and all
/// of them together stay within what a copy holds.
#[test]
fn metadata_boxes_are_read_one_by_one() {
    let data = |value: Vec<u8>| bx(b"data", &cat(&[u32s(&[13, 0]), value]));
    let cover = |mark: u8, size: usize| bx(b"covr", &data(vec![mark; size]));
    let text = |size: usize| bx(b"\xa9cmt", &data(vec![b'c'; size]));
    let has = |output: &[u8], wanted: &[u8]| output.windows(wanted.len()).any(|w| w == wanted);

    // The first is given up for its text, and its pictures take no room.
    let last = listed(&[cover(2, 15 << 20)]);
    let source = with_movie_boxes(vec![
        listed(&[cover(1, 15 << 20), text(17 << 20)]),
        last.clone(),
    ]);
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(has(&output, &last) && summary.uncopied_metadata.len() == 1);

    // Together their text is over the limit.
    let boxes = [1, 2].map(|mark| listed(&[cover(mark, 1_100_000), text(9 << 20)]));
    let source = with_movie_boxes(boxes.to_vec());
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(has(&output, &boxes[0]) && !has(&output, &boxes[1]));
    assert_eq!(summary.uncopied_metadata.len(), 1);

    // A picture is found in the second as in the first.
    let boxes = [1, 2].map(|mark| listed(&[cover(mark, 1_100_000), cover(mark + 2, 65_537)]));
    let source = with_movie_boxes(boxes.to_vec());
    let at = source.windows(64).position(|w| w == [2; 64]).unwrap() as u64;
    let options = RemuxOptions {
        left_out_covers: vec![at],
        ..RemuxOptions::default()
    };
    let (_, output) = remux(&source, &options).unwrap();
    assert!(has(&output, &boxes[0]) && has(&output, &listed(&[cover(4, 65_537)])));
}

/// A track's metadata has no cover pictures of streams, so it stays as it is.
#[test]
fn a_track_with_a_large_picture_keeps_it() {
    let value = cat(&[u32s(&[13, 0]), vec![6; 1_100_000]]);
    let kept = listed(&[bx(b"covr", &bx(b"data", &value))]);
    let plain = build(&file(vec![video(10, 5), aac(10, false)]));
    let at = plain.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let trak = plain.windows(4).position(|w| w == b"trak").unwrap() - 4;
    let size = |at: usize| u32::from_be_bytes(plain[at..at + 4].try_into().unwrap());
    let end = trak + size(trak) as usize;
    let mut source = cat(&[plain[..end].to_vec(), kept.clone(), plain[end..].to_vec()]);
    for at in [at, trak] {
        let size = size(at) + kept.len() as u32;
        source[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
    assert!(output.windows(kept.len()).any(|w| w == kept));
    assert!(summary.uncopied_metadata.is_empty());
}

#[test]
fn an_empty_metadata_box_beside_a_large_cover_is_copied() {
    let value = cat(&[u32s(&[13, 0]), vec![6; 1_100_000]]);
    let list = listed(&[bx(b"covr", &bx(b"data", &value))]);
    let source = with_movie_boxes(vec![bx(
        b"udta",
        &cat(&[list[8..].to_vec(), bx(b"meta", &[])]),
    )]);
    let (_, output) = remux(&source, &RemuxOptions::default()).unwrap();
    let kept = &source[source.windows(4).position(|w| w == b"udta").unwrap()..][..list.len() + 4];
    assert!(output.windows(kept.len()).any(|w| w == kept));
}

/// A cover in a metadata box past the most that a copy holds is named, and is no
/// reason to refuse the copy.
#[test]
fn covers_past_the_last_copied_box_are_named() {
    for (size, boxes, copied) in [
        (1_100_000, 63, true),
        (1_100_000, 64, false),
        (64, 66, false),
    ] {
        let value = cat(&[u32s(&[13, 0]), vec![6; size]]);
        let list = listed(&[bx(b"covr", &bx(b"data", &value))]);
        let mut children = vec![bx(b"udta", &[]); boxes];
        children.push(list.clone());
        let source = with_movie_boxes(children);
        let at = source.windows(64).position(|w| w == [6; 64]).unwrap() as u64;
        let (summary, output) = remux(&source, &RemuxOptions::default()).unwrap();
        assert_eq!(output.windows(list.len()).any(|w| w == list), copied);
        let named = summary.uncopied_metadata.iter().any(|b| b.contains(&at));
        assert_eq!(named, !copied);
        let options = RemuxOptions {
            left_out_covers: vec![at],
            ..RemuxOptions::default()
        };
        let (_, output) = remux(&source, &options).unwrap();
        assert!(!output.windows(64).any(|w| w == [6; 64]));
    }
}

/// The writer marks the pictures of a large box with types that no file uses.
/// A file that uses them is copied as it is.
#[test]
fn boxes_with_the_types_of_markers_are_copied() {
    let data = |value: Vec<u8>| bx(b"data", &cat(&[u32s(&[13, 0]), value]));
    let marker = || bx(&[0xFF, 0, 0, 0], &[7; 8]);
    let marked = |size: usize| bx(b"covr", &cat(&[data(vec![5; size]), marker()]));
    let large = listed(&[bx(b"covr", &data(vec![6; 1_100_000]))]);
    for extra in [
        vec![listed(&[marked(3)])],
        vec![listed(&[marked(1_100_000)])],
        vec![listed(&[marked(1_100_000)]), large],
        vec![listed(&[
            bx(b"\xa9nam", &[data(vec![4; 3]), marker()].concat()),
            bx(b"covr", &data(vec![6; 1_100_000])),
        ])],
    ] {
        let source = with_movie_boxes(extra.clone());
        let (_, output) = remux(&source, &RemuxOptions::default()).unwrap();
        for wanted in extra {
            assert!(output.windows(wanted.len()).any(|w| w == wanted));
        }
    }
}
