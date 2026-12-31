//! The cover pictures of a movie's item lists, copied from the source to the
//! output without being held in memory (`docs/design/compat-cli.md`, "Cover
//! pictures"). The metadata boxes around them are kept as [`RawBox`]es in which
//! each picture's `data` box is a marker, so that they can be edited like any
//! other; [`copied`] puts the pictures back.

use crate::ExtractError;
use crate::copy::COPY_BUFFER;
use crate::moov::{CopiedBox, overflow};
use crate::mux::RawBox;
use crate::remux::Level;
use coreav_isobmff::metadata;
use coreav_isobmff::{BoxHeader, Error, FourCc, Parsed, Source, parse_box_header};
use std::borrow::Cow;
use std::io::Write;

/// The most bytes of cover pictures in one output.
const COVER_BYTES: u64 = 16 << 20;

/// A metadata box above this size is read without its cover pictures.
pub(crate) const LARGE_BOX: u64 = 1 << 20;

/// The size of a marker: that of a `data` box without its value.
const MARKER: u64 = 16;

/// Bytes of the source: where they start, and how many or where they end.
type Range = (u64, u64);

/// A cover picture that a marker stands for.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    /// Where the value of its `data` box starts in the source.
    pub(crate) offset: u64,
    size: u64,
    /// How much shorter the marker is than the `data` box.
    pub(crate) cut: u64,
    /// Whether the output cannot have it for [`COVER_BYTES`].
    pub(crate) over: bool,
}

/// The cover pictures taken out of the movie's metadata boxes.
pub(crate) struct Covers {
    places: Vec<Place>,
    /// Which of the movie's copied boxes have markers.
    pub(crate) marked: Vec<usize>,
    left: u64,
}

impl Default for Covers {
    fn default() -> Self {
        Self {
            places: Vec::new(),
            marked: Vec::new(),
            left: COVER_BYTES,
        }
    }
}

impl Covers {
    /// The picture that a box of type `kind` in an item stands for.
    pub(crate) fn place(&self, kind: FourCc) -> Option<Place> {
        let [0xFF, high, middle, low] = kind.0 else {
            return None;
        };
        let index = u32::from_be_bytes([0, high, middle, low]);
        self.places.get(usize::try_from(index).ok()?).copied()
    }

    /// The payload of the `udta` or `meta` box `header` without the values of
    /// its cover pictures, of which `wanted` says those the output has. `None`
    /// when what remains is larger than `room`, or cannot be marked.
    pub(crate) fn reduce<S: Source>(
        &mut self,
        source: &mut S,
        header: &BoxHeader,
        wanted: impl Fn(u64) -> bool,
        room: u64,
    ) -> Result<Option<Vec<u8>>, Error> {
        let before = (self.places.len(), self.left);
        let mut reader = Reader {
            source,
            covers: self,
            wanted: &wanted,
            room: usize::try_from(room).unwrap_or(usize::MAX),
            out: Vec::new(),
        };
        let whole = (header.payload_offset(), header.end());
        let read = reader.read(Level::of(header.kind), whole, &[])?;
        let payload = read.map(|()| reader.out);
        if payload.is_none() {
            self.places.truncate(before.0);
            self.left = before.1;
        }
        Ok(payload)
    }
}

/// The keys of a `keys` box ([`metadata::keys`]). Every reader of item lists
/// reads them here, once for each `meta` box.
pub(crate) fn listed_keys(payload: &[u8]) -> Option<Vec<(FourCc, &[u8])>> {
    let keys = metadata::keys(payload)?;
    #[cfg(test)]
    tests::step(keys.len());
    Some(keys)
}

struct Reader<'a, S> {
    source: &'a mut S,
    covers: &'a mut Covers,
    wanted: &'a dyn Fn(u64) -> bool,
    room: usize,
    out: Vec<u8>,
}

impl<S: Source> Reader<'_, S> {
    /// Adds the payload from `start` to `end` of a box at `level`, or says
    /// `None` as [`Covers::reduce`] does.
    fn read(
        &mut self,
        level: Level,
        (start, end): Range,
        keys: &[(FourCc, &[u8])],
    ) -> Result<Option<()>, Error> {
        let mut at = start;
        if level == Level::Meta && end.saturating_sub(start) >= 8 {
            let mut head = [0; 8];
            self.source.read_exact_at(start, &mut head)?;
            if !head.ends_with(b"hdlr") {
                at = start.saturating_add(4);
                if self.copy(start, at)?.is_none() {
                    return Ok(None);
                }
            }
        }
        let own_keys = match level {
            Level::Meta => match self.keys((at, end))? {
                Some(keys) => keys,
                None => return Ok(None),
            },
            _ => Vec::new(),
        };
        let own_keys = listed_keys(&own_keys).unwrap_or_default();
        while let Some(child) = self.child(at, end)? {
            let next = child.end();
            let inner = level.child(child.kind);
            let body = (child.payload_offset(), next);
            let item = level == Level::Item;
            if item && child.kind.0.first() == Some(&0xFF) {
                return Ok(None);
            }
            let value = child.payload_offset().saturating_add(8);
            let read = if item && child.kind.0 == *b"data" && value < next {
                self.mark(&child, value)?
            } else if inner == Level::Other
                || inner == Level::Item && !metadata::is_cover_entry(child.kind, keys)
            {
                let from = self.out.len();
                let copied = self.copy(at, next)?;
                let body = from.saturating_add(child.header_len.into());
                let body = self.out.get(body..).unwrap_or_default();
                if inner == Level::Item && has_markers(body) {
                    return Ok(None);
                }
                copied
            } else {
                self.container(
                    inner,
                    at,
                    body,
                    if level == Level::Meta {
                        &own_keys
                    } else {
                        keys
                    },
                )?
            };
            if read.is_none() {
                return Ok(None);
            }
            at = next;
        }
        self.copy(at, end)
    }

    /// The payload of the `keys` box among the children of a `meta` box, empty
    /// without one. `None` when it is larger than the room or lacks a key that
    /// it counts, so that a keyed cover could not be told apart.
    fn keys(&mut self, (mut at, end): Range) -> Result<Option<Vec<u8>>, Error> {
        while let Some(child) = self.child(at, end)? {
            at = child.end();
            if child.kind.0 != *b"keys" {
                continue;
            }
            let start = child.payload_offset();
            let len = usize::try_from(at.saturating_sub(start)).unwrap_or(usize::MAX);
            let mut keys = Vec::new();
            if len > self.room || keys.try_reserve_exact(len).is_err() {
                return Ok(None);
            }
            keys.resize(len, 0);
            self.source.read_exact_at(start, &mut keys)?;
            return Ok(metadata::keys(&keys).is_some().then_some(keys));
        }
        Ok(Some(Vec::new()))
    }

    /// Adds a box whose children are read, with the size they then have.
    fn container(
        &mut self,
        level: Level,
        start: u64,
        body: Range,
        keys: &[(FourCc, &[u8])],
    ) -> Result<Option<()>, Error> {
        let from = self.out.len();
        if self.copy(start, body.0)?.is_none() || self.read(level, body, keys)?.is_none() {
            return Ok(None);
        }
        let size = self.out.len().saturating_sub(from);
        set_size(&mut self.out, from, size as u64)?;
        Ok(Some(()))
    }

    /// Adds the marker of the picture at `value`.
    fn mark(&mut self, data: &BoxHeader, value: u64) -> Result<Option<()>, Error> {
        let size = data.end().saturating_sub(value);
        let rest = self.covers.left.checked_sub(size);
        let wanted = (self.wanted)(value);
        if let Some(rest) = rest.filter(|_| wanted) {
            self.covers.left = rest;
        }
        let index = u32::try_from(self.covers.places.len()).unwrap_or(u32::MAX);
        let [0, high, middle, low] = index.to_be_bytes() else {
            return Ok(None);
        };
        let from = self.out.len();
        if self.copy(value.saturating_sub(8), value)?.is_none() {
            return Ok(None);
        }
        let [.., len] = MARKER.to_be_bytes();
        let head = [0, 0, 0, len, 0xFF, high, middle, low];
        self.out.splice(from..from, head);
        self.covers.places.push(Place {
            offset: value,
            size,
            cut: data.size.saturating_sub(MARKER),
            over: wanted && rest.is_none(),
        });
        Ok(Some(()))
    }

    /// Adds the bytes from `start` to `end` of the source.
    fn copy(&mut self, start: u64, end: u64) -> Result<Option<()>, Error> {
        let have = self.out.len();
        let len = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
        let Some(total) = have.checked_add(len).filter(|total| *total <= self.room) else {
            return Ok(None);
        };
        if self.out.try_reserve(len).is_err() {
            return Ok(None);
        }
        self.out.resize(total, 0);
        let bytes = self.out.get_mut(have..).ok_or_else(overflow)?;
        self.source.read_exact_at(start, bytes)?;
        Ok(Some(()))
    }

    fn child(&mut self, at: u64, end: u64) -> Result<Option<BoxHeader>, Error> {
        #[cfg(test)]
        tests::step(1);
        let room = end.saturating_sub(at);
        let mut head = [0; 32];
        let len = usize::try_from(room).map_or(head.len(), |room| room.min(head.len()));
        let head = head.get_mut(..len).ok_or_else(overflow)?;
        self.source.read_exact_at(at, head)?;
        Ok(match parse_box_header(head, at, room) {
            Ok(Parsed::Done(header)) => Some(header),
            _ => None,
        })
    }
}

/// Whether an item with the children `boxes` has one of a marker's type.
fn has_markers(mut boxes: &[u8]) -> bool {
    while let Ok(Parsed::Done(child)) = parse_box_header(boxes, 0, boxes.len() as u64) {
        if child.kind.0.first() == Some(&0xFF) {
            return true;
        }
        let size = usize::try_from(child.size).unwrap_or(usize::MAX);
        boxes = boxes.get(size..).unwrap_or_default();
    }
    false
}

/// Sets the size of the box whose header starts at `from`.
fn set_size(boxes: &mut [u8], from: usize, size: u64) -> Result<(), Error> {
    let head = boxes.get_mut(from..).ok_or_else(overflow)?;
    let large = head.starts_with(&1u32.to_be_bytes());
    if large {
        let field = head.get_mut(8..16).ok_or_else(overflow)?;
        field.copy_from_slice(&size.to_be_bytes());
    } else {
        let size = u32::try_from(size).map_err(|_| overflow())?;
        let field = head.get_mut(..4).ok_or_else(overflow)?;
        field.copy_from_slice(&size.to_be_bytes());
    }
    Ok(())
}

/// The movie's metadata boxes for the output, with the pictures of `covers` in
/// place of their markers.
pub(crate) fn copied<'a>(
    boxes: &'a [RawBox],
    covers: &Covers,
) -> Result<Vec<CopiedBox<'a>>, Error> {
    let mut out = crate::mux::copied(boxes);
    for index in &covers.marked {
        let copied = out.get_mut(*index).ok_or_else(overflow)?;
        let level = Level::of(FourCc(copied.kind));
        let (mut payload, mut pictures) = (Vec::new(), Vec::new());
        restore(level, &copied.payload, covers, &mut payload, &mut pictures)?;
        copied.payload = Cow::Owned(payload);
        copied.pictures = pictures;
    }
    Ok(out)
}

/// Adds the payload of a box at `level` with `data` boxes in place of the
/// markers, and to `pictures` where each value goes. Returns the size with them.
fn restore(
    level: Level,
    payload: &[u8],
    covers: &Covers,
    out: &mut Vec<u8>,
    pictures: &mut Vec<(usize, Range)>,
) -> Result<u64, Error> {
    let from = out.len();
    let mut added = 0u64;
    let mut at = 0usize;
    if level == Level::Meta && payload.get(4..8) != Some(b"hdlr".as_slice()) {
        at = 4.min(payload.len());
    }
    out.extend_from_slice(payload.get(..at).ok_or_else(overflow)?);
    loop {
        let rest = payload.get(at..).ok_or_else(overflow)?;
        let Ok(Parsed::Done(child)) = parse_box_header(rest, 0, rest.len() as u64) else {
            out.extend_from_slice(rest);
            break;
        };
        let size = usize::try_from(child.size).map_err(|_| overflow())?;
        let bytes = rest.get(..size).ok_or_else(overflow)?;
        let start = out.len();
        let place = covers.place(child.kind).filter(|_| level == Level::Item);
        let inner = level.child(child.kind);
        if let Some(place) = place {
            out.extend_from_slice(bytes);
            let kind = out.get_mut(start + 4..start + 8).ok_or_else(overflow)?;
            kind.copy_from_slice(b"data");
            pictures.push((out.len(), (place.offset, place.size)));
            set_size(out, start, child.size.saturating_add(place.size))?;
            added = added.saturating_add(place.size);
        } else if inner == Level::Other {
            out.extend_from_slice(bytes);
        } else {
            let head = usize::from(child.header_len);
            out.extend_from_slice(bytes.get(..head).ok_or_else(overflow)?);
            let body = bytes.get(head..).ok_or_else(overflow)?;
            let before = pictures.len();
            let whole = restore(inner, body, covers, out, pictures)?;
            if pictures.len() > before {
                set_size(out, start, whole.saturating_add(head as u64))?;
                added = added.saturating_add(whole.saturating_sub(body.len() as u64));
            }
        }
        at = at.saturating_add(size);
    }
    Ok((out.len() - from) as u64 + added)
}

/// Writes the bytes of `source` that [`copied`] leaves to the writer.
pub(crate) fn fill<S: Source, W: Write>(
    source: &mut S,
    out: &mut W,
    (mut offset, mut len): Range,
) -> Result<(), ExtractError> {
    let mut buffer = vec![0; COPY_BUFFER];
    while len > 0 {
        let step = usize::try_from(len).map_or(buffer.len(), |len| len.min(buffer.len()));
        let bytes = buffer.get_mut(..step).ok_or_else(overflow)?;
        source.read_exact_at(offset, bytes)?;
        out.write_all(bytes)?;
        offset = offset.saturating_add(step as u64);
        len = len.saturating_sub(step as u64);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::remux::{Exclude, Retained, tags_without};
    use coreav_isobmff::{Limits, SliceSource};
    use std::cell::Cell;
    use std::collections::BTreeSet;

    thread_local! {
        static STEPS: Cell<usize> = const { Cell::new(0) };
    }

    /// Counts keys and boxes as they are read.
    pub(crate) fn step(count: usize) {
        STEPS.set(STEPS.get() + count);
    }

    fn bx(kind: &[u8], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len() + 8).unwrap();
        [&size.to_be_bytes(), kind, body].concat()
    }

    /// However a box repeats keys, lists, items and boxes, its reading takes no
    /// more steps than it has bytes beside the pictures.
    #[test]
    fn the_steps_are_bounded_by_the_size_of_the_box() {
        let count = 3_000u32;
        let picture = bx(b"data", &vec![1; 1_100_008]);
        let covers = bx(b"ilst", &bx(b"covr", &picture));
        let key = bx(b"mdta", b"");
        let key = [&key[..], &bx(b"mdta", b"com.apple.quicktime.artwork")].concat();
        let entries = [vec![0; 4], (2 * count).to_be_bytes().to_vec()].concat();
        let keys = bx(b"keys", &[entries, key.repeat(count as usize)].concat());
        let item = bx(&2u32.to_be_bytes(), &bx(b"data", &[0; 9]));
        let small = bx(b"covr", &bx(b"data", &[0; 9]));
        for repeated in [
            bx(b"ilst", b""),
            bx(b"ilst", &item),
            bx(b"ilst", &small),
            bx(b"keys", &[0; 8]),
            bx(b"meta", &keys[..16]),
        ] {
            let lists = repeated.repeat(count as usize);
            let one = bx(b"ilst", &[item.clone(), small.clone()].concat().repeat(500));
            let meta = [&[0; 4], &keys[..], &covers, &lists, &one].concat();
            let file = bx(
                b"udta",
                &[bx(b"meta", &meta), repeated.repeat(100)].concat(),
            );
            let len = file.len() as u64;
            let Ok(Parsed::Done(header)) = parse_box_header(&file, 0, len) else {
                panic!("no box");
            };
            let place = file.windows(16).position(|w| w == [1; 16]).unwrap() as u64 + 8;
            let offsets = BTreeSet::from([place]);
            for exclude in [
                Exclude::Extraction {
                    item: None,
                    keep: &offsets,
                },
                Exclude::Values {
                    values: &offsets,
                    false_tags: crate::remux::FalseTags::Gapless,
                },
            ] {
                STEPS.set(0);
                let boxes = tags_without(
                    None,
                    &[header],
                    exclude,
                    &mut SliceSource::new(&file),
                    &mut Retained::new(&Limits::default()),
                    &mut Covers::default(),
                    &mut |_| {},
                );
                assert_eq!(boxes.unwrap().len(), 1);
                let steps = STEPS.get();
                assert!(steps > count as usize);
                assert!(steps <= file.len() - picture.len(), "{steps}");
            }
        }
    }
}
