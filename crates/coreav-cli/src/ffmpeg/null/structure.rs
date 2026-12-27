//! The boxes of an MP4 or MOV file (ISO/IEC 14496-12, 14496-14 and 14496-15,
//! and the QuickTime File Format): every one has to be known, in its place,
//! and to hold what common writers put there. The other readers take what they
//! can use of a file, so this one decides whether anything in it is left over.
//! `docs/design/null-output.md` lists every field.

use coreav_isobmff::{Error, Source};

/// The largest box other than media data that is read.
const MAX_BOX: u64 = 256 << 20;
/// No file lasts this long, at any time scale.
const MAX_TIME: u64 = 1 << 48;

type Kind = [u8; 4];
/// What is wrong, if anything.
type Checked<T = ()> = Result<T, &'static str>;

const CUT: &str = "a box that is cut or too long";
const VALUE: &str = "a box with an unusual value";
const DISAGREE: &str = "sample tables that contradict each other";

/// A field of a box.
enum Field<'a> {
    /// These bytes.
    Is(&'a [u8]),
    /// One of these, which have the same length.
    In(&'a [&'a [u8]]),
    /// A number of so many bytes, between two others.
    Number(usize, u64, u64),
    /// So many bytes of any value, which cannot matter to the result.
    Unread(usize),
}
use Field::{In, Is, Number, Unread};

const ZEROS: &[u8] = &[0; 24];
const ONE: &[u8] = &[0, 1, 0, 0];
/// A time scale. FFmpeg takes one of 32 bits for a negative number.
const CLOCK: Field = Number(4, 1, i32::MAX as u64);

fn zeros(length: usize) -> Field<'static> {
    Is(ZEROS.get(..length).unwrap_or(ZEROS))
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, &byte| n << 8 | u64::from(byte))
}

fn require(holds: bool, what: &'static str) -> Checked {
    if holds { Ok(()) } else { Err(what) }
}

/// Checks the fields at the start of `body` and returns what follows them.
fn read<'a>(mut body: &'a [u8], fields: &[Field]) -> Checked<&'a [u8]> {
    for field in fields {
        let length = match field {
            Is(bytes) => bytes.len(),
            In(values) => values.first().map_or(0, |value| value.len()),
            Number(length, ..) | Unread(length) => *length,
        };
        let (found, rest) = body.split_at_checked(length).ok_or(CUT)?;
        require(
            match field {
                Is(bytes) => found == *bytes,
                In(values) => values.contains(&found),
                Number(_, from, to) => (*from..=*to).contains(&number(found)),
                Unread(_) => true,
            },
            VALUE,
        )?;
        body = rest;
    }
    Ok(body)
}

/// Checks the fields of `body`, which holds nothing else.
fn exact(body: &[u8], fields: &[Field]) -> Checked {
    require(read(body, fields)?.is_empty(), CUT)
}

/// The rows of a table, each of these fields, after their count.
fn rows<'a>(
    table: &'a [u8],
    fields: &[Field],
    width: usize,
) -> Checked<std::slice::ChunksExact<'a, u8>> {
    let (count, body) = table.split_at_checked(4).ok_or(CUT)?;
    require(
        number(count).checked_mul(width as u64) == Some(body.len() as u64),
        "a table of another length than its count",
    )?;
    let rows = body.chunks_exact(width);
    rows.clone().try_for_each(|row| exact(row, fields))?;
    Ok(rows)
}

/// The number in `length` bytes of `row`, which was checked to hold them.
fn at(row: &[u8], from: usize, length: usize) -> u64 {
    row.get(from..from + length).map_or(0, number)
}

/// How often a box may appear in its container.
#[derive(Clone, Copy)]
enum Count {
    One,
    Optional,
    Any,
}
use Count::{Any, One, Optional};

/// The boxes that a container may hold, in the order in which known writers
/// put them there. One that they put in different places is there twice.
struct Known<'a> {
    kinds: &'a [(&'a Kind, Count)],
    /// Only the first one that a container must hold has a fixed place.
    loose: bool,
}

/// The boxes that fill `data`, apart from free space. QuickTime may end them
/// with a zero of four bytes.
fn boxes<'a>(data: &'a [u8], known: &Known) -> Checked<Vec<(Kind, &'a [u8])>> {
    let (mut found, mut rest, mut last) = (Vec::new(), data, 0);
    while !matches!(rest, [] | [0, 0, 0, 0]) {
        let (kind, body, after) = next(rest)?;
        rest = after;
        if &kind == b"free" {
            continue;
        }
        let mut places = (0..).zip(known.kinds).filter(|(_, (k, _))| **k == kind);
        let first = places.clone().next().ok_or("an unexpected box")?;
        if known.loose {
            let free = !found.is_empty() || optional(known, first.0);
            require(free, "a box out of its order")?;
        } else {
            let next = places.find(|(place, _)| *place >= last);
            last = next.ok_or("a box out of its order")?.0;
        }
        found.push((kind, body));
    }
    for (kind, count) in known.kinds {
        let times = found.iter().filter(|(other, _)| other == *kind).count();
        require(
            match count {
                One => times == 1,
                Optional => times <= 1,
                Any => true,
            },
            "a box that is missing or repeated",
        )?;
    }
    Ok(found)
}

/// Whether every box before `place` may be left out.
fn optional(known: &Known, place: usize) -> bool {
    let mut before = known.kinds.iter().take(place);
    before.all(|(_, count)| !matches!(count, One))
}

/// The first box of `data` and what follows it. A size of 0 or 1 is for boxes
/// of the file, not of a container.
fn next(data: &[u8]) -> Checked<(Kind, &[u8], &[u8])> {
    let size = number(data.get(..4).ok_or(CUT)?) as usize;
    let kind = data.get(4..8).and_then(|kind| kind.try_into().ok());
    let body = data.get(8..size).ok_or(CUT)?;
    Ok((kind.ok_or(CUT)?, body, data.get(size..).ok_or(CUT)?))
}

fn child<'a>(boxes: &[(Kind, &'a [u8])], kind: &Kind) -> Option<&'a [u8]> {
    let found = boxes.iter().find(|(found, _)| found == kind);
    found.map(|(_, body)| *body)
}

fn only<'a>(boxes: &[(Kind, &'a [u8])], kind: &Kind) -> Checked<&'a [u8]> {
    child(boxes, kind).ok_or("a box that is missing or repeated")
}

/// The bytes of a time in a box whose version is 0 or 1.
fn wide(body: &[u8]) -> Checked<usize> {
    match body.first() {
        Some(0) => Ok(4),
        Some(1) => Ok(8),
        _ => Err("an unknown version or flag"),
    }
}

/// Checks the file.
pub(super) fn fault<S: Source>(file: &mut S, size: u64) -> Result<Option<&'static str>, Error> {
    let mut start = 0u64;
    let (mut named, mut indexed, mut filled) = (false, false, false);
    while start < size {
        let mut head = [0u8; 16];
        let have = (size - start).min(16) as usize;
        file.read_exact_at(start, head.get_mut(..have).unwrap_or_default())?;
        let kind = [head[4], head[5], head[6], head[7]];
        let (header, length) = match at(&head, 0, 4) {
            0 if &kind == b"mdat" => (8, size - start),
            1 => (16, at(&head, 8, 8)),
            short => (8, short),
        };
        if length < header || length > size - start || have < 8 {
            return Ok(Some(CUT));
        }
        let expected = match &kind {
            b"ftyp" => start == 0,
            b"moov" => named && !indexed,
            b"mdat" | b"free" | b"skip" | b"wide" => named,
            // A file in fragments has a whole other index.
            _ => false,
        };
        if !expected {
            return Ok(Some("an unexpected box"));
        }
        filled |= &kind == b"mdat";
        if matches!(&kind, b"ftyp" | b"moov") {
            if length > MAX_BOX {
                return Ok(Some("a very large box"));
            }
            let mut body = vec![0; (length - header) as usize];
            file.read_exact_at(start + header, &mut body)?;
            let checked = if &kind == b"ftyp" {
                named = true;
                brands(&body)
            } else {
                indexed = true;
                movie(&body)
            };
            if let Err(fault) = checked {
                return Ok(Some(fault));
            }
        }
        start += length;
    }
    Ok((!indexed || !filled).then_some("no index or no media data"))
}

fn brands(body: &[u8]) -> Checked {
    const BRANDS: &[&[u8]] = &[
        b"isom", b"iso2", b"iso4", b"iso5", b"iso6", b"mp41", b"mp42", b"avc1", b"qt  ", b"M4A ",
        b"M4V ", b"3gp4", b"3gp6", b"3g2a", b"3g2b", b"f4v ",
    ];
    let compatible = read(body, &[In(BRANDS), Unread(4)])?;
    require(compatible.len() % 4 == 0, CUT)
}

/// The matrix of a track: a picture that is not turned, or by a quarter, half
/// or three quarters, and perhaps mirrored.
fn matrix(body: &[u8]) -> Checked<&[u8]> {
    const UNIT: Field = In(&[&[0; 4], ONE, &[0xff, 0xff, 0, 0]]);
    let rest = read(
        body,
        &[
            UNIT,
            UNIT,
            zeros(4),
            UNIT,
            UNIT,
            zeros(4),
            Unread(8),
            Is(&[0x40, 0, 0, 0]),
        ],
    )?;
    let set = |from| at(body, from, 4) != 0;
    let turned = (set(0), set(4), set(12), set(16));
    require(
        matches!(
            turned,
            (true, false, false, true) | (false, true, true, false)
        ),
        VALUE,
    )?;
    Ok(rest)
}

fn movie(moov: &[u8]) -> Checked {
    let children = boxes(
        moov,
        &Known {
            kinds: &[(b"mvhd", One), (b"trak", Any), (b"udta", Optional)],
            loose: false,
        },
    )?;
    let header = only(&children, b"mvhd")?;
    let wide = wide(header)?;
    let shape = read(
        header,
        &[
            Unread(1),
            zeros(3),
            Unread(2 * wide),
            CLOCK,
            Number(wide, 0, MAX_TIME),
            Is(ONE),
            Is(&[1, 0]),
            zeros(10),
        ],
    )?;
    exact(matrix(shape)?, &[zeros(24), Unread(4)])?;
    if let Some(data) = child(&children, b"udta") {
        user_data(data)?;
    }
    // The reader has found a track, and no number twice.
    let mut tracks = children.iter().filter(|(kind, _)| kind == b"trak");
    tracks.try_for_each(|(_, body)| track(body))
}

/// User data: iTunes metadata, or QuickTime's strings.
fn user_data(data: &[u8]) -> Checked {
    let mut rest = data;
    while !matches!(rest, [] | [0, 0, 0, 0]) {
        let (kind, body, after) = next(rest)?;
        rest = after;
        match &kind {
            b"meta" => metadata(read(body, &[zeros(4)])?)?,
            // The name of a track: text.
            b"name" => {}
            [0xa9, ..] => {
                let mut strings = body;
                while !strings.is_empty() {
                    let length = at(strings, 0, 2) as usize;
                    strings = strings.get(4 + length..).ok_or(CUT)?;
                }
            }
            _ => return Err("an unexpected box"),
        }
    }
    Ok(())
}

fn metadata(data: &[u8]) -> Checked {
    let children = boxes(
        data,
        &Known {
            kinds: &[(b"hdlr", One), (b"ilst", One)],
            loose: false,
        },
    )?;
    handler(only(&children, b"hdlr")?, &[b"mdir"])?;
    let mut items = only(&children, b"ilst")?;
    while !items.is_empty() {
        let (kind, body, after) = next(items)?;
        items = after;
        let named = match &kind {
            b"----" => One,
            [0xa9, ..]
            | b"aART"
            | b"cpil"
            | b"cprt"
            | b"desc"
            | b"disk"
            | b"hdvd"
            | b"keyw"
            | b"ldes"
            | b"pgap"
            | b"stik"
            | b"trkn"
            | b"tven"
            | b"tves"
            | b"tvnn"
            | b"tvsh"
            | b"tvsn" => Any,
            _ => return Err("an unexpected box"),
        };
        let kinds: &[_] = match named {
            One => &[(b"mean", One), (b"name", One), (b"data", One)],
            _ => &[(b"data", One)],
        };
        let parts = boxes(
            body,
            &Known {
                kinds,
                loose: false,
            },
        )?;
        for (part, body) in parts {
            if &part != b"data" {
                read(body, &[zeros(4)])?;
                continue;
            }
            let value = read(body, &[zeros(3), In(&[&[0], &[1], &[21]]), zeros(4)])?;
            let numbers = matches!(&kind, b"disk" | b"trkn");
            require(
                match body.get(3) {
                    Some(0) => numbers && matches!(value.len(), 6 | 8),
                    Some(1) => !numbers,
                    _ => !numbers && matches!(value.len(), 1 | 2 | 4),
                },
                VALUE,
            )?;
        }
    }
    Ok(())
}

/// A handler of one of `kinds`, before its name.
fn handler(body: &[u8], kinds: &[&[u8]]) -> Checked {
    read(
        body,
        &[
            zeros(4),
            In(&[&[0; 4], b"mhlr", b"dhlr"]),
            In(kinds),
            In(&[&[0; 4], b"appl"]),
            zeros(4),
            Unread(4),
        ],
    )?;
    Ok(())
}

fn track(body: &[u8]) -> Checked {
    let children = boxes(
        body,
        &Known {
            kinds: &[
                (b"tkhd", One),
                (b"tapt", Optional),
                (b"edts", Optional),
                (b"mdia", One),
                (b"tapt", Optional),
                (b"udta", Optional),
            ],
            loose: false,
        },
    )?;
    let header = only(&children, b"tkhd")?;
    let wide = wide(header)?;
    let shape = read(
        header,
        &[
            Unread(1),
            // Enabled, and in the movie, its preview or its poster.
            In(&[&[0, 0, 1], &[0, 0, 3], &[0, 0, 7], &[0, 0, 15]]),
            Unread(2 * wide),
            Number(4, 1, u32::MAX as u64),
            zeros(4),
            Number(wide, 0, MAX_TIME),
            zeros(10),
            Unread(2),
            In(&[&[0, 0], &[1, 0]]),
            zeros(2),
        ],
    )?;
    exact(matrix(shape)?, &[Unread(8)])?;
    if let Some(apertures) = child(&children, b"tapt") {
        let kinds = &[(b"clef", One), (b"prof", One), (b"enof", One)];
        let known = Known {
            kinds,
            loose: false,
        };
        for (_, body) in boxes(apertures, &known)? {
            exact(body, &[zeros(4), Unread(8)])?;
        }
    }
    if let Some(edits) = child(&children, b"edts") {
        let (kind, list, after) = next(edits)?;
        require(&kind == b"elst" && after.is_empty(), "an unexpected box")?;
        edit_list(list)?;
    }
    if let Some(data) = child(&children, b"udta") {
        user_data(data)?;
    }
    media(only(&children, b"mdia")?)
}

fn edit_list(list: &[u8]) -> Checked {
    let wide = wide(list)?;
    let table = read(list, &[Unread(1), zeros(3)])?;
    let rows = rows(table, &[Unread(2 * wide), Is(ONE)], 2 * wide + 4)?;
    require(rows.len() > 0, "a table without a row")?;
    let empty = u64::MAX >> (64 - 8 * wide);
    for row in rows {
        let (duration, start) = (at(row, 0, wide), at(row, wide, wide));
        let most = MAX_TIME.min(empty >> 1);
        require(duration <= MAX_TIME, VALUE)?;
        require(start == empty || start <= most, VALUE)?;
    }
    Ok(())
}

fn media(body: &[u8]) -> Checked {
    let children = boxes(
        body,
        &Known {
            kinds: &[(b"mdhd", One), (b"hdlr", One), (b"minf", One)],
            loose: false,
        },
    )?;
    let header = only(&children, b"mdhd")?;
    let wide = wide(header)?;
    exact(
        header,
        &[
            Unread(1),
            zeros(3),
            Unread(2 * wide),
            CLOCK,
            Number(wide, 0, MAX_TIME),
            Number(2, 0, 0x7fff),
            zeros(2),
        ],
    )?;
    let kind = only(&children, b"hdlr")?;
    handler(kind, &[b"vide", b"soun"])?;
    let video = kind.get(8..12) == Some(b"vide");
    let first = if video { b"vmhd" } else { b"smhd" };
    let children = boxes(
        only(&children, b"minf")?,
        &Known {
            kinds: &[
                (first, One),
                (b"hdlr", Optional),
                (b"dinf", One),
                (b"stbl", One),
            ],
            loose: false,
        },
    )?;
    let shown = only(&children, first)?;
    if video {
        const COPY: &[u8] = &[0; 8];
        const DITHER: &[u8] = &[0, 0x40, 0x80, 0, 0x80, 0, 0x80, 0];
        exact(shown, &[Is(&[0, 0, 0, 1]), In(&[COPY, DITHER])])?;
    } else {
        exact(shown, &[zeros(8)])?;
    }
    if let Some(data) = child(&children, b"hdlr") {
        handler(data, &[b"url ", b"alis"])?;
    }
    // The media data is in this file.
    let (kind, locations, after) = next(only(&children, b"dinf")?)?;
    require(&kind == b"dref" && after.is_empty(), "an unexpected box")?;
    let entry = read(locations, &[zeros(4), Is(&[0, 0, 0, 1])])?;
    let (kind, location, after) = next(entry)?;
    require(
        matches!(&kind, b"url " | b"alis") && location == [0, 0, 0, 1] && after.is_empty(),
        "media data in another place",
    )?;
    tables(only(&children, b"stbl")?, video)
}

/// The sample tables of a track (8.6.1, 8.7 and 8.9), which have to count the
/// same samples and chunks.
fn tables(body: &[u8], video: bool) -> Checked {
    const COUNT: Field = Number(4, 1, u32::MAX as u64);
    let children = boxes(
        body,
        &Known {
            kinds: &[
                (b"stsd", One),
                (b"stts", One),
                (b"ctts", Optional),
                (b"cslg", Optional),
                (b"stss", Optional),
                (b"sdtp", Optional),
                (b"stsc", One),
                (b"stsz", One),
                (b"stco", Optional),
                (b"co64", Optional),
                (b"sgpd", Optional),
                (b"sbgp", Optional),
            ],
            // Writers differ in the order of the tables.
            loose: true,
        },
    )?;
    let plain = |kind| read(only(&children, kind)?, &[zeros(4)]);
    let entry = read(plain(b"stsd")?, &[Is(&[0, 0, 0, 1])])?;
    let (kind, entry, after) = next(entry)?;
    require(after.is_empty(), CUT)?;
    match (&kind, video) {
        (b"avc1" | b"avc3", true) => video_entry(entry)?,
        (b"mp4a", false) => audio_entry(entry)?,
        _ => return Err("an unexpected box"),
    }
    let sizes = plain(b"stsz")?;
    let samples = at(sizes, 4, 4);
    if at(sizes, 0, 4) == 0 {
        let _ = rows(sizes.get(4..).ok_or(CUT)?, &[Unread(4)], 4)?;
    } else {
        require(sizes.len() == 8, CUT)?;
    }
    require(samples > 0, "a track without samples")?;
    let chunks = match (child(&children, b"stco"), child(&children, b"co64")) {
        (Some(table), None) => rows(read(table, &[zeros(4)])?, &[Unread(4)], 4)?.len(),
        (None, Some(table)) => rows(read(table, &[zeros(4)])?, &[Unread(8)], 8)?.len(),
        _ => return Err("a box that is missing or repeated"),
    };
    let durations = rows(plain(b"stts")?, &[COUNT, Number(4, 0, i32::MAX as u64)], 8)?;
    let counted = |rows: std::slice::ChunksExact<u8>| rows.map(|row| at(row, 0, 4)).sum::<u64>();
    require(counted(durations) == samples, DISAGREE)?;
    if let Some(table) = child(&children, b"ctts") {
        wide(table)?;
        let table = read(table, &[Unread(1), zeros(3)])?;
        let shifts = rows(table, &[COUNT, Unread(4)], 8)?;
        require(counted(shifts) == samples, DISAGREE)?;
    }
    if let Some(shifts) = child(&children, b"cslg") {
        exact(shifts, &[zeros(4), Unread(20)])?;
    }
    if let Some(table) = child(&children, b"stss") {
        let mut last = 0;
        for row in rows(read(table, &[zeros(4)])?, &[COUNT], 4)? {
            let sample = at(row, 0, 4);
            require(last < sample && sample <= samples, DISAGREE)?;
            last = sample;
        }
    }
    if let Some(table) = child(&children, b"sdtp") {
        let marks = read(table, &[zeros(4)])?;
        require(marks.len() as u64 == samples, DISAGREE)?;
    }
    // Runs of chunks: the first one, its samples and their description.
    let runs = rows(plain(b"stsc")?, &[COUNT, COUNT, Is(&[0, 0, 0, 1])], 12)?;
    let firsts: Vec<u64> = runs.clone().map(|run| at(run, 0, 4)).collect();
    let ends = firsts.iter().skip(1).copied().chain([chunks as u64 + 1]);
    let mut mapped = 0u64;
    for ((run, &from), to) in runs.zip(&firsts).zip(ends) {
        require(from < to, DISAGREE)?;
        let more = (to - from).checked_mul(at(run, 4, 4)).ok_or(DISAGREE)?;
        mapped = mapped.checked_add(more).ok_or(DISAGREE)?;
    }
    require(firsts.first() == Some(&1) && mapped == samples, DISAGREE)?;
    // How many samples before a point audio decoding has to start.
    match (child(&children, b"sgpd"), child(&children, b"sbgp")) {
        (None, None) => Ok(()),
        (Some(described), Some(grouped)) => {
            let version = [1, 0, 0, 0];
            let head = [Is(&version), Is(b"roll"), Is(&[0, 0, 0, 2])];
            let described = rows(read(described, &head)?, &[Unread(2)], 2)?.len() as u64;
            let grouped = read(grouped, &[zeros(4), Is(b"roll")])?;
            let grouped = rows(grouped, &[COUNT, Number(4, 0, described)], 8)?;
            require(counted(grouped) <= samples, DISAGREE)
        }
        _ => Err("a box that is missing or repeated"),
    }
}

/// What starts a sample entry (8.5.2): six zeros and the only data reference.
const ENTRY: Field = Is(&[0, 0, 0, 0, 0, 0, 0, 1]);

/// The box that marks a file for iPods and iPhones, which FFmpeg writes to
/// `.m4v`.
const IPOD: &[u8] = &[
    0x6b, 0x68, 0x40, 0xf2, 0x5f, 0x24, 0x4f, 0xc5, 0xba, 0x39, 0xa5, 0x1b, 0xcf, 0x03, 0x23, 0xf3,
];

fn video_entry(body: &[u8]) -> Checked {
    const SIDE: Field = Number(2, 1, 8192);
    const DOTS: Field = Is(&[0, 0x48, 0, 0]);
    let rest = read(
        body,
        &[
            ENTRY,
            zeros(4),
            Unread(12),
            SIDE,
            SIDE,
            DOTS,
            DOTS,
            zeros(4),
            Is(&[0, 1]),
            Number(1, 0, 31),
            Unread(31),
            // 24 bits for a pixel, without a palette.
            Is(&[0, 24]),
            Is(&[0xff, 0xff]),
        ],
    )?;
    let children = boxes(
        rest,
        &Known {
            kinds: &[
                (b"btrt", Optional),
                (b"avcC", One),
                (b"colr", Optional),
                (b"pasp", Optional),
                (b"fiel", Optional),
                (b"chrm", Optional),
                (b"uuid", Optional),
            ],
            loose: true,
        },
    )?;
    for (kind, body) in &children {
        const SHAPE: Field = Number(4, 1, 65535);
        match kind {
            b"btrt" => exact(body, &[Unread(12)])?,
            b"pasp" => exact(body, &[SHAPE, SHAPE])?,
            b"fiel" => exact(body, &[Is(&[1, 0])])?,
            b"chrm" => exact(body, &[zeros(2)])?,
            b"uuid" => exact(body, &[Is(IPOD), zeros(4)])?,
            b"colr" => {
                let range = read(
                    body,
                    &[
                        In(&[b"nclx", b"nclc"]),
                        In(&[&[0, 1], &[0, 2], &[0, 5], &[0, 6], &[0, 9]]),
                        In(&[&[0, 1], &[0, 2], &[0, 6], &[0, 13], &[0, 16], &[0, 18]]),
                        In(&[&[0, 1], &[0, 2], &[0, 5], &[0, 6], &[0, 9]]),
                    ],
                )?;
                match body.first_chunk() {
                    Some(b"nclx") => exact(range, &[In(&[&[0], &[0x80]])])?,
                    _ => exact(range, &[])?,
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn audio_entry(body: &[u8]) -> Checked {
    const NUMBER: Field = Number(4, 0, 0xffff);
    let mut rest = read(
        body,
        &[
            ENTRY,
            In(&[&[0, 0], &[0, 1]]),
            zeros(6),
            Number(2, 1, 8),
            Is(&[0, 16]),
            In(&[&[0, 0], &[0xff, 0xfe]]),
            zeros(2),
            Unread(2),
            zeros(2),
        ],
    )?;
    let quicktime = at(body, 8, 2) == 1;
    if quicktime {
        // Four more values, of which the first is the samples of a packet.
        rest = read(rest, &[Is(&[0, 0, 4, 0]), NUMBER, NUMBER, NUMBER])?;
    }
    let first = if quicktime { b"wave" } else { b"esds" };
    let mut children = boxes(
        rest,
        &Known {
            kinds: &[
                (first, One),
                (b"chan", Optional),
                (b"btrt", Optional),
                (b"sbtd", Optional),
            ],
            loose: false,
        },
    )?;
    for (kind, body) in &children {
        match kind {
            b"btrt" => exact(body, &[Unread(12)])?,
            b"chan" => exact(
                body,
                &[
                    zeros(4),
                    // Mono and stereo.
                    In(&[&[0, 0x64, 0, 1], &[0, 0x65, 0, 2]]),
                    zeros(8),
                ],
            )?,
            b"sbtd" => exact(body, &[zeros(4), Is(b"I16")])?,
            _ => {}
        }
    }
    if quicktime {
        let kinds = &[
            (b"frma", One),
            (b"mp4a", One),
            (b"esds", One),
            (&[0; 4], Optional),
        ];
        let known = Known {
            kinds,
            loose: false,
        };
        children = boxes(only(&children, b"wave")?, &known)?;
        exact(only(&children, b"frma")?, &[Is(b"mp4a")])?;
        exact(only(&children, b"mp4a")?, &[zeros(4)])?;
        exact(child(&children, &[0; 4]).unwrap_or_default(), &[])?;
    }
    let mut data = read(only(&children, b"esds")?, &[zeros(4)])?;
    let stream = descriptor(&mut data, 3)?;
    // The number of the stream, and its priority without another field.
    let mut stream = read(stream, &[Unread(2), Number(1, 0, 31)])?;
    let decoder = descriptor(&mut stream, 4)?;
    // MPEG-4 audio, in an audio stream that goes down, and its bit rates.
    let audio = [Is(&[0x40]), In(&[&[0x14], &[0x15]]), Unread(11)];
    let mut specific = read(decoder, &audio)?;
    let configuration = descriptor(&mut specific, 5)?;
    let layer = descriptor(&mut stream, 6)?;
    require(
        layer == [2] && specific.is_empty() && stream.is_empty() && data.is_empty(),
        "a descriptor that cannot be read",
    )?;
    #[cfg(feature = "aac")]
    require(
        coreav_aac::Config::is_plain(configuration),
        "an unusual AAC configuration",
    )?;
    let _ = configuration;
    Ok(())
}

/// Takes the descriptor `tag` from the start of `data` (ISO/IEC 14496-1
/// 7.2.6 and 8.3.3).
fn descriptor<'a>(data: &mut &'a [u8], tag: u8) -> Checked<&'a [u8]> {
    const BROKEN: &str = "a descriptor that cannot be read";
    require(data.first() == Some(&tag), BROKEN)?;
    let mut length = 0;
    for at in 1..=4 {
        let byte = *data.get(at).ok_or(BROKEN)?;
        length = length << 7 | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            let body = data.get(at + 1..at + 1 + length).ok_or(BROKEN)?;
            *data = data.get(at + 1 + length..).unwrap_or_default();
            return Ok(body);
        }
    }
    Err(BROKEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_is_not_repeated() {
        let kinds: &[(&Kind, Count)] = &[(b"btrt", Optional), (b"pasp", Any)];
        let known = Known { kinds, loose: true };
        let found = |kinds: &[&Kind]| {
            let data: Vec<u8> = kinds
                .iter()
                .flat_map(|kind| [&[0, 0, 0, 8][..], &kind[..]].concat())
                .collect();
            boxes(&data, &known).is_ok()
        };
        assert!(found(&[b"btrt", b"free", b"pasp", b"pasp"]));
        assert!(!found(&[b"btrt", b"btrt"]));
        assert!(!found(&[b"btrt", b"colr"]));
    }

    #[test]
    fn an_edit_lasts_for_a_time_that_a_file_can_have() {
        let list = |duration: u64, start: u64| {
            let (duration, start) = (duration.to_be_bytes(), start.to_be_bytes());
            let head = [&[1, 0, 0, 0][..], &[0, 0, 0, 1]].concat();
            edit_list(&[&head[..], &duration, &start, ONE].concat()).is_ok()
        };
        assert!(list(1000, 0));
        assert!(list(0, u64::MAX));
        assert!(!list(1 << 63, 0));
        assert!(!list(u64::MAX, 0));
        assert!(!list(1000, 1 << 63));
        assert!(!list(1000, i64::MAX as u64));
    }
}
