//! Operating point selection (`choose_operating_point( )`, 7.1 and the
//! semantics of `operating_point_idc`) and the length-delimited format
//! (Annex B), on hand-built OBUs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use coreav_av1::{Error, LengthDelimited, Limits, Obu, Parser};
mod build;
use build::{obu, payload};

const TD: u8 = 2;
const SEQUENCE: u8 = 1;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const TILE: u8 = 0x32;

/// A 64x48 sequence with 3-bit frame ids and two operating points:
/// temporal layers 0 and 1, then temporal layer 0 alone.
fn sequence() -> Vec<u8> {
    obu(
        SEQUENCE,
        &payload(&[
            (0, 3),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (1, 5),
            (0x103, 12),
            (0, 5),
            (0x101, 12),
            (0, 5),
            (7, 4),
            (5, 4),
            (63, 8),
            (47, 6),
            (1, 1),
            (0, 4),
            (0, 3),
            (0, 3),
            (0, 5),
            (0, 1),
            (0, 1),
            (0, 3),
            (0, 4),
            (0, 2),
            (0, 1),
            (0, 1),
        ]),
    )
}

/// A shown key frame header with frame id `id`.
fn key_frame(id: u32) -> Vec<(u32, u32)> {
    vec![
        (0, 1),
        (0, 2),
        (1, 1),
        (1, 1),
        (id, 3),
        (0, 1),
        (0, 1),
        (1, 1),
        (32, 8),
        (0, 3),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 12),
        (0, 3),
        (0, 1),
        (0, 1),
        (0, 1),
    ]
}

/// An OBU with an extension header of `temporal_id`.
fn layered(obu_type: u8, temporal_id: u8, data: &[u8]) -> Vec<u8> {
    let plain = obu(obu_type, data);
    let mut out = vec![plain[0] | 0x04, temporal_id << 5];
    out.extend_from_slice(&plain[1..]);
    out
}

/// Two temporal units: a key frame in temporal layer 0, then one in
/// temporal layer 1.
fn units() -> Vec<Vec<Vec<u8>>> {
    vec![
        vec![
            obu(TD, &[]),
            sequence(),
            layered(FRAME_HEADER, 0, &payload(&key_frame(1))),
            layered(TILE_GROUP, 0, &[TILE]),
        ],
        vec![
            obu(TD, &[]),
            layered(FRAME_HEADER, 1, &payload(&key_frame(2))),
            layered(TILE_GROUP, 1, &[TILE]),
        ],
    ]
}

/// The temporal id of each frame shown at operating point `op`.
fn shown_at(op: usize) -> Vec<u8> {
    let mut parser = Parser::new(Limits::default());
    parser.set_operating_point(op);
    let mut shown = Vec::new();
    for unit in units() {
        for o in unit {
            if let (Obu::TileGroup { shown: Some(f), .. }, _) = parser.read_obu(&o).unwrap() {
                shown.push(f.temporal_id);
            }
        }
    }
    shown
}

#[test]
fn an_operating_point_decodes_only_its_layers() {
    assert_eq!(shown_at(0), [0, 1]);
    assert_eq!(shown_at(1), [0]);
}

#[test]
fn an_operating_point_the_sequence_lacks_selects_operating_point_0() {
    assert_eq!(shown_at(2), shown_at(0));
    assert_eq!(shown_at(31), shown_at(0));
}

/// `data` preceded by its length as a one-byte `leb128()`.
fn delimited(data: &[u8]) -> Vec<u8> {
    let mut out = vec![u8::try_from(data.len()).unwrap()];
    out.extend_from_slice(data);
    out
}

/// `obu` without its `obu_size`, which takes one byte here.
fn without_size(obu: &[u8]) -> Vec<u8> {
    let header_bytes = if obu[0] & 0x04 != 0 { 2 } else { 1 };
    let mut out = obu[..header_bytes].to_vec();
    out[0] &= !0x02;
    out.extend_from_slice(&obu[header_bytes + 1..]);
    out
}

/// `units` in the length-delimited format, each temporal unit one frame
/// unit; with `sized` its OBUs keep their `obu_size`.
fn annexb(sized: bool) -> Vec<u8> {
    let mut stream = Vec::new();
    for unit in units() {
        let frame_unit: Vec<u8> = unit
            .iter()
            .flat_map(|o| delimited(&if sized { o.clone() } else { without_size(o) }))
            .collect();
        stream.extend(delimited(&delimited(&frame_unit)));
    }
    stream
}

fn shown_annexb(stream: &[u8]) -> Result<usize, Error> {
    let mut parser = Parser::new(Limits::default());
    let mut shown = 0;
    for unit in LengthDelimited::temporal_units(stream) {
        for o in LengthDelimited::temporal_unit_obus(unit?) {
            if let Obu::TileGroup { shown: Some(_), .. } = parser.read_whole_obu(o?)? {
                shown += 1;
            }
        }
    }
    Ok(shown)
}

#[test]
fn a_length_delimited_stream_reads_with_or_without_obu_sizes() {
    assert_eq!(shown_annexb(&annexb(false)), Ok(2));
    assert_eq!(shown_annexb(&annexb(true)), Ok(2));
}

#[test]
fn an_obu_size_near_the_largest_is_truncated() {
    for obu in [
        &[0x12, 0xff, 0xff, 0xff, 0xff, 0x0f][..],
        &[0x16, 0x00, 0xfc, 0xff, 0xff, 0xff, 0x0f],
    ] {
        let mut parser = Parser::new(Limits::default());
        assert_eq!(
            parser.read_obu(obu),
            Err(Error::Truncated("an OBU's payload"))
        );
    }
}

#[test]
fn an_obu_size_shorter_than_its_obu_length_is_invalid() {
    let td = obu(TD, &[]);
    let frame_unit = delimited(&[td.as_slice(), &[0]].concat());
    let stream = delimited(&delimited(&frame_unit));
    assert_eq!(
        shown_annexb(&stream),
        Err(Error::Invalid("obu_size disagrees with obu_length"))
    );
}

/// Each repeat of the stream starts a new coded video sequence with the
/// same sequence header, and `choose_operating_point( )` runs at each
/// sequence header (5.5.1).
#[test]
fn an_operating_point_applies_at_the_next_sequence_header() {
    let mut parser = Parser::new(Limits::default());
    let mut shown = Vec::new();
    for op in [0, 1, 0] {
        parser.set_operating_point(op);
        for o in units().into_iter().flatten() {
            if let (Obu::TileGroup { shown: Some(f), .. }, _) = parser.read_obu(&o).unwrap() {
                shown.push((op, f.temporal_id));
            }
        }
    }
    assert_eq!(shown, [(0, 0), (0, 1), (1, 0), (0, 0), (0, 1)]);
}
