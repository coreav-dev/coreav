//! The movie box and file head shared by the writers: `ftyp`, `moov` with
//! one `trak` per output track, and the `mdat` header (ISO/IEC 14496-12
//! 8.1 to 8.7), written front to back so that `moov` comes first
//! (`docs/design/remux.md`).

use crate::ExtractError;
use crate::boxes::{Body, Fill, Node, header_len, write_header};
use crate::tables::{Chunk, ChunkIter, Tables, push_offset};
use core::cmp::{Ordering, Reverse};
use coreav_isobmff::{Error, Track};
use std::borrow::Cow;
use std::collections::BinaryHeap;
use std::io::Write;

/// Unity transformation matrix (14496-12 8.2.2.3).
pub(crate) const UNITY: [i32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// Edit rate 1.0 in 16.16 fixed point (14496-12 8.6.6).
pub(crate) const UNIT_RATE: i32 = 0x0001_0000;

/// Track header flag `track_enabled` (14496-12 8.3.2).
pub(crate) const TRACK_ENABLED: u32 = 1;
/// Track header flags: `track_enabled | track_in_movie` (14496-12 8.3.2).
pub(crate) const ENABLED_IN_MOVIE: u32 = 3;

/// What kind of media a track holds, with the fields that differ.
pub(crate) enum Media {
    /// A visual track: the track header's matrix, width and height (16.16)
    /// as stored in the source.
    Video { matrix: [i32; 9], size: (u32, u32) },
    /// An audio track.
    Audio,
    /// A QuickTime timecode track.
    Timecode,
    /// A QuickTime text track that holds chapters.
    Chapters,
}

/// One edit list entry: a duration in movie ticks, a media time (-1 for an
/// empty edit) and a rate in 16.16 fixed point (14496-12 8.6.6).
pub(crate) type EditEntry = crate::mux::Edit;

/// The track header fields other than times, size and matrix
/// (14496-12 8.3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TrackFlags {
    pub(crate) flags: u32,
    pub(crate) layer: i16,
    pub(crate) alternate_group: i16,
    /// 8.8 fixed point; written only for audio tracks.
    pub(crate) volume: i16,
}

impl TrackFlags {
    /// Enabled, in the movie, layer 0, no alternate group, full volume.
    pub(crate) const DEFAULT: Self = Self {
        flags: ENABLED_IN_MOVIE,
        layer: 0,
        alternate_group: 0,
        volume: 0x0100,
    };
}

/// A box copied into the output as it was read: its type and its payload,
/// which for a `uuid` box starts with the 16-byte extended type.
pub(crate) struct CopiedBox<'a> {
    pub(crate) kind: [u8; 4],
    pub(crate) payload: Cow<'a, [u8]>,
    /// The parts of the payload that the source holds ([`Body::Pictures`]).
    pub(crate) pictures: Vec<(usize, (u64, u64))>,
}

/// One output track.
pub(crate) struct TrackBox<'a> {
    pub(crate) track_id: u32,
    pub(crate) media: Media,
    /// The handler name, up to its first NUL; the generic one
    /// (`SoundHandler`, `VideoHandler`) for `None`.
    pub(crate) handler_name: Option<&'a str>,
    pub(crate) header: TrackFlags,
    pub(crate) created: u64,
    pub(crate) modified: Option<u64>,
    pub(crate) media_created: u64,
    pub(crate) media_modified: Option<u64>,
    pub(crate) language: [u8; 3],
    pub(crate) media_timescale: u32,
    pub(crate) media_duration: u64,
    /// Track duration in movie ticks: the sum of the edits, or the media
    /// duration in movie ticks without an edit list.
    pub(crate) duration: u64,
    /// The edit list, empty for none.
    pub(crate) edits: Cow<'a, [EditEntry]>,
    /// The `stsd` payload after version and flags: entry count and entries.
    pub(crate) stsd: Vec<u8>,
    pub(crate) tables: &'a Tables,
    /// Boxes written at the end of `trak`, such as `udta`.
    pub(crate) extra: Vec<CopiedBox<'a>>,
    /// Boxes written at the end of `stbl`, such as `sgpd` and `sbgp`.
    pub(crate) stbl_extra: Vec<CopiedBox<'a>>,
}

/// The movie header values.
pub(crate) struct MovieBox<'a> {
    pub(crate) timescale: u32,
    pub(crate) created: u64,
    pub(crate) modified: Option<u64>,
    pub(crate) duration: u64,
    /// Boxes written at the end of `moov`, such as `udta` and `meta`.
    pub(crate) extra: Vec<CopiedBox<'a>>,
}

/// `ftyp` with `major`, minor version 0 and the `compatible` brands.
pub(crate) fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Node<'static> {
    ftyp_minor(major, 0, compatible)
}

/// `ftyp` with `major`, `minor` and the `compatible` brands.
pub(crate) fn ftyp_minor(major: &[u8; 4], minor: u32, compatible: &[&[u8; 4]]) -> Node<'static> {
    let mut payload = major.to_vec();
    payload.extend_from_slice(&minor.to_be_bytes());
    for brand in compatible {
        payload.extend_from_slice(*brand);
    }
    Node::leaf(b"ftyp", payload)
}

/// The `fill` of [`write_head`] for a movie without parts of a source.
pub(crate) fn no_pictures<W>(_: &mut W, _: u64, _: u64) -> Result<(), ExtractError> {
    Err(overflow().into())
}

/// Writes `ftyp`, `moov` and the `mdat` header to `out`, and with `fill` the
/// cover pictures, which are ranges of the source. The chunks of the
/// tracks follow in `mdat` in the order of [`interleave`]; returns the
/// offset of the first sample byte, and the number of sample bytes.
///
/// The chunk offsets depend on the movie box size, whose only variable part
/// is the offset width: 8 bytes per chunk with `co64`, 4 with `stco`. The
/// movie box is first sized without building `stsc` or the offsets.
pub(crate) fn write_head<W: Write>(
    out: &mut W,
    ftyp: Node<'_>,
    movie: &MovieBox<'_>,
    tracks: Vec<TrackBox<'_>>,
    ties: Ties,
    fill: &mut Fill<'_, W, ExtractError>,
) -> Result<(u64, u64), ExtractError> {
    let data_bytes = tracks
        .iter()
        .try_fold(0u64, |sum, t| sum.checked_add(t.tables.data_bytes))
        .ok_or_else(overflow)?;
    let chunks = tracks.iter().fold(0u64, |sum, t| {
        sum.saturating_add(u64::from(t.tables.chunk_count()))
    });
    let mdat_header = header_len(data_bytes);
    let sized = tracks
        .iter()
        .map(|t| t.tables.sized_boxes(true))
        .collect::<Result<Vec<_>, _>>()?;
    let wide = moov(movie, &tracks, sized).len();
    let narrow = wide
        .checked_sub(chunks.saturating_mul(4))
        .ok_or_else(overflow)?;
    let end = |moov_len: u64| {
        ftyp.len()
            .checked_add(moov_len)
            .and_then(|n| n.checked_add(mdat_header))
            .and_then(|n| n.checked_add(data_bytes))
            .ok_or_else(overflow)
    };
    let co64 = Tables::needs_co64(end(narrow)?);
    let moov_len = if co64 { wide } else { narrow };
    let data_start = end(moov_len)?
        .checked_sub(data_bytes)
        .ok_or_else(overflow)?;
    let tables: Vec<&Tables> = tracks.iter().map(|t| t.tables).collect();
    let mut offsets = tables
        .iter()
        .map(|t| t.offset_table(co64))
        .collect::<Result<Vec<_>, _>>()?;
    let mut at = data_start;
    interleave(&tables, ties, |track, chunk| -> Result<(), Error> {
        let table = offsets.get_mut(track).ok_or_else(overflow)?;
        push_offset(table, at, co64)?;
        at = at.checked_add(chunk.bytes).ok_or_else(overflow)?;
        Ok(())
    })?;
    let built = tracks
        .iter()
        .zip(offsets)
        .map(|(t, offsets)| t.tables.boxes(offsets, co64))
        .collect::<Result<Vec<_>, _>>()?;
    let moov = moov(movie, &tracks, built);
    if moov.len() != moov_len {
        return Err(overflow().into());
    }
    ftyp.write(out)?;
    moov.write_with(out, fill)?;
    // Only the tables and the copy buffer stay allocated while samples are
    // copied.
    drop(moov);
    drop((ftyp, tracks));
    write_header(out, b"mdat", data_bytes)?;
    Ok((data_start, data_bytes))
}

/// [`write_head`] for a movie timescale that the writer chose: one that FFmpeg
/// can read.
pub(crate) fn write_readable_head<W: Write>(
    out: &mut W,
    ftyp: Node<'_>,
    mut movie: MovieBox<'_>,
    mut tracks: Vec<TrackBox<'_>>,
    ties: Ties,
    fill: &mut Fill<'_, W, ExtractError>,
) -> Result<(u64, u64), ExtractError> {
    make_readable(&mut movie, &mut tracks);
    write_head(out, ftyp, &movie, tracks, ties, fill)
}

/// Whether a movie timescale can be one that [`make_readable`] halved. Its
/// ticks last less than a nanosecond, and an edit in them can be one tick off.
pub(crate) fn fine(movie_timescale: u32) -> bool {
    (1 << 30..1 << 31).contains(&movie_timescale)
}

/// Halves a movie timescale above 31 bits: FFmpeg reads the field as a signed
/// number and takes such a one for 1. Each edit then ends at its exact end
/// rounded up, less than a nanosecond later, and lasts at least one tick, as a
/// duration of 0 has another meaning.
fn make_readable(movie: &mut MovieBox<'_>, tracks: &mut [TrackBox<'_>]) {
    let from = movie.timescale;
    if i32::try_from(from).is_ok() {
        return;
    }
    let to = from / 2;
    movie.timescale = to;
    let scale = |ticks: u64| {
        let ticks = (u128::from(ticks) * u128::from(to)).div_ceil(u128::from(from));
        u64::try_from(ticks).unwrap_or(u64::MAX)
    };
    movie.duration = scale(movie.duration);
    for track in tracks {
        track.duration = scale(track.duration);
        let (mut exact, mut end) = (0u64, 0u64);
        for edit in track.edits.to_mut().iter_mut().filter(|e| e.duration != 0) {
            exact = exact.saturating_add(edit.duration);
            let next = scale(exact).max(end.saturating_add(1));
            edit.duration = next.saturating_sub(end);
            end = next;
        }
        separate(track.edits.to_mut(), to, track.media_timescale);
    }
}

/// Undoes overlaps of media edits that rounding made, as a list with one is
/// outside the edit model (docs/design/edit-lists.md, decision 1). An edit that
/// ends after the next one's media starts goes on in its place, or where an
/// empty edit follows, ends earlier and leaves it the time.
pub(crate) fn separate(edits: &mut Vec<EditEntry>, movie_timescale: u32, media_timescale: u32) {
    let (movie, media) = (u64::from(movie_timescale), u64::from(media_timescale));
    // Ticks between the media times of two edits, if the first lasts longer. A
    // time is off by less than a tick of the movie and half a tick of the
    // media: a longer overlap is the source's own.
    let most = movie.div_ceil(media.max(1)).saturating_add(1);
    let room = |before: &EditEntry, edit: &EditEntry| {
        let apart = u64::try_from(edit.media_time.checked_sub(before.media_time)?).ok()?;
        let ticks = u128::from(apart) * u128::from(movie);
        let room = u64::try_from(ticks.checked_div(u128::from(media))?).ok()?;
        let over = before.duration.checked_sub(room)?;
        (1..=most).contains(&over).then_some(room)
    };
    let mut last: Option<usize> = None;
    let mut kept = 0usize;
    for index in 0..edits.len() {
        let Some(edit) = edits.get(index).copied() else {
            break;
        };
        if edit.media_time >= 0 {
            let at = last.unwrap_or(kept);
            let follows = at.saturating_add(1) == kept;
            if let Some([before, rest @ ..]) = edits.get_mut(at..kept)
                && let Some(room) = room(before, &edit)
            {
                if follows {
                    before.duration = before.duration.saturating_add(edit.duration);
                    continue;
                }
                if room == 0 {
                    before.media_time = -1;
                } else if let Some(gap) = rest.first_mut() {
                    let over = before.duration.saturating_sub(room);
                    before.duration = room;
                    gap.duration = gap.duration.saturating_add(over);
                }
            }
            last = Some(kept);
        }
        if let Some(place) = edits.get_mut(kept) {
            *place = edit;
        }
        kept = kept.saturating_add(1);
    }
    edits.truncate(kept);
}

/// How chunks that start at the same time are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ties {
    /// The earlier track first.
    TrackOrder,
    /// The smaller chunk first, then the earlier track: a stream's small
    /// first chunk (audio, say) is not stored after a very large one.
    SmallerFirst,
}

/// The time at which a track with these edits starts to decode, in media
/// ticks. A delay that ends between two ticks is refused, or with
/// `round_delay` or less than a movie tick from one on a [`fine`] clock counts
/// as the nearest one, as `ffmpeg` reads it.
pub(crate) fn edited_decode_start(
    edits: &[EditEntry],
    media_timescale: u32,
    movie_timescale: u32,
    round_delay: bool,
) -> Result<i64, Error> {
    let unsupported = |reason| Error::Unsupported { reason };
    let (delay, media) = match edits {
        [] => (0, None),
        [media] if media.media_time >= 0 => (0, Some(media)),
        [empty, media] if empty.media_time == -1 && media.media_time >= 0 => {
            (empty.duration, Some(media))
        }
        _ => return Err(unsupported("packet ordering needs simple edits")),
    };
    if edits.iter().any(|edit| edit.rate != UNIT_RATE) {
        return Err(unsupported("packet ordering needs unit-rate edits"));
    }
    let ticks = u128::from(delay) * u128::from(media_timescale);
    let after = ticks % u128::from(movie_timescale);
    let off = after.min(u128::from(movie_timescale) - after);
    let near = fine(movie_timescale) && off < u128::from(media_timescale);
    if off != 0 && !round_delay && !near {
        return Err(unsupported("packet ordering needs an exact edit delay"));
    }
    let origin = i128::from(rescale(delay, movie_timescale, media_timescale)?)
        - i128::from(media.map_or(0, |edit| edit.media_time));
    i64::try_from(origin).map_err(|_| overflow())
}

/// Calls `f` with every chunk of every track, as `(track, chunk)`, in the
/// order they are stored: by decode time in seconds, ties ordered by
/// `ties`, so that the tracks alternate about once a second. One track's
/// chunks come in their own order.
///
/// The per-track cursors and the queue of their next chunks are allocated
/// once, before the first call, so the copy pass that runs inside allocates
/// nothing beyond the copy buffer. The queue holds the tracks other than the
/// one being stored: a chunk costs one comparison, and a logarithm of the
/// number of tracks only where another track follows.
pub(crate) fn interleave<E: From<Error>>(
    tracks: &[&Tables],
    ties: Ties,
    mut f: impl FnMut(usize, Chunk) -> Result<(), E>,
) -> Result<(), E> {
    let mut cursors: Vec<ChunkIter<'_>> = Vec::new();
    cursors
        .try_reserve_exact(tracks.len())
        .map_err(|_| E::from(overflow()))?;
    let mut queue = BinaryHeap::new();
    queue
        .try_reserve_exact(tracks.len())
        .map_err(|_| E::from(overflow()))?;
    for (index, tables) in tracks.iter().enumerate() {
        let mut chunks = tables.chunks();
        if let Some(chunk) = chunks.next().transpose()? {
            queue.push(Reverse(Next::new(index, tables, chunk, 0, ties)));
        }
        cursors.push(chunks);
    }
    let Some(Reverse(mut next)) = queue.pop() else {
        return Ok(());
    };
    loop {
        let index = next.index;
        f(index, next.chunk)?;
        let (Some(chunks), Some(tables)) = (cursors.get_mut(index), tracks.get(index)) else {
            return Err(overflow().into());
        };
        if let Some(chunk) = chunks.next().transpose().map_err(E::from)? {
            let sample = next.sample.saturating_add(next.chunk.samples);
            next = Next::new(index, tables, chunk, sample, ties);
            if let Some(mut first) = queue.peek_mut()
                && first.0 < next
            {
                core::mem::swap(&mut first.0, &mut next);
            }
        } else if let Some(Reverse(first)) = queue.pop() {
            next = first;
        } else {
            return Ok(());
        }
    }
}

/// A track's next chunk, ordered by decode time in seconds, then as
/// `ties` says.
struct Next {
    index: usize,
    timescale: u32,
    time: i128,
    chunk: Chunk,
    /// The chunk's first sample, from 0.
    sample: u32,
    ties: Ties,
}

impl Next {
    fn new(index: usize, tables: &Tables, chunk: Chunk, sample: u32, ties: Ties) -> Self {
        Self {
            index,
            timescale: tables.timescale(),
            time: tables.order_time(&chunk, sample),
            chunk,
            sample,
            ties,
        }
    }
}

impl Ord for Next {
    fn cmp(&self, other: &Self) -> Ordering {
        // start / timescale compared exactly: a / b < c / d iff a d < c b.
        let mine = self.time * i128::from(other.timescale);
        let theirs = other.time * i128::from(self.timescale);
        let size = match self.ties {
            Ties::TrackOrder => Ordering::Equal,
            Ties::SmallerFirst => self.chunk.bytes.cmp(&other.chunk.bytes),
        };
        mine.cmp(&theirs)
            .then(size)
            .then(self.index.cmp(&other.index))
    }
}

impl PartialOrd for Next {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Next {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Next {}

fn moov<'a>(
    movie: &'a MovieBox<'_>,
    tracks: &'a [TrackBox<'_>],
    tables: Vec<Vec<Node<'a>>>,
) -> Node<'a> {
    let next_id = tracks
        .iter()
        .map(|t| t.track_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut children = vec![mvhd(movie, next_id)];
    for (track, tables) in tracks.iter().zip(tables) {
        children.push(trak(track, tables));
    }
    children.extend(movie.extra.iter().map(copied));
    Node::parent(b"moov", children)
}

fn copied<'a>(b: &'a CopiedBox<'_>) -> Node<'a> {
    Node::Leaf {
        kind: b.kind,
        head: Vec::new(),
        body: if b.pictures.is_empty() {
            Body::Bytes(Cow::Borrowed(&b.payload))
        } else {
            Body::Pictures(&b.payload, &b.pictures)
        },
    }
}

pub(crate) fn trak<'a>(track: &'a TrackBox<'_>, tables: Vec<Node<'a>>) -> Node<'a> {
    let mut stbl = vec![Node::full(b"stsd", 0, 0, &track.stsd)];
    stbl.extend(tables);
    stbl.extend(track.stbl_extra.iter().map(copied));
    let dref = {
        let mut payload = 1u32.to_be_bytes().to_vec();
        // A self-contained `url ` entry (flags 1).
        payload.extend_from_slice(&[0, 0, 0, 12, b'u', b'r', b'l', b' ', 0, 0, 0, 1]);
        Node::full(b"dref", 0, 0, &payload)
    };
    let header = match track.media {
        // graphicsmode 0 (copy), opcolor 0; flags 1 (14496-12 12.1.2).
        Media::Video { .. } => Node::full(b"vmhd", 0, 1, &[0; 8]),
        Media::Audio => Node::full(b"smhd", 0, 0, &[0; 4]),
        Media::Timecode => Node::full(b"nmhd", 0, 0, &[]),
        Media::Chapters => {
            // graphicsmode 0x40 (dither copy), opcolor grey, balance 0.
            let base = [0, 0x40, 0x80, 0, 0x80, 0, 0x80, 0, 0, 0, 0, 0];
            let text = Node::Leaf {
                kind: *b"text",
                head: matrix(&UNITY),
                body: crate::boxes::Body::Bytes(Cow::Borrowed(&[])),
            };
            Node::parent(b"gmhd", vec![Node::full(b"gmin", 0, 0, &base), text])
        }
    };
    let minf = Node::parent(
        b"minf",
        vec![
            header,
            Node::parent(b"dinf", vec![dref]),
            Node::parent(b"stbl", stbl),
        ],
    );
    let mdia = Node::parent(
        b"mdia",
        vec![mdhd(track), hdlr(&track.media, track.handler_name), minf],
    );
    let mut trak = vec![tkhd(track)];
    if !track.edits.is_empty() {
        trak.push(Node::parent(b"edts", vec![elst(&track.edits)]));
    }
    trak.push(mdia);
    trak.extend(track.extra.iter().map(copied));
    Node::parent(b"trak", trak)
}

/// Times and a duration, with version 1 when any value needs 64 bits
/// (14496-12 8.2.2, 8.3.2, 8.4.2).
fn times(
    created: u64,
    modified: Option<u64>,
    timescale: Option<u32>,
    track_id: Option<u32>,
    duration: u64,
) -> (u8, Vec<u8>) {
    let modified = modified.unwrap_or(created);
    let wide = u32::try_from(created).is_err()
        || u32::try_from(modified).is_err()
        || u32::try_from(duration).is_err();
    let put = |out: &mut Vec<u8>, value: u64| match u32::try_from(value) {
        Ok(compact) if !wide => out.extend_from_slice(&compact.to_be_bytes()),
        _ => out.extend_from_slice(&value.to_be_bytes()),
    };
    let mut out = Vec::with_capacity(32);
    put(&mut out, created);
    put(&mut out, modified);
    if let Some(timescale) = timescale {
        out.extend_from_slice(&timescale.to_be_bytes());
    }
    if let Some(id) = track_id {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&[0; 4]);
    }
    put(&mut out, duration);
    (u8::from(wide), out)
}

fn matrix(values: &[i32; 9]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

pub(crate) fn mvhd(movie: &MovieBox<'_>, next_id: u32) -> Node<'static> {
    let (version, mut payload) = times(
        movie.created,
        movie.modified,
        Some(movie.timescale),
        None,
        movie.duration,
    );
    payload.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    payload.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    payload.extend_from_slice(&[0; 10]);
    payload.extend_from_slice(&matrix(&UNITY));
    payload.extend_from_slice(&[0; 24]);
    payload.extend_from_slice(&next_id.to_be_bytes());
    Node::full(b"mvhd", version, 0, &payload)
}

fn tkhd(track: &TrackBox<'_>) -> Node<'static> {
    let (version, mut payload) = times(
        track.created,
        track.modified,
        None,
        Some(track.track_id),
        track.duration,
    );
    payload.extend_from_slice(&[0; 8]);
    let header = track.header;
    payload.extend_from_slice(&header.layer.to_be_bytes());
    payload.extend_from_slice(&header.alternate_group.to_be_bytes());
    let (volume, values, (width, height)) = match &track.media {
        Media::Video { matrix, size } => (0i16, matrix, *size),
        Media::Audio => (header.volume, &UNITY, (0, 0)),
        Media::Timecode | Media::Chapters => (0, &UNITY, (0, 0)),
    };
    payload.extend_from_slice(&volume.to_be_bytes());
    payload.extend_from_slice(&[0; 2]);
    payload.extend_from_slice(&matrix(values));
    payload.extend_from_slice(&width.to_be_bytes());
    payload.extend_from_slice(&height.to_be_bytes());
    Node::full(b"tkhd", version, header.flags, &payload)
}

fn elst(edits: &[EditEntry]) -> Node<'static> {
    let wide = edits
        .iter()
        .any(|e| u32::try_from(e.duration).is_err() || i32::try_from(e.media_time).is_err());
    let mut payload = u32::try_from(edits.len())
        .unwrap_or(u32::MAX)
        .to_be_bytes()
        .to_vec();
    for edit in edits {
        if wide {
            payload.extend_from_slice(&edit.duration.to_be_bytes());
            payload.extend_from_slice(&edit.media_time.to_be_bytes());
        } else {
            payload.extend_from_slice(
                &u32::try_from(edit.duration)
                    .unwrap_or(u32::MAX)
                    .to_be_bytes(),
            );
            payload.extend_from_slice(&i32::try_from(edit.media_time).unwrap_or(-1).to_be_bytes());
        }
        payload.extend_from_slice(&edit.rate.to_be_bytes());
    }
    Node::full(b"elst", u8::from(wide), 0, &payload)
}

fn mdhd(track: &TrackBox<'_>) -> Node<'static> {
    let (version, mut payload) = times(
        track.media_created,
        track.media_modified,
        Some(track.media_timescale),
        None,
        track.media_duration,
    );
    // ISO 639-2/T code, three 5-bit letters offset by 0x60.
    let [a, b, c] = track
        .language
        .map(|l| u16::from(l.saturating_sub(0x60) & 0x1f));
    payload.extend_from_slice(&((a << 10) | (b << 5) | c).to_be_bytes());
    payload.extend_from_slice(&[0; 2]);
    Node::full(b"mdhd", version, 0, &payload)
}

/// The handler box: the name is a null-terminated UTF-8 string (ISO/IEC
/// 14496-12 8.4.3.3).
fn hdlr(media: &Media, name: Option<&str>) -> Node<'static> {
    let (kind, generic) = match media {
        Media::Video { .. } => (b"vide", "VideoHandler"),
        Media::Audio => (b"soun", "SoundHandler"),
        Media::Timecode => (b"tmcd", "VideoHandler"),
        Media::Chapters => (b"text", "SubtitleHandler"),
    };
    let name = name
        .and_then(|n| n.split('\0').next())
        .filter(|n| !n.is_empty())
        .unwrap_or(generic);
    let mut payload = vec![0; 4];
    payload.extend_from_slice(kind);
    payload.extend_from_slice(&[0; 12]);
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);
    Node::full(b"hdlr", 0, 0, &payload)
}

/// `value` ticks of `from` per second, in ticks of `to` per second, rounded
/// to the nearest tick. `from` is never 0 (checked by the callers).
pub(crate) fn rescale(value: u64, from: u32, to: u32) -> Result<u64, Error> {
    let scaled = u128::from(value)
        .checked_mul(u128::from(to))
        .and_then(|n| n.checked_add(u128::from(from / 2)))
        .and_then(|n| n.checked_div(u128::from(from)))
        .ok_or_else(overflow)?;
    u64::try_from(scaled).map_err(|_| overflow())
}

/// [`rescale`] to the next tick instead of the nearest: a length that must
/// not end before what it covers.
pub(crate) fn rescale_up(value: u64, from: u32, to: u32) -> Result<u64, Error> {
    let scaled = u128::from(value) * u128::from(to);
    if from == 0 {
        return Err(overflow());
    }
    u64::try_from(scaled.div_ceil(from.into())).map_err(|_| overflow())
}

/// The track's language as an ISO 639-2/T code: the media header's code, or
/// for a QuickTime Macintosh language code (below `0x400`) the code of that
/// language, else `und`.
pub(crate) fn language(track: &Track) -> [u8; 3] {
    track
        .language
        .filter(|l| l.iter().all(u8::is_ascii_lowercase))
        .or_else(|| macintosh_language(track.language_code))
        .unwrap_or(*b"und")
}

/// ISO 639-2/T codes of the QuickTime Macintosh language codes (QuickTime
/// File Format, "Language code values").
fn macintosh_language(code: u16) -> Option<[u8; 3]> {
    const CODES: [&[u8; 3]; 95] = [
        b"eng", b"fra", b"deu", b"ita", b"nld", b"swe", b"spa", b"dan", b"por", b"nor", // 0
        b"heb", b"jpn", b"ara", b"fin", b"ell", b"isl", b"mlt", b"tur", b"hrv", b"zho", // 10
        b"urd", b"hin", b"tha", b"kor", b"lit", b"pol", b"hun", b"est", b"lav", b"smi", // 20
        b"fao", b"fas", b"rus", b"zho", b"nld", b"gle", b"sqi", b"ron", b"ces", b"slk", // 30
        b"slv", b"yid", b"srp", b"mkd", b"bul", b"ukr", b"bel", b"uzb", b"kaz", b"aze", // 40
        b"aze", b"hye", b"kat", b"ron", b"kir", b"tgk", b"tuk", b"mon", b"mon", b"pus", // 50
        b"kur", b"kas", b"snd", b"bod", b"nep", b"san", b"mar", b"ben", b"asm", b"guj", // 60
        b"pan", b"ori", b"mal", b"kan", b"tam", b"tel", b"sin", b"mya", b"khm", b"lao", // 70
        b"vie", b"ind", b"tgl", b"msa", b"msa", b"amh", b"tir", b"orm", b"som", b"swa", // 80
        b"kin", b"run", b"nya", b"mlg", b"epo", // 90
    ];
    const HIGH: [&[u8; 3]; 11] = [
        b"cym", b"eus", b"cat", b"lat", b"que", b"grn", b"aym", b"tat", b"uig", b"dzo", b"jav",
    ];
    let index = usize::from(code);
    match index {
        0..=94 => CODES.get(index).map(|c| **c),
        128..=138 => HIGH.get(index.saturating_sub(128)).map(|c| **c),
        _ => None,
    }
}

pub(crate) fn overflow() -> Error {
    Error::Overflow { offset: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_movie_timescale_above_31_bits_is_halved() {
        let tables = Tables::new(48_000, 1000);
        let halved = |timescale, edits: &[(u64, i64)]| {
            let duration = edits.iter().map(|e| e.0).sum();
            let mut movie = MovieBox {
                timescale,
                created: 0,
                modified: None,
                duration,
                extra: Vec::new(),
            };
            let edits = edits.iter().map(|(duration, media_time)| EditEntry {
                duration: *duration,
                media_time: *media_time,
                rate: UNIT_RATE,
            });
            let mut tracks = [TrackBox {
                track_id: 1,
                media: Media::Audio,
                handler_name: None,
                header: TrackFlags::DEFAULT,
                created: 0,
                modified: None,
                media_created: 0,
                media_modified: None,
                language: *b"und",
                media_timescale: 48_000,
                media_duration: 0,
                duration,
                edits: Cow::Owned(edits.collect()),
                stsd: Vec::new(),
                tables: &tables,
                extra: Vec::new(),
                stbl_extra: Vec::new(),
            }];
            make_readable(&mut movie, &mut tracks);
            let [track] = tracks;
            let edits = track.edits.iter().map(|e| (e.duration, e.media_time));
            let durations = (movie.duration, track.duration);
            (movie.timescale, durations, edits.collect::<Vec<_>>())
        };
        // Each ends where it did, or half a tick later; none adds up.
        let edits = [(0, -1), (1_000_001, -1), (2_000_000_001, 0), (3, 9), (4, 2)];
        let shown = vec![(0, -1), (500_001, -1), (1_000_000_000, 0), (2, 9), (2, 2)];
        let wanted = (2_000_000_000, (1_000_500_005, 1_000_500_005), shown);
        assert_eq!(halved(4_000_000_000, &edits), wanted);
        // None of them gets a length of 0, which has another meaning.
        let short = halved(1 << 31, &[(1, -1), (1, 0), (1, 5)]);
        assert_eq!(short.2, [(1, -1), (1, 0), (1, 5)]);
        // The second goes on where the first ended, also rounded.
        let met = halved(48_000 * 66_667, &[(66_667, 0), (66_667, 1)]);
        assert_eq!(met.2, [(66_667, 0)]);
        let largest = i32::MAX as u32;
        assert_eq!(halved(largest, &[(5, 0)]), (largest, (5, 5), vec![(5, 0)]));
    }

    #[test]
    fn overlaps_that_rounding_made_are_undone() {
        let separated = |movie, media, edits: &[(u64, i64)]| {
            let edits = edits.iter().map(|(duration, media_time)| EditEntry {
                duration: *duration,
                media_time: *media_time,
                rate: UNIT_RATE,
            });
            let mut edits: Vec<_> = edits.collect();
            separate(&mut edits, movie, media);
            let edits = edits.iter().map(|e| (e.duration, e.media_time));
            edits.collect::<Vec<_>>()
        };
        // 1,000 media ticks last 22,675.7 movie ticks.
        let clocks = |edits: &[(u64, i64)]| separated(1_000_000, 44_100, edits);
        let whole = [(22_675, 0), (5, -1), (7, 1000)];
        assert_eq!(clocks(&whole), whole);
        // The next edit goes on where the first one ends.
        assert_eq!(
            clocks(&[(22_676, 0), (22_676, 1000), (9, 5000)]),
            [(45_352, 0), (9, 5000)]
        );
        let gap = [(3, -1), (22_676, 0), (5, -1), (2, -1), (7, 1000)];
        let parted = [(3, -1), (22_675, 0), (6, -1), (2, -1), (7, 1000)];
        assert_eq!(clocks(&gap), parted);
        // Both start at the same media time: nothing is left of the first.
        let same = [(4, 1000), (5, -1), (7, 1000)];
        assert_eq!(clocks(&same), [(4, -1), (5, -1), (7, 1000)]);
        // Overlaps that no rounding makes stay, as the source has them.
        for edits in [[(30_000, 0), (7, 1000)], [(7, 1000), (7, 0)]] {
            assert_eq!(clocks(&edits), edits);
        }
        // A movie tick longer than a media tick.
        assert_eq!(separated(1000, 44_100, &[(23, 0), (40, 1000)]), [(63, 0)]);
    }

    #[test]
    fn a_delay_a_tick_off_on_a_fine_clock_is_a_whole_one() {
        let edit = |duration, media_time| EditEntry {
            duration,
            media_time,
            rate: UNIT_RATE,
        };
        // 29,863 samples are 746,622,430.5 ticks of the finer clock.
        let start = |delay, clock| {
            let edits = [edit(delay, -1), edit(1000, 0)];
            edited_decode_start(&edits, 44_100, clock, false).ok()
        };
        let clock = 1_102_566_150;
        let exact = 29_863 * u64::from(clock) / 44_100;
        assert_eq!(start(exact, clock), Some(29_863));
        assert_eq!(start(exact + 1, clock), Some(29_863));
        assert_eq!(start(exact + 3, clock), None);
        assert_eq!(start(exact - 2, clock), None);
        assert_eq!(start(29_863 * 100 + 1, 4_410_000), None);
    }

    /// The order by definition: of every track's next chunk, the least time in
    /// seconds, then the tie rule, then the earlier track.
    fn by_definition(tracks: &[&Tables], ties: Ties) -> Vec<(usize, Chunk)> {
        let mut left: Vec<Vec<(i128, Chunk)>> = tracks
            .iter()
            .map(|tables| {
                let mut sample = 0;
                let mut chunks: Vec<_> = tables
                    .chunks()
                    .map(|chunk| {
                        let chunk = chunk.unwrap();
                        let time = tables.order_time(&chunk, sample);
                        sample += chunk.samples;
                        (time, chunk)
                    })
                    .collect();
                chunks.reverse();
                chunks
            })
            .collect();
        let mut order = Vec::new();
        while let Some(track) = (0..tracks.len())
            .filter(|track| !left[*track].is_empty())
            .min_by(|a, b| {
                let ((time, chunk), (other_time, other)) =
                    (left[*a].last().unwrap(), left[*b].last().unwrap());
                let size = match ties {
                    Ties::TrackOrder => Ordering::Equal,
                    Ties::SmallerFirst => chunk.bytes.cmp(&other.bytes),
                };
                (time * i128::from(tracks[*b].timescale()))
                    .cmp(&(other_time * i128::from(tracks[*a].timescale())))
                    .then(size)
                    .then(a.cmp(b))
            })
        {
            order.push((track, left[track].pop().unwrap().1));
        }
        order
    }

    #[test]
    fn chunks_of_many_tracks_are_stored_by_time_then_ties() {
        // Timescale, sample duration, samples, first size, decode start.
        let shapes = [
            (1000, 40, 25, 900, 0),
            (48_000, 1024, 47, 300, -1024),
            (90_000, 3600, 10, 200, 0),
            (1000, 40, 0, 1, 0),
            (1000, 40, 25, 100, 0),
            (600, 24, 40, 500, 240),
        ];
        for chunk_bytes in [0, 700] {
            let tables: Vec<Tables> = shapes
                .iter()
                .map(|(timescale, duration, samples, size, start)| {
                    let mut tables = Tables::with_chunk_bytes(*timescale, 1 << 20, chunk_bytes);
                    tables.decode_start = *start;
                    for sample in 0..*samples {
                        tables
                            .push(size + sample % 3, *duration, sample % 8 == 0)
                            .unwrap();
                        if sample == 9 {
                            tables.order_earlier(2 * duration);
                        }
                    }
                    tables
                })
                .collect();
            for count in 0..=shapes.len() {
                let tracks: Vec<&Tables> = tables.iter().take(count).collect();
                for ties in [Ties::TrackOrder, Ties::SmallerFirst] {
                    let mut order = Vec::new();
                    interleave(&tracks, ties, |track, chunk| {
                        order.push((track, chunk));
                        Ok::<_, Error>(())
                    })
                    .unwrap();
                    assert_eq!(order, by_definition(&tracks, ties), "{count} {ties:?}");
                }
            }
        }
    }
}
