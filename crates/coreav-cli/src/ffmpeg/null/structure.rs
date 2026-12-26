//! The boxes of an MP4 or MOV file (ISO/IEC 14496-12, 14496-14 and
//! 14496-15): every one has to be known, in its place, and to hold values
//! that the specifications allow. The other readers take what they can use of
//! a file, so this one decides whether anything in it is left over.

use coreav_isobmff::{Error, Source};

/// The largest box other than media data that is read.
const MAX_BOX: u64 = 256 << 20;

type Kind = [u8; 4];
/// What is wrong, if anything.
type Checked<T = ()> = Result<T, &'static str>;

const CUT: &str = "a box that is cut or too long";

/// How often a box may appear in its container.
#[derive(Clone, Copy)]
enum Count {
    One,
    Optional,
    Any,
    Some,
}
use Count::{Any, One, Optional, Some as Several};

fn u16_at(data: &[u8], at: usize) -> Checked<u16> {
    let bytes = data.get(at..at + 2).ok_or(CUT)?;
    Ok(u16::from_be_bytes(bytes.try_into().map_err(|_| CUT)?))
}

fn u32_at(data: &[u8], at: usize) -> Checked<u32> {
    let bytes = data.get(at..at + 4).ok_or(CUT)?;
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| CUT)?))
}

fn u64_at(data: &[u8], at: usize) -> Checked<u64> {
    Ok(u64::from(u32_at(data, at)?) << 32 | u64::from(u32_at(data, at + 4)?))
}

fn require(holds: bool, what: &'static str) -> Checked {
    if holds { Ok(()) } else { Err(what) }
}

/// The boxes that fill `data`, each of a kind in `allowed` and as often as
/// it says.
fn boxes<'a>(data: &'a [u8], allowed: &[(&Kind, Count)]) -> Checked<Vec<(Kind, &'a [u8])>> {
    let (mut found, mut rest) = (Vec::new(), data);
    while !rest.is_empty() {
        let size = u32_at(rest, 0)? as usize;
        let kind: Kind = rest
            .get(4..8)
            .and_then(|kind| kind.try_into().ok())
            .ok_or(CUT)?;
        // A size of 0 or 1 is for boxes of the file, not of a container.
        require(
            allowed.iter().any(|(known, _)| **known == kind),
            "an unexpected box",
        )?;
        found.push((kind, rest.get(8..size).ok_or(CUT)?));
        rest = rest.get(size..).ok_or(CUT)?;
    }
    for (kind, count) in allowed {
        let times = found.iter().filter(|(other, _)| other == *kind).count();
        require(
            match count {
                One => times == 1,
                Optional => times <= 1,
                Any => true,
                Several => times > 0,
            },
            "a box that is missing or repeated",
        )?;
    }
    Ok(found)
}

fn child<'a>(boxes: &[(Kind, &'a [u8])], kind: &Kind) -> Option<&'a [u8]> {
    boxes
        .iter()
        .find(|(found, _)| found == kind)
        .map(|(_, body)| *body)
}

fn only<'a>(boxes: &[(Kind, &'a [u8])], kind: &Kind) -> Checked<&'a [u8]> {
    child(boxes, kind).ok_or("a box that is missing or repeated")
}

/// The version and flags of a full box, and what follows them.
fn full(body: &[u8]) -> Checked<(u8, u32, &[u8])> {
    let head = u32_at(body, 0)?;
    Ok((
        (head >> 24) as u8,
        head & 0xff_ffff,
        body.get(4..).ok_or(CUT)?,
    ))
}

/// A full box of version 0 without flags.
fn plain(body: &[u8]) -> Checked<&[u8]> {
    match full(body)? {
        (0, 0, rest) => Ok(rest),
        _ => Err("an unknown version or flag"),
    }
}

/// The rows of a table that starts with their count, in 32-bit values.
fn rows(table: &[u8], width: usize) -> Checked<Vec<u32>> {
    let count = u32_at(table, 0)? as usize;
    let body = table.get(4..).ok_or(CUT)?;
    require(
        count.checked_mul(width) == Some(body.len()),
        "a table of another length than its count",
    )?;
    (0..body.len() / 4).map(|at| u32_at(body, at * 4)).collect()
}

/// A track that the fragments may name.
struct Track {
    id: u32,
}

/// Checks the file.
pub(super) fn fault<S: Source>(file: &mut S, size: u64) -> Result<Option<&'static str>, Error> {
    let mut at = 0u64;
    let mut tracks: Option<Vec<Track>> = None;
    let mut fragments = Vec::new();
    while at < size {
        let mut head = [0u8; 16];
        let have = (size - at).min(16) as usize;
        let known = head.get_mut(..have).unwrap_or_default();
        file.read_exact_at(at, known)?;
        let (Ok(short), Ok(long)) = (u32_at(&head, 0), u64_at(&head, 8)) else {
            return Ok(Some(CUT));
        };
        let (start, length) = match short {
            0 => (8, size - at),
            1 => (16, long),
            _ => (8, u64::from(short)),
        };
        if length < start || length > size - at || have < 8 {
            return Ok(Some(CUT));
        }
        let kind = [head[4], head[5], head[6], head[7]];
        if !matches!(&kind, b"mdat" | b"free" | b"skip" | b"wide") {
            if length > MAX_BOX {
                return Ok(Some("a very large box"));
            }
            let mut body = vec![0; (length - start) as usize];
            file.read_exact_at(at + start, &mut body)?;
            let checked = match (&kind, &tracks) {
                (b"ftyp", _) => require(at == 0, "an unexpected box").and_then(|()| brands(&body)),
                (b"moov", None) => movie(&body).map(|found| tracks = Some(found)),
                (b"styp", Some(_)) => brands(&body),
                (b"sidx", Some(tracks)) => segments(&body, tracks, size - at - length),
                (b"moof", Some(tracks)) => {
                    fragments.push(at);
                    fragment(&body, tracks)
                }
                (b"mfra", Some(tracks)) => random_access(&body, tracks, &fragments, length),
                _ => Err("an unexpected box"),
            };
            if let Err(fault) = checked {
                return Ok(Some(fault));
            }
        }
        at += length;
    }
    Ok(tracks.is_none().then_some("no index"))
}

/// `ftyp` and `styp` (4.3).
fn brands(body: &[u8]) -> Checked {
    require(body.len() >= 8 && body.len() % 4 == 0, CUT)
}

/// A box with a creation time, a modification time and a duration, of
/// `length` bytes in version 0 and 12 more in version 1. Returns what follows
/// the two times.
fn dated(body: &[u8], length: usize) -> Checked<(u32, &[u8])> {
    let (version, flags, rest) = full(body)?;
    let (times, more) = match version {
        0 => (8, 0),
        1 => (16, 12),
        _ => return Err("an unknown version or flag"),
    };
    require(rest.len() == length + more, CUT)?;
    Ok((flags, rest.get(times..).ok_or(CUT)?))
}

fn movie(moov: &[u8]) -> Checked<Vec<Track>> {
    let children = boxes(
        moov,
        &[
            (b"mvhd", One),
            (b"iods", Optional),
            (b"trak", Several),
            (b"mvex", Optional),
            (b"udta", Optional),
            (b"free", Any),
        ],
    )?;
    let (_, header) = dated(only(&children, b"mvhd")?, 96)?;
    clock(u32_at(header, 0)?)?;
    if let Some(iods) = child(&children, b"iods") {
        descriptor(&mut plain(iods)?, 0x10)?;
    }
    if let Some(data) = child(&children, b"udta") {
        user_data(data)?;
    }
    let extends = child(&children, b"mvex");
    let mut tracks: Vec<Track> = Vec::new();
    for (_, body) in children.iter().filter(|(kind, _)| kind == b"trak") {
        let id = track(body, extends.is_some())?;
        require(
            id != 0 && tracks.iter().all(|track| track.id != id),
            "a track number that is 0 or repeated",
        )?;
        tracks.push(Track { id });
    }
    if let Some(extends) = extends {
        let children = boxes(extends, &[(b"mehd", Optional), (b"trex", Several)])?;
        if let Some(duration) = child(&children, b"mehd") {
            let (version, _, rest) = full(duration)?;
            require(
                version <= 1 && rest.len() == 4 + 4 * usize::from(version),
                CUT,
            )?;
        }
        let mut named = Vec::new();
        for (_, body) in children.iter().filter(|(kind, _)| kind == b"trex") {
            let rest = plain(body)?;
            require(rest.len() == 20, CUT)?;
            named.push(u32_at(rest, 0)?);
            description(u32_at(rest, 4)?)?;
        }
        let mut ids: Vec<u32> = tracks.iter().map(|track| track.id).collect();
        named.sort_unstable();
        ids.sort_unstable();
        require(named == ids, "a fragment for an unknown track")?;
    }
    Ok(tracks)
}

/// A time scale. FFmpeg takes one of 32 bits for a negative number.
fn clock(rate: u32) -> Checked {
    require(
        rate > 0 && rate >> 31 == 0,
        "a time scale that is out of range",
    )
}

/// A sample description index. A track has one description here.
fn description(index: u32) -> Checked {
    require(index == 1, "an unknown sample description")
}

/// User data: iTunes metadata, or QuickTime's strings.
fn user_data(data: &[u8]) -> Checked {
    // QuickTime may end it with a zero of four bytes.
    let data = data.strip_suffix(&[0; 4]).unwrap_or(data);
    let mut rest = data;
    while !rest.is_empty() {
        let size = u32_at(rest, 0)? as usize;
        let (kind, body) = (rest.get(4..8).ok_or(CUT)?, rest.get(8..size).ok_or(CUT)?);
        match kind {
            b"meta" => metadata(plain(body)?)?,
            [0xa9, ..] => {
                let mut strings = body;
                while !strings.is_empty() {
                    let length = usize::from(u16_at(strings, 0)?);
                    strings = strings.get(4 + length..).ok_or(CUT)?;
                }
            }
            _ => return Err("an unexpected box"),
        }
        rest = rest.get(size..).ok_or(CUT)?;
    }
    Ok(())
}

fn metadata(data: &[u8]) -> Checked {
    let children = boxes(data, &[(b"hdlr", One), (b"ilst", One), (b"free", Any)])?;
    require(
        handler(only(&children, b"hdlr")?)? == *b"mdir",
        "an unknown handler",
    )?;
    let mut items = only(&children, b"ilst")?;
    while !items.is_empty() {
        let size = u32_at(items, 0)? as usize;
        let (kind, body) = (items.get(4..8).ok_or(CUT)?, items.get(8..size).ok_or(CUT)?);
        let named = if kind == b"----" { One } else { Optional };
        let parts: &[(&Kind, Count)] = &[(b"mean", named), (b"name", named), (b"data", Several)];
        for (kind, body) in boxes(body, parts)? {
            require(body.len() >= if kind == *b"data" { 8 } else { 4 }, CUT)?;
        }
        items = items.get(size..).ok_or(CUT)?;
    }
    Ok(())
}

fn handler(body: &[u8]) -> Checked<Kind> {
    let rest = plain(body)?;
    require(rest.len() >= 20, CUT)?;
    let kind = rest.get(4..8).and_then(|kind| kind.try_into().ok());
    kind.ok_or(CUT)
}

/// Checks a track and returns its number.
fn track(body: &[u8], fragmented: bool) -> Checked<u32> {
    let children = boxes(
        body,
        &[
            (b"tkhd", One),
            (b"tapt", Optional),
            (b"edts", Optional),
            (b"mdia", One),
            (b"udta", Optional),
            (b"free", Any),
        ],
    )?;
    let (flags, header) = dated(only(&children, b"tkhd")?, 80)?;
    require(flags <= 0xf, "an unknown version or flag")?;
    if let Some(apertures) = child(&children, b"tapt") {
        let kinds = [(b"clef", One), (b"prof", One), (b"enof", One)];
        for (_, body) in boxes(apertures, &kinds)? {
            require(plain(body)?.len() == 8, CUT)?;
        }
    }
    if let Some(edits) = child(&children, b"edts") {
        let edits = boxes(edits, &[(b"elst", One)])?;
        let (version, flags, table) = full(only(&edits, b"elst")?)?;
        require(version <= 1 && flags == 0, "an unknown version or flag")?;
        let width = 12 + 8 * usize::from(version);
        let rows = rows(table, width)?;
        require(!rows.is_empty(), "a table without a row")?;
        let rates = rows.chunks_exact(width / 4).map(|row| row.last());
        require(
            rates.into_iter().all(|rate| rate == Some(&0x1_0000)),
            "an edit of another speed",
        )?;
    }
    if let Some(data) = child(&children, b"udta") {
        user_data(data)?;
    }
    media(only(&children, b"mdia")?, fragmented)?;
    u32_at(header, 0)
}

fn media(body: &[u8], fragmented: bool) -> Checked {
    let children = boxes(body, &[(b"mdhd", One), (b"hdlr", One), (b"minf", One)])?;
    let (_, header) = dated(only(&children, b"mdhd")?, 20)?;
    clock(u32_at(header, 0)?)?;
    let (kind, length) = match &handler(only(&children, b"hdlr")?)? {
        b"vide" => (b"vmhd", 8),
        b"soun" => (b"smhd", 4),
        _ => return Err("an unknown handler"),
    };
    let children = boxes(
        only(&children, b"minf")?,
        &[
            (kind, One),
            (b"hdlr", Optional),
            (b"dinf", One),
            (b"stbl", One),
        ],
    )?;
    let (version, flags, rest) = full(only(&children, kind)?)?;
    require(version == 0 && flags <= 1, "an unknown version or flag")?;
    require(rest.len() == length, CUT)?;
    if let Some(data) = child(&children, b"hdlr") {
        handler(data)?;
    }
    let locations = boxes(only(&children, b"dinf")?, &[(b"dref", One)])?;
    let locations = plain(only(&locations, b"dref")?)?;
    let entries = boxes(
        locations.get(4..).ok_or(CUT)?,
        &[(b"url ", Any), (b"alis", Any)],
    )?;
    // The media data is in this file.
    require(
        u32_at(locations, 0)? == 1
            && entries.len() == 1
            && entries.iter().all(|(_, b)| b == &[0, 0, 0, 1]),
        "media data in another place",
    )?;
    tables(only(&children, b"stbl")?, kind == b"vmhd", fragmented)
}

/// The sample tables of a track (8.6.1, 8.7 and 8.9), which have to count the
/// same samples and chunks.
fn tables(body: &[u8], video: bool, fragmented: bool) -> Checked {
    const DISAGREE: &str = "sample tables that contradict each other";
    let children = boxes(
        body,
        &[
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
            (b"sgpd", Any),
            (b"sbgp", Any),
            (b"free", Any),
        ],
    )?;
    let descriptions = plain(only(&children, b"stsd")?)?;
    description(u32_at(descriptions, 0)?)?;
    let entry = descriptions.get(4..).ok_or(CUT)?;
    if video {
        let kinds: &[(&Kind, Count)] = &[(b"avc1", Optional), (b"avc3", Optional)];
        let entries = boxes(entry, kinds)?;
        let [(_, entry)] = entries.as_slice() else {
            return Err(DISAGREE);
        };
        video_entry(entry)?;
    } else {
        audio_entry(only(&boxes(entry, &[(b"mp4a", One)])?, b"mp4a")?)?;
    }
    let sizes = plain(only(&children, b"stsz")?)?;
    let samples = u32_at(sizes, 4)?;
    let listed = if u32_at(sizes, 0)? == 0 {
        samples as usize
    } else {
        0
    };
    require(listed.checked_mul(4) == Some(sizes.len() - 8), CUT)?;
    let chunks = match (child(&children, b"stco"), child(&children, b"co64")) {
        (Some(table), None) => rows(plain(table)?, 4)?.len(),
        (None, Some(table)) => rows(plain(table)?, 8)?.len() / 2,
        _ => return Err("a box that is missing or repeated"),
    };
    require(samples > 0 || fragmented, "a track without samples")?;
    let samples = u64::from(samples);
    let counted = |rows: &[u32]| -> Checked<u64> {
        let counts = || rows.chunks_exact(2).filter_map(|row| row.first());
        require(counts().all(|&count| count > 0), DISAGREE)?;
        Ok(counts().map(|&count| u64::from(count)).sum())
    };
    require(
        counted(&rows(plain(only(&children, b"stts")?)?, 8)?)? == samples,
        DISAGREE,
    )?;
    if let Some(table) = child(&children, b"ctts") {
        let (version, flags, table) = full(table)?;
        require(version <= 1 && flags == 0, "an unknown version or flag")?;
        require(counted(&rows(table, 8)?)? == samples, DISAGREE)?;
    }
    if let Some(shifts) = child(&children, b"cslg") {
        require(plain(shifts)?.len() == 20, CUT)?;
    }
    if let Some(table) = child(&children, b"stss") {
        let marked = rows(plain(table)?, 4)?;
        let ascending = marked
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a < b));
        let inside = marked.first().is_none_or(|&first| first > 0)
            && marked.last().is_none_or(|&last| u64::from(last) <= samples);
        require(ascending && inside, DISAGREE)?;
    }
    if let Some(table) = child(&children, b"sdtp") {
        require(plain(table)?.len() as u64 == samples, DISAGREE)?;
    }
    let runs = rows(plain(only(&children, b"stsc")?)?, 12)?;
    let firsts: Vec<u64> = runs
        .iter()
        .step_by(3)
        .map(|&first| u64::from(first))
        .collect();
    let ends = firsts.iter().skip(1).copied().chain([chunks as u64 + 1]);
    let mut mapped = 0u64;
    for ((run, &from), to) in runs.chunks_exact(3).zip(&firsts).zip(ends) {
        let &[_, count, index] = run else {
            return Err(CUT);
        };
        description(index)?;
        require(from < to && count > 0, DISAGREE)?;
        let more = (to - from).checked_mul(u64::from(count)).ok_or(DISAGREE)?;
        mapped = mapped.checked_add(more).ok_or(DISAGREE)?;
    }
    require(firsts.first().is_none_or(|&first| first == 1), DISAGREE)?;
    require(mapped == samples, DISAGREE)?;
    groups(&children, samples)
}

/// Sample groups (8.9.2 and 8.9.3).
fn groups(boxes: &[(Kind, &[u8])], samples: u64) -> Checked {
    const DISAGREE: &str = "sample groups that contradict each other";
    let mut described = Vec::new();
    for (_, body) in boxes.iter().filter(|(kind, _)| kind == b"sgpd") {
        let (version, flags, rest) = full(body)?;
        require(version == 1 && flags == 0, "an unknown version or flag")?;
        let (length, count) = (u32_at(rest, 4)? as usize, u32_at(rest, 8)?);
        let held = (count as usize).checked_mul(length);
        require(length > 0 && held == Some(rest.len() - 12), DISAGREE)?;
        described.push((u32_at(rest, 0)?, count));
    }
    for (_, body) in boxes.iter().filter(|(kind, _)| kind == b"sbgp") {
        let rest = plain(body)?;
        let kind = u32_at(rest, 0)?;
        let count = described.iter().find(|(other, _)| *other == kind);
        let (_, count) = count.ok_or(DISAGREE)?;
        let rows = rows(rest.get(4..).ok_or(CUT)?, 8)?;
        let mut grouped = 0;
        for row in rows.chunks_exact(2) {
            let &[length, index] = row else {
                return Err(CUT);
            };
            require(index <= *count, DISAGREE)?;
            grouped += u64::from(length);
        }
        require(grouped <= samples, DISAGREE)?;
    }
    Ok(())
}

/// What starts a sample entry (8.5.2): six zeros and the only data reference.
fn sample_entry(body: &[u8]) -> Checked {
    require(
        body.get(..8) == Some(&[0, 0, 0, 0, 0, 0, 0, 1]),
        "media data in another place",
    )
}

fn video_entry(body: &[u8]) -> Checked {
    sample_entry(body)?;
    let children = boxes(
        body.get(78..).ok_or(CUT)?,
        &[
            (b"avcC", One),
            (b"btrt", Optional),
            (b"colr", Optional),
            (b"pasp", Optional),
            (b"fiel", Optional),
            (b"free", Any),
        ],
    )?;
    for (kind, body) in &children {
        let holds = match kind {
            b"btrt" => body.len() == 12,
            b"fiel" => body.len() == 2,
            b"pasp" => body.len() == 8 && u32_at(body, 0)? > 0 && u32_at(body, 4)? > 0,
            b"colr" => match body.get(..4) {
                Some(b"nclx") => body.len() == 11,
                Some(b"nclc") => body.len() == 10,
                _ => false,
            },
            _ => true,
        };
        require(holds, "a sample description that cannot be read")?;
    }
    Ok(())
}

fn audio_entry(body: &[u8]) -> Checked {
    sample_entry(body)?;
    // QuickTime's version 1 has four more values.
    let start = match u16_at(body, 8)? {
        0 => 28,
        1 => 44,
        _ => return Err("an unknown version or flag"),
    };
    let mut children = boxes(
        body.get(start..).ok_or(CUT)?,
        &[
            (b"esds", Optional),
            (b"wave", Optional),
            (b"chan", Optional),
            (b"btrt", Optional),
            (b"sbtd", Optional),
        ],
    )?;
    if let Some(rate) = child(&children, b"btrt") {
        require(rate.len() == 12, CUT)?;
    }
    if let Some(wave) = child(&children, b"wave") {
        require(
            child(&children, b"esds").is_none(),
            "a box that is missing or repeated",
        )?;
        let kinds = [
            (b"frma", One),
            (b"mp4a", Optional),
            (b"esds", One),
            (&[0; 4], Optional),
        ];
        children = boxes(wave, &kinds)?;
        require(
            child(&children, b"frma") == Some(b"mp4a"),
            "another format in a sample description",
        )?;
    }
    let mut data = plain(only(&children, b"esds")?)?;
    let mut stream = descriptor(&mut data, 3)?;
    // The number of the stream, and no flag for a field after it.
    require(stream.get(2).is_some_and(|flags| flags & 0xe0 == 0), CUT)?;
    stream = stream.get(3..).ok_or(CUT)?;
    let decoder = descriptor(&mut stream, 4)?;
    // MPEG-4 audio, in an audio stream that goes down.
    require(
        decoder.first() == Some(&0x40) && decoder.get(1).is_some_and(|kind| kind & 0xfe == 0x14),
        "another format in a sample description",
    )?;
    let mut specific = decoder.get(13..).ok_or(CUT)?;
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

/// `sidx` (8.16.3), with `left` bytes of the file after it.
fn segments(body: &[u8], tracks: &[Track], left: u64) -> Checked {
    const BROKEN: &str = "a segment index that cannot be read";
    let (version, flags, rest) = full(body)?;
    require(version <= 1 && flags == 0, "an unknown version or flag")?;
    known(tracks, u32_at(rest, 0)?)?;
    let wide = 8 * usize::from(version);
    let first = match version {
        0 => u64::from(u32_at(rest, 12)?),
        _ => u64_at(rest, 16)?,
    };
    let count = u16_at(rest, 18 + wide)?;
    let rows = rest.get(20 + wide..).ok_or(CUT)?;
    require(
        u32_at(rest, 4)? > 0 && count > 0 && rows.len() == usize::from(count) * 12,
        BROKEN,
    )?;
    let mut end = first;
    for row in rows.chunks_exact(12) {
        let size = u32_at(row, 0)?;
        require(size >> 31 == 0, BROKEN)?;
        end = end.checked_add(u64::from(size)).ok_or(BROKEN)?;
    }
    require(end <= left, BROKEN)
}

fn known(tracks: &[Track], id: u32) -> Checked {
    let found = tracks.iter().any(|track| track.id == id);
    require(found, "a fragment for an unknown track")
}

/// `moof` (8.8.4 to 8.8.12).
fn fragment(body: &[u8], tracks: &[Track]) -> Checked {
    let children = boxes(body, &[(b"mfhd", One), (b"traf", Several)])?;
    require(plain(only(&children, b"mfhd")?)?.len() == 4, CUT)?;
    let mut seen = Vec::new();
    for (_, body) in children.iter().filter(|(kind, _)| kind == b"traf") {
        let children = boxes(
            body,
            &[
                (b"tfhd", One),
                (b"tfdt", Optional),
                (b"trun", Any),
                (b"free", Any),
            ],
        )?;
        let (version, flags, rest) = full(only(&children, b"tfhd")?)?;
        require(
            version == 0 && flags & !0x3_003b == 0,
            "an unknown version or flag",
        )?;
        let id = u32_at(rest, 0)?;
        known(tracks, id)?;
        require(!seen.contains(&id), "a box that is missing or repeated")?;
        seen.push(id);
        let has = |flag: u32| usize::from(flags & flag != 0);
        let length = 4 + 8 * has(1) + 4 * (has(2) + has(8) + has(0x10) + has(0x20));
        require(rest.len() == length, CUT)?;
        if flags & 2 != 0 {
            description(u32_at(rest, 4 + 8 * has(1))?)?;
        }
        if let Some(time) = child(&children, b"tfdt") {
            let (version, flags, rest) = full(time)?;
            require(version <= 1 && flags == 0, "an unknown version or flag")?;
            require(rest.len() == 4 + 4 * usize::from(version), CUT)?;
        }
        for (_, body) in children.iter().filter(|(kind, _)| kind == b"trun") {
            let (version, flags, rest) = full(body)?;
            require(
                version <= 1 && flags & !0xf05 == 0 && flags & 0x404 != 0x404,
                "an unknown version or flag",
            )?;
            let has = |flag: u32| usize::from(flags & flag != 0);
            let width = 4 * (has(0x100) + has(0x200) + has(0x400) + has(0x800));
            let count = u32_at(rest, 0)? as usize;
            let length = count
                .checked_mul(width)
                .map(|rows| rows + 4 + 4 * (has(1) + has(4)));
            require(
                count > 0 && length == Some(rest.len()),
                "a table of another length than its count",
            )?;
        }
    }
    Ok(())
}

/// `mfra` (8.8.9 to 8.8.11) of `length` bytes, after the fragments that start
/// at `fragments`.
fn random_access(body: &[u8], tracks: &[Track], fragments: &[u64], length: u64) -> Checked {
    const BROKEN: &str = "a fragment index that contradicts the file";
    let children = boxes(body, &[(b"tfra", Any), (b"mfro", One)])?;
    let offset = plain(only(&children, b"mfro")?)?;
    require(
        offset.len() == 4 && u64::from(u32_at(offset, 0)?) == length,
        BROKEN,
    )?;
    for (_, body) in children.iter().filter(|(kind, _)| kind == b"tfra") {
        let (version, flags, rest) = full(body)?;
        require(version <= 1 && flags == 0, "an unknown version or flag")?;
        known(tracks, u32_at(rest, 0)?)?;
        let (sizes, count) = (u32_at(rest, 4)?, u32_at(rest, 8)? as usize);
        require(sizes < 0x40, BROKEN)?;
        let numbers: u32 = [0, 2, 4].map(|shift| (sizes >> shift & 3) + 1).iter().sum();
        let wide = 8 * (1 + usize::from(version));
        let width = wide + numbers as usize;
        let rows = rest.get(12..).ok_or(CUT)?;
        require(count.checked_mul(width) == Some(rows.len()), BROKEN)?;
        for row in rows.chunks_exact(width) {
            let at = match version {
                0 => u64::from(u32_at(row, 4)?),
                _ => u64_at(row, 8)?,
            };
            require(fragments.contains(&at), BROKEN)?;
        }
    }
    Ok(())
}
