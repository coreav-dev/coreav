//! Arbitrary bytes as a stream of temporal units, decoded with one thread
//! and with three: the same frames in the same order, then the same first
//! error or none, and never a panic or a wait that does not end.
//!
//! The first byte's low bits lower the memory budget, which lowers the frames in
//! flight; then each unit is a 2-byte little-endian length and that many
//! bytes.
#![no_main]

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

use coreav_av1::{Error, Limits, Obu, Parser, Picture, Row};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&flags, units)) = data.split_first() else {
        return;
    };
    let limits = Limits {
        max_width: 256,
        max_height: 256,
        max_pixels: 256 * 256,
        max_frame_bytes: u64::MAX,
        max_memory_bytes: (32 << 20) >> (flags & 7),
    };
    let one = decode(Parser::new(limits), units);
    let three = decode(Parser::new(limits).with_threads(3), units);
    assert_eq!(one, three);
});

/// The hash of each frame up to the first error, and that error.
fn decode(mut parser: Parser, mut rest: &[u8]) -> (Vec<u64>, Option<Error>) {
    let mut held = VecDeque::new();
    let mut frames = Vec::new();
    let mut error = None;
    'units: while let Some((len, after)) = rest.split_first_chunk::<2>() {
        let len = usize::from(u16::from_le_bytes(*len)).min(after.len());
        let (mut unit, after) = after.split_at(len);
        rest = after;
        while !unit.is_empty() {
            match parser.read_obu(unit) {
                Ok((obu, used)) => {
                    if let Obu::FrameHeader { shown: Some(_) }
                    | Obu::TileGroup { shown: Some(_), .. } = obu
                    {
                        held.extend(parser.picture().cloned());
                    }
                    unit = &unit[used..];
                }
                Err(e) => {
                    error = Some(e);
                    break 'units;
                }
            }
            if let Err(e) = take(&mut held, parser.frames_in_flight() - 1, &mut frames) {
                error = Some(e);
                break 'units;
            }
        }
    }
    let last = take(&mut held, 0, &mut frames).and_then(|()| parser.finish());
    (frames, last.err().or(error))
}

/// Waits for all but the last `most` pictures.
fn take(held: &mut VecDeque<Picture>, most: usize, frames: &mut Vec<u64>) -> Result<(), Error> {
    while held.len() > most {
        let Some(picture) = held.pop_front() else {
            break;
        };
        picture.wait()?;
        let mut hash = DefaultHasher::new();
        for plane in 0..picture.planes() {
            let (_, height) = picture.size(plane).unwrap_or_default();
            for y in 0..height {
                match picture.row(plane, y).expect("a decoded frame has its rows") {
                    Row::Eight(row) => row.hash(&mut hash),
                    Row::High(row) => row.hash(&mut hash),
                }
            }
        }
        frames.push(hash.finish());
    }
    Ok(())
}
