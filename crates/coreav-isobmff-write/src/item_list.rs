//! Tags of a Matroska source as the pinned FFmpeg writes them in MP4
//! (`docs/design/mkv-remux.md`, "Tags"): an iTunes item list and a 3GPP
//! location for those of the file, a name in the user data of each track.

use crate::boxes::{Body, Node, write_header};
use crate::chapters::cut_title;
use crate::mkv_output::SourceMetadata;
use crate::mux::RawBox;
use coreav_isobmff::{FourCc, MAX_HANDLER_NAME};
use coreav_mkv::ReplacedTexts;
use std::borrow::Cow;
use std::sync::Arc;

/// The names whose items hold text, in the order of the items.
const TEXTS: [(&str, &[u8; 4]); 17] = [
    ("title", b"\xa9nam"),
    ("artist", b"\xa9ART"),
    ("album_artist", b"aART"),
    ("composer", b"\xa9wrt"),
    ("album", b"\xa9alb"),
    ("date", b"\xa9day"),
    ("comment", b"\xa9cmt"),
    ("genre", b"\xa9gen"),
    ("copyright", b"cprt"),
    ("grouping", b"\xa9grp"),
    ("lyrics", b"\xa9lyr"),
    ("description", b"desc"),
    ("synopsis", b"ldes"),
    ("show", b"tvsh"),
    ("episode_id", b"tven"),
    ("network", b"tvnn"),
    ("keywords", b"keyw"),
];

/// Those whose items hold a number of one byte, in so many bytes.
const BYTES: [(&str, &[u8; 4], usize); 6] = [
    ("episode_sort", b"tves", 4),
    ("season_number", b"tvsn", 4),
    ("media_type", b"stik", 1),
    ("hd_video", b"hdvd", 1),
    ("gapless_playback", b"pgap", 1),
    ("compilation", b"cpil", 1),
];

/// Those whose items hold a number and a total.
const COUNTS: [(&str, &[u8; 4]); 2] = [("track", b"trkn"), ("disc", b"disk")];

/// The types of an item's data.
const COUNT: u8 = 0;
const TEXT: u8 = 1;
const INTEGER: u8 = 21;

/// More than the boxes around one tag take.
const BOXES: u64 = 64;

/// More than the boxes around all tags and a Nero chapter list take.
const REST: u64 = 72 << 10;

/// The longest text that comes before all longer ones.
const SHORT: usize = 1 << 20;

/// The tags that a remux writes where MP4 has a place for them.
///
/// They bring the function that makes their boxes, so that a program that
/// never has any, such as the WebAssembly module, doesn't link it.
#[derive(Clone)]
pub struct SourceTags {
    source: Arc<SourceMetadata>,
    kept: for<'a> fn(&'a SourceMetadata, &[usize], u64) -> Kept<'a>,
}

impl From<Arc<SourceMetadata>> for SourceTags {
    fn from(source: Arc<SourceMetadata>) -> Self {
        Self { source, kept }
    }
}

impl SourceTags {
    pub(crate) fn kept(&self, streams: &[usize], room: u64) -> Kept<'_> {
        (self.kept)(&self.source, streams, room)
    }
}

impl core::fmt::Debug for SourceTags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.source.fmt(f)
    }
}

impl PartialEq for SourceTags {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for SourceTags {}

/// What an output keeps of the tags of its source.
#[derive(Debug, Default)]
pub(crate) struct Kept<'a> {
    /// The boxes of the movie.
    pub(crate) movie: Vec<RawBox>,
    /// Each track of the output.
    pub(crate) tracks: Vec<Names<'a>>,
    /// How many tags have no room.
    pub(crate) left_out: usize,
    /// How many texts replace bytes of the source that are not UTF-8.
    pub(crate) replaced: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Names<'a> {
    pub(crate) title: Option<&'a str>,
    pub(crate) handler: Option<&'a str>,
    /// What encoded the stream.
    pub(crate) encoder: Option<&'a str>,
    /// Whether that replaces bytes of the source that are not UTF-8.
    pub(crate) replaced_encoder: bool,
}

/// The tags of a source that an MP4 file of one encoded audio stream keeps
/// (`docs/design/transcode.md`, "Audio-only output").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioTags {
    /// The boxes of the movie.
    pub movie: Vec<RawBox>,
    /// The boxes of the track.
    pub track: Vec<RawBox>,
    /// The name of the track's handler, where the source has one.
    pub handler: Option<String>,
    /// How many tags have no room.
    pub left_out: usize,
    /// How many texts replace bytes of the source that are not UTF-8.
    pub replaced_texts: usize,
}

impl AudioTags {
    /// Those of the tags of the `file` and its `stream` that MP4 has a place for
    /// and that fit in `room` bytes together. The stream's `title` is the name
    /// of its track. `replaced` tells the texts that replace bytes of the
    /// source.
    pub fn new(
        file: &[(String, String)],
        stream: &[(String, String)],
        replaced: &ReplacedTexts,
        room: u64,
    ) -> Self {
        let kept = kept_of(file, &[stream], replaced, room);
        let names = kept.tracks.into_iter().next().unwrap_or_default();
        Self {
            movie: kept.movie,
            track: names.title.map(name).into_iter().collect(),
            handler: names.handler.map(str::to_owned),
            left_out: kept.left_out,
            replaced_texts: kept.replaced,
        }
    }
}

#[derive(Clone, Copy)]
enum Place {
    Item([u8; 4], u8),
    Location,
    Title(usize),
    Handler(usize),
}

/// The tags of `source` that MP4 has a place for and that fit in
/// `room` bytes together, for an output with these `streams` of the source. A
/// tag of over 1 MiB takes no room from a shorter one. The name of a track is not
/// [`counted`], and that of its handler has at most [`MAX_HANDLER_NAME`] bytes, so
/// that a reader gives both back whole.
fn kept<'a>(source: &'a SourceMetadata, streams: &[usize], room: u64) -> Kept<'a> {
    let tags = |stream: &usize| source.streams.get(*stream).map(|s| s.tags.as_slice());
    let streams: Vec<_> = streams
        .iter()
        .map(|s| tags(s).unwrap_or_default())
        .collect();
    kept_of(&source.tags, &streams, &source.replaced_texts, room)
}

fn kept_of<'a>(
    file: &'a [(String, String)],
    streams: &[&'a [(String, String)]],
    replaced: &ReplacedTexts,
    room: u64,
) -> Kept<'a> {
    let mut found = items(file);
    for (track, stream) in streams.iter().enumerate() {
        for (name, place) in [
            ("title", Place::Title(track)),
            ("handler_name", Place::Handler(track)),
        ] {
            found.extend(tag(stream, name).map(|text| (place, text.as_bytes().into())));
        }
    }
    let mut left = room.saturating_sub(REST);
    let mut fits = vec![false; found.len()];
    for long in [false, true] {
        for ((place, value), fits) in found.iter().zip(&mut fits) {
            let misread = match place {
                Place::Title(_) => counted(value),
                Place::Handler(_) => value.len() > MAX_HANDLER_NAME,
                Place::Item(..) | Place::Location => false,
            };
            if (value.len() > SHORT) == long
                && !misread
                && let Some(rest) = left.checked_sub(value.len() as u64 + BOXES)
            {
                left = rest;
                *fits = true;
            }
        }
    }
    let mut out = Kept {
        tracks: vec![Names::default(); streams.len()],
        ..Kept::default()
    };
    let (mut list, mut location) = (Vec::new(), None);
    for ((place, value), fits) in found.into_iter().zip(fits) {
        if !fits {
            out.left_out += 1;
            continue;
        }
        if matches!(
            place,
            Place::Item(_, TEXT) | Place::Title(_) | Place::Handler(_)
        ) {
            let text = core::str::from_utf8(&value);
            out.replaced += usize::from(text.is_ok_and(|text| replaced.contains(text)));
        }
        match place {
            Place::Item(kind, form) => list.push(item(&kind, form, value)),
            Place::Location => location = Some(Node::leaf(b"loci", value.into_owned())),
            Place::Title(track) => {
                if let Some(names) = out.tracks.get_mut(track) {
                    names.title = borrowed(value);
                }
            }
            Place::Handler(track) => {
                if let Some(names) = out.tracks.get_mut(track) {
                    names.handler = borrowed(value);
                }
            }
        }
    }
    for (names, stream) in out.tracks.iter_mut().zip(streams) {
        names.encoder = tag(stream, "encoder");
        names.replaced_encoder = names.encoder.is_some_and(|name| replaced.contains(name));
    }
    let mut payload = Vec::new();
    if !list.is_empty() {
        write_item_list(&mut payload, list);
    }
    if let Some(location) = location {
        let _ = location.write(&mut payload);
    }
    if !payload.is_empty() {
        out.movie.push(user_data(payload));
    }
    out
}

fn borrowed(value: Cow<'_, [u8]>) -> Option<&str> {
    match value {
        Cow::Borrowed(value) => core::str::from_utf8(value).ok(),
        Cow::Owned(_) => None,
    }
}

/// The longest compressor name in bytes.
const COMPRESSOR: usize = 31;

/// The user data box of a track with this title.
pub(crate) fn name(title: &str) -> RawBox {
    let title = title.as_bytes();
    let title = readable_name(title).unwrap_or_else(|| title.to_vec());
    let mut payload = Vec::new();
    let _ = Node::leaf(b"name", title).write(&mut payload);
    user_data(payload)
}

/// The payload of a `name` box in place of `name`, where `ffprobe` and `ffmpeg`
/// read other characters: they take up to four bytes for Mac OS Roman, and more
/// for UTF-8 up to a zero.
pub(crate) fn readable_name(name: &[u8]) -> Option<Vec<u8>> {
    let text = name.split(|byte| *byte == 0).next()?;
    let misread = name.len() < 5 && !text.is_ascii() && core::str::from_utf8(text).is_ok();
    misread.then(|| {
        let mut name = text.to_vec();
        name.resize(5, 0);
        name
    })
}

/// Whether `ffprobe` and `ffmpeg` take the payload `name` of a `name` box for
/// QuickTime text: a length in two bytes, a language in two, and the text. They
/// do so when the payload has at least that length.
fn counted(name: &[u8]) -> bool {
    let length = name.first_chunk().map(|length| u16::from_be_bytes(*length));
    length.is_some_and(|length| name.len() >= usize::from(length))
}

/// Writes `encoder` as the compressor name of a visual sample entry (ISO/IEC
/// 14496-12 12.1.3): a length and up to 31 bytes. Returns what fits.
pub(crate) fn set_compressor<'e>(entry: &mut [u8], encoder: &'e str) -> &'e str {
    let name = cut_title(encoder, COMPRESSOR);
    if let Some(field) = entry.get_mut(50..82) {
        field.fill(0);
        let bytes = std::iter::once(name.len() as u8).chain(name.bytes());
        for (place, byte) in field.iter_mut().zip(bytes) {
            *place = byte;
        }
    }
    name
}

fn user_data(payload: Vec<u8>) -> RawBox {
    RawBox {
        kind: FourCc(*b"udta"),
        payload,
    }
}

/// Writes a metadata box with these items of an iTunes item list. Memory takes
/// every byte, so nothing here fails.
pub(crate) fn write_item_list(out: &mut Vec<u8>, items: Vec<Node<'_>>) {
    let mut handler = vec![0; 8];
    handler.extend_from_slice(b"mdirappl");
    handler.extend_from_slice(&[0; 9]);
    let children = [Node::leaf(b"hdlr", handler), Node::parent(b"ilst", items)];
    let content = 4 + children.iter().map(Node::len).sum::<u64>();
    out.reserve_exact(usize::try_from(content).unwrap_or(0).saturating_add(16));
    let _ = write_header(out, b"meta", content);
    out.extend_from_slice(&[0; 4]);
    for child in children {
        let _ = child.write(out);
    }
}

/// An item whose data has the type `form`.
pub(crate) fn item<'a>(kind: &[u8; 4], form: u8, value: Cow<'a, [u8]>) -> Node<'a> {
    let data = Node::Leaf {
        kind: *b"data",
        head: vec![0, 0, 0, form, 0, 0, 0, 0],
        body: Body::Bytes(value),
    };
    Node::parent(kind, vec![data])
}

/// Whether an MP4 output holds a tag of the file with this name.
pub fn mp4_holds_tag(name: &str) -> bool {
    let texts = TEXTS.iter().map(|(name, _)| *name);
    let bytes = BYTES.iter().map(|(name, ..)| *name);
    let counts = COUNTS.iter().map(|(name, _)| *name);
    let others = ["tmpo", "location"].into_iter();
    let mut names = texts.chain(bytes).chain(counts).chain(others);
    names.any(|held| held.eq_ignore_ascii_case(name))
}

/// What the movie holds of the file's `tags`, in FFmpeg's order.
fn items(tags: &[(String, String)]) -> Vec<(Place, Cow<'_, [u8]>)> {
    let mut out = Vec::new();
    for (name, kind) in TEXTS {
        let text = tag(tags, name);
        out.extend(text.map(|text| (Place::Item(*kind, TEXT), text.as_bytes().into())));
    }
    for (name, kind, width) in BYTES {
        out.extend(tag(tags, name).map(|text| {
            let mut value = vec![0; width - 1];
            value.push(integer(text) as u8);
            (Place::Item(*kind, INTEGER), value.into())
        }));
    }
    for (name, kind) in COUNTS {
        let Some(text) = tag(tags, name) else {
            continue;
        };
        let number = integer(text);
        if number != 0 {
            let total = text.split_once('/').map_or(0, |(_, total)| integer(total));
            let numbers = [0, number as u16, total as u16, 0].map(u16::to_be_bytes);
            out.push((Place::Item(*kind, COUNT), numbers.concat().into()));
        }
    }
    let tempo = tag(tags, "tmpo").map(|text| (integer(text) as u16).to_be_bytes().to_vec());
    out.extend(tempo.map(|tempo| (Place::Item(*b"tmpo", INTEGER), tempo.into())));
    let location = tag(tags, "location").and_then(|text| location(text, language_of(tags)));
    out.extend(location.map(|location| (Place::Location, location.into())));
    out
}

/// The first of `tags` with this name, unless it is empty.
fn tag<'a>(tags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let (_, text) = tags
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
    text.split('\0').next().filter(|text| !text.is_empty())
}

/// The integer that `text` starts with, or 0, in 32 bits as FFmpeg holds it.
fn integer(text: &str) -> i32 {
    let text = text.trim_start_matches(|c: char| c == ' ' || ('\t'..='\r').contains(&c));
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = digits.bytes().take_while(u8::is_ascii_digit);
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let value = digits.fold(0i64, |value, digit| {
        let digit = sign * i64::from(digit - b'0');
        value.saturating_mul(10).saturating_add(digit)
    });
    value as i32
}

/// The language that a second tag of the location names, `location-eng`, or
/// FFmpeg's code 0.
fn language_of(tags: &[(String, String)]) -> [u8; 2] {
    let mut codes = tags.iter().filter_map(|(key, _)| {
        let (name, code) = key.split_once('-')?;
        let code = <[u8; 3]>::try_from(code.as_bytes()).ok()?;
        let named = name.eq_ignore_ascii_case("location");
        (named && code.iter().all(u8::is_ascii_alphabetic)).then_some(code)
    });
    let code = codes.next().map(|code| {
        code.iter()
            .fold(0, |packed, letter| packed << 5 | u16::from(letter & 0x1f))
    });
    code.unwrap_or(0).to_be_bytes()
}

/// The payload of a `loci` box (3GPP TS 26.244 8.13) for an ISO 6709 text of a
/// latitude, a longitude and perhaps an altitude, with FFmpeg's name of the
/// body.
fn location(text: &str, language: [u8; 2]) -> Option<Vec<u8>> {
    let (latitude, rest) = decimal(text)?;
    let (longitude, rest) = decimal(rest)?;
    let altitude = decimal(rest).map_or(0.0, |(altitude, _)| altitude);
    // Version and flags, language, an empty place name, and the role.
    let mut out = vec![0, 0, 0, 0, language[0], language[1], 0, 0];
    for value in [longitude, latitude, altitude] {
        out.extend_from_slice(&((value * 65_536.0) as i32).to_be_bytes());
    }
    out.extend_from_slice(b"earth\0\0");
    Some(out)
}

/// The decimal number that `text` starts with, and the rest.
fn decimal(text: &str) -> Option<(f64, &str)> {
    let text = text.trim_start();
    let digits = |from: usize| {
        let bytes = text.as_bytes().iter().skip(from);
        from + bytes.take_while(|b| b.is_ascii_digit()).count()
    };
    let mut end = digits(usize::from(text.starts_with(['+', '-'])));
    if text.as_bytes().get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    let (number, rest) = text.split_at_checked(end)?;
    Some((number.parse().ok()?, rest))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::mkv_output::SourceStream;

    fn pairs(tags: &[(&str, &str)]) -> Vec<(String, String)> {
        let own = |(name, text): &(&str, &str)| ((*name).to_owned(), (*text).to_owned());
        tags.iter().map(own).collect()
    }

    fn value(name: &str, text: &str) -> Option<Vec<u8>> {
        let tags = pairs(&[(name, text)]);
        let mut found = items(&tags);
        assert!(found.len() < 2);
        found.pop().map(|(_, value)| value.into_owned())
    }

    #[test]
    fn a_short_name_is_filled_to_the_length_that_readers_take_for_utf8() {
        for (name, wanted) in [
            ("日".as_bytes(), Some("日\0\0")),
            ("é".as_bytes(), Some("é\0\0\0")),
            ("éa".as_bytes(), Some("éa\0\0")),
            ("日a".as_bytes(), Some("日a\0")),
            ("😀".as_bytes(), Some("😀\0")),
            (b"\xc3\xa9\0\xff", Some("é\0\0\0")),
            ("日ab".as_bytes(), None),
            (b"abc", None),
            (b"", None),
            (b"a\0\xc3\xa9", None),
            // Mac OS Roman, which both probes read.
            (b"\x8e", None),
        ] {
            let wanted = wanted.map(|name| name.as_bytes().to_vec());
            assert_eq!(readable_name(name), wanted, "{name:?}");
        }
    }

    /// The bytes that the pinned FFmpeg writes for each text.
    #[test]
    fn numbers_are_written_as_the_oracle_writes_them() {
        for (text, wanted) in [
            ("3", Some([3, 0])),
            ("3/9", Some([3, 9])),
            ("03/09", Some([3, 9])),
            ("3/9/1", Some([3, 9])),
            ("3/ 9", Some([3, 9])),
            ("3x/9", Some([3, 9])),
            (" 3", Some([3, 0])),
            ("+3", Some([3, 0])),
            ("3 of 9", Some([3, 0])),
            ("3-9", Some([3, 0])),
            ("3/-9", Some([3, 0xFFF7])),
            ("-3", Some([0xFFFD, 0])),
            ("70000/80000", Some([0x1170, 0x3880])),
            ("65536/5", Some([0, 5])),
            ("99999999999", Some([0xE7FF, 0])),
            ("4294967296/5", None),
            ("0/5", None),
            ("/9", None),
            ("abc", None),
            ("", None),
        ] {
            let bytes = |[n, total]: [u16; 2]| [0, n, total, 0].map(u16::to_be_bytes).concat();
            assert_eq!(value("track", text), wanted.map(bytes), "{text:?}");
        }
        for (name, text, wanted) in [
            ("media_type", "10", &[10][..]),
            ("media_type", "256", &[0]),
            ("media_type", "-1", &[255]),
            ("HD_VIDEO", "yes", &[0]),
            ("season_number", "300", &[0, 0, 0, 44]),
            ("episode_sort", "99999999999999999999", &[0, 0, 0, 255]),
            ("episode_sort", "-99999999999999999999", &[0, 0, 0, 0]),
            ("tmpo", "120", &[0, 120]),
        ] {
            assert_eq!(value(name, text).unwrap(), wanted, "{name} {text}");
        }
        for (name, text) in [("title", ""), ("title", "\0x"), ("tmpo", "")] {
            assert_eq!(value(name, text), None, "{name} {text:?}");
        }
    }

    #[test]
    fn a_location_is_written_as_the_oracle_writes_it() {
        for (text, wanted) in [
            ("+37.5+126.9/", Some([0x7E_E666, 0x25_8000, 0])),
            ("37.5+126.9", Some([0x7E_E666, 0x25_8000, 0])),
            (
                "+37.5-126.9-10.5CRSWGS_84/",
                Some([-0x7E_E666, 0x25_8000, -0xA_8000]),
            ),
            ("+40000.5+3/", Some([0x3_0000, i32::MAX, 0])),
            ("-0.00001-0.00001/", Some([0, 0, 0])),
            ("+37.5", None),
            ("Seoul", None),
            ("+", None),
        ] {
            let bytes = |place: [i32; 3]| {
                let place = place.map(i32::to_be_bytes).concat();
                [&[0; 8][..], &place, b"earth\0\0"].concat()
            };
            assert_eq!(value("location", text), wanted.map(bytes), "{text}");
        }
        for (key, language) in [
            ("location-eng", [0x15, 0xC7]),
            ("LOCATION-deu", [0x10, 0xB5]),
            ("location-en", [0, 0]),
            ("location-e1g", [0, 0]),
            ("title-eng", [0, 0]),
        ] {
            let tags = pairs(&[("location", "+1+2/"), (key, "+1+2/")]);
            let mut found = items(&tags);
            assert_eq!(found.pop().unwrap().1[4..6], language, "{key}");
            assert!(found.is_empty());
        }
    }

    #[test]
    fn a_long_tag_takes_no_room_from_a_shorter_one() {
        let (long, longer) = ("l".repeat(SHORT + 1), "m".repeat(2 * SHORT));
        let named = [("title", "T"), ("handler_name", "H"), ("comment", "C")];
        let tags = [("title", &*longer), ("lyrics", &long), ("ARTIST", "A")];
        let source = SourceMetadata {
            tags: pairs(&[&tags[..], &[("mood", "M")]].concat()),
            streams: vec![SourceStream {
                tags: pairs(&named),
                ..SourceStream::default()
            }],
            ..SourceMetadata::default()
        };
        let size = |kept: &Kept| kept.movie.iter().map(|b| b.payload.len()).sum::<usize>();
        for (room, texts, name, handler, left_out) in [
            (REST, 0, false, false, 5),
            (REST + 3 * (BOXES + 1) - 1, 0, true, false, 3),
            (REST + 3 * (BOXES + 1), 0, true, true, 2),
            (REST + BOXES + long.len() as u64, 0, true, true, 2),
            (REST + (2 << 20), long.len(), true, true, 1),
            (REST + (3 << 20) + 1_000, 3 * SHORT + 1, true, true, 0),
        ] {
            let kept = kept(&source, &[0], room);
            assert_eq!(kept.left_out, left_out, "{room}");
            assert!((texts..texts + 1_000).contains(&size(&kept)), "{room}");
            assert_eq!(kept.tracks[0].title.is_some(), name, "{room}");
            assert_eq!(kept.tracks[0].handler.is_some(), handler, "{room}");
            assert!((size(&kept) + 2) as u64 <= room, "{room}");
        }
        assert_eq!(kept(&source, &[7], 1 << 30).tracks.len(), 1);
    }

    #[test]
    fn a_handler_name_that_a_reader_cuts_is_left_out() {
        let end = "n".repeat(MAX_HANDLER_NAME - 2);
        for (name, fits) in [
            (end.clone() + "n", true),
            (end.clone() + "nn", true),
            (end.clone() + "nnn", false),
            (end.clone() + "é", true),
            (end + "日", false),
        ] {
            let source = SourceMetadata {
                streams: vec![SourceStream {
                    tags: pairs(&[("handler_name", &name)]),
                    ..SourceStream::default()
                }],
                ..SourceMetadata::default()
            };
            let kept = kept(&source, &[0], 1 << 24);
            let wanted = fits.then_some(name.as_str());
            assert_eq!(kept.tracks[0].handler, wanted);
            assert_eq!(kept.left_out, usize::from(!fits), "{}", name.len());
        }
    }

    /// The lengths from which on the pinned `ffprobe` cuts such a name.
    #[test]
    fn a_name_that_readers_take_for_quicktime_text_is_left_out() {
        for (start, length) in [
            ("nn", 28_270),
            ("  ", 8_224),
            ("\u{1}a", 353),
            ("日", 59_031),
        ] {
            for (length, fits) in [(length - 1, true), (length, false), (length + 9, false)] {
                let title = format!("{start}{}", "n".repeat(length - start.len()));
                let source = SourceMetadata {
                    streams: vec![SourceStream {
                        tags: pairs(&[("title", &title)]),
                        ..SourceStream::default()
                    }],
                    ..SourceMetadata::default()
                };
                let kept = kept(&source, &[0], 1 << 24);
                assert_eq!(kept.tracks[0].title.is_some(), fits, "{length}");
                assert_eq!(kept.left_out, usize::from(!fits), "{length}");
            }
        }
    }

    #[test]
    fn texts_that_were_not_utf8_are_counted() {
        let own = |tags| SourceStream {
            tags: pairs(tags),
            ..SourceStream::default()
        };
        let mut source = SourceMetadata {
            tags: pairs(&[("title", "\u{fffd}"), ("artist", "A"), ("mood", "\u{fffd}")]),
            streams: vec![
                own(&[("title", "T"), ("handler_name", "a\u{fffd}")]),
                own(&[("title", "\u{fffd}")]),
            ],
            ..SourceMetadata::default()
        };
        assert_eq!(kept(&source, &[0, 1], 1 << 20).replaced, 0);
        source.replaced_texts.insert("a\u{fffd}");
        assert_eq!(kept(&source, &[0, 1], 1 << 20).replaced, 1);
        source.replaced_texts.insert("\u{fffd}");
        assert_eq!(kept(&source, &[0], 1 << 20).replaced, 2);
        assert_eq!(kept(&source, &[0, 1], 1 << 20).replaced, 3);
        assert_eq!(kept(&source, &[0, 1], 0).replaced, 0);
    }

    #[test]
    fn a_compressor_name_has_up_to_31_bytes() {
        let mut entry = [7; 86];
        set_compressor(&mut entry, "Lavc");
        assert_eq!(entry[49..56], *b"\x07\x04Lavc\0");
        set_compressor(&mut entry, &"\u{e9}".repeat(20));
        assert_eq!((entry[50], &entry[80..83]), (30, &[0xA9, 0, 7][..]));
        set_compressor(&mut entry[..60], "short entry");
    }
}
