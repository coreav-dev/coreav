//! Stream state and the specification's conformance requirements on
//! hand-built OBUs: recovery after a lost or bad tile group, frame ids and
//! `showable_frame` for `show_existing_frame` (6.8.2), whole frame OBUs
//! (6.11.1), and payloads that must be read to their end. Frame ids are
//! three bits here, deltas two.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use coreav_av1::{Error, Limits, Metadata, Obu, Parser};
mod build;
use build::{bits, obu, payload};

const TD: u8 = 2;
const SEQUENCE: u8 = 1;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const METADATA: u8 = 5;
const FRAME: u8 = 6;
const TILE_LIST: u8 = 8;

/// A one-byte tile that every intra frame below decodes: its symbols fill
/// each frame and its exit process finds the padding it needs.
const TILE: u8 = 0x32;

/// A reduced still picture header for 64x48 8-bit 4:2:0.
fn still_sequence() -> Vec<u8> {
    obu(
        SEQUENCE,
        &payload(&[
            (0, 3),
            (1, 1),
            (1, 1),
            (0, 5),
            (5, 4),
            (5, 4),
            (63, 6),
            (47, 6),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 2),
            (0, 1),
            (0, 1),
        ]),
    )
}

/// That still picture's key frame header, without trailing bits.
fn still_frame_fields() -> Vec<(u32, u32)> {
    vec![
        (0, 1),
        (0, 1),
        (0, 1),
        (1, 1),
        (32, 8),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 6),
        (0, 6),
        (0, 3),
        (0, 1),
        (0, 1),
        (0, 1),
    ]
}

/// A frame OBU of that key frame and its one tile of `tile` bytes.
fn still_frame(tile: &[u8]) -> Vec<u8> {
    let mut p = bits(&still_frame_fields(), false);
    p.extend_from_slice(tile);
    obu(FRAME, &p)
}

fn shown(result: Result<(Obu, usize), coreav_av1::Error>) -> bool {
    matches!(
        result,
        Ok((
            Obu::TileGroup {
                frame_complete: true,
                shown: Some(_),
                ..
            },
            _
        ))
    )
}

#[test]
fn a_bad_tile_group_ends_at_the_next_temporal_unit() {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&still_sequence()).unwrap();
    assert!(p.read_obu(&still_frame(&[])).is_err());
    p.read_obu(&obu(TD, &[])).unwrap();
    assert!(shown(p.read_obu(&still_frame(&[TILE]))));
}

#[test]
fn a_frame_whose_tile_group_failed_takes_no_other() {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&still_sequence()).unwrap();
    let header = obu(FRAME_HEADER, &payload(&still_frame_fields()));
    let failing = obu(TILE_GROUP, &[0x5a; 9]);
    let held = p.held_bytes();
    p.read_obu(&header).unwrap();
    assert!(p.read_obu(&failing).is_err());
    for again in [&failing, &obu(TILE_GROUP, &[TILE])] {
        let refused = p.read_obu(again).unwrap_err();
        assert_eq!(refused, Error::Invalid("a tile group outside a frame"));
        assert_eq!(p.held_bytes(), held);
    }
    p.read_obu(&header).unwrap();
    assert!(shown(p.read_obu(&obu(TILE_GROUP, &[TILE]))));
}

#[test]
fn a_lost_tile_group_ends_at_the_next_key_frame() {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&still_sequence()).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&still_frame_fields())))
        .unwrap();
    p.read_obu(&still_sequence()).unwrap();
    assert!(shown(p.read_obu(&still_frame(&[TILE]))));
}

/// A 64-or-128 by 48 sequence with 3-bit frame ids and 2-bit deltas,
/// and order hints off.
fn sequence(width: u32) -> Vec<u8> {
    obu(
        SEQUENCE,
        &payload(&[
            (0, 3),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 5),
            (0, 12),
            (0, 5),
            (7, 4),
            (5, 4),
            (width - 1, 8),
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

/// A frame header under `sequence`: `frame_type` 0 (key) or 2 (intra
/// only), frame id `id`, `tiles` tile columns.
fn header(frame_type: u32, show: bool, showable: bool, id: u32, tiles: u32) -> Vec<(u32, u32)> {
    let mut fields = vec![(0, 1), (frame_type, 2), (u32::from(show), 1)];
    if !show {
        fields.push((u32::from(showable), 1));
    }
    if !show || frame_type != 0 {
        fields.push((1, 1));
    }
    fields.extend([(1, 1), (id, 3), (0, 1)]);
    if !show || frame_type != 0 {
        fields.push((1, 8));
    }
    fields.extend([(0, 1), (1, 1)]);
    if tiles > 1 {
        fields.extend([(1, 1), (0, 1), (0, 2)]);
    }
    fields.extend([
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
    ]);
    fields
}

fn show_existing(display_frame_id: u32) -> Vec<u8> {
    obu(
        FRAME_HEADER,
        &payload(&[(1, 1), (0, 3), (display_frame_id, 3)]),
    )
}

/// A shown key frame with id 1, then a hidden showable intra-only frame
/// with id 2 in slot 0.
fn with_hidden_frame() -> Parser {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&obu(TD, &[])).unwrap();
    p.read_obu(&sequence(64)).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, true, false, 1, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    p.read_obu(&obu(TD, &[])).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(2, false, true, 2, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    p
}

#[test]
fn display_frame_id_must_be_the_shown_frames() {
    assert!(matches!(
        with_hidden_frame().read_obu(&show_existing(2)),
        Ok((Obu::FrameHeader { shown: Some(_), .. }, _))
    ));
    assert!(with_hidden_frame().read_obu(&show_existing(3)).is_err());
}

#[test]
fn a_frame_that_is_not_showable_is_not_shown_again() {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&sequence(64)).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, true, false, 1, 1))))
        .unwrap();
    assert!(matches!(
        p.read_obu(&obu(TILE_GROUP, &[TILE])),
        Ok((Obu::TileGroup { shown: Some(_), .. }, _))
    ));
    p.read_obu(&obu(TD, &[])).unwrap();
    assert!(p.read_obu(&show_existing(1)).is_err());
}

#[test]
fn a_frame_obu_holds_every_tile() {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&sequence(128)).unwrap();
    let h = bits(&header(0, true, false, 1, 2), false);
    let whole = obu(FRAME, &[h.as_slice(), &[0, 0, TILE, TILE]].concat());
    assert!(matches!(
        p.read_obu(&whole),
        Ok((
            Obu::TileGroup {
                frame_complete: true,
                tg_end: 1,
                ..
            },
            _
        ))
    ));
    p.read_obu(&obu(TD, &[])).unwrap();
    let partial = obu(FRAME, &[h.as_slice(), &[0x80, 0x80]].concat());
    assert!(p.read_obu(&partial).is_err());
}

/// One thread returns the error of a tile as it reads it; with threads it
/// comes once the frame ends, also when its other tile groups are lost.
#[test]
fn a_bad_tile_of_a_frame_never_completed_is_reported_with_threads() {
    let first_of_two = |tile: &[u8]| {
        let mut p = Parser::new(Limits::default()).with_threads(2);
        p.read_obu(&sequence(128)).unwrap();
        p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, true, false, 1, 2))))
            .unwrap();
        p.read_obu(&obu(TILE_GROUP, &[&[0x80], tile].concat()))
            .unwrap();
        p
    };
    let mut one = Parser::new(Limits::default());
    one.read_obu(&still_sequence()).unwrap();
    let error = one.read_obu(&still_frame(&[0x5a; 9])).unwrap_err();

    let mut p = first_of_two(&[TILE]);
    p.read_obu(&obu(TD, &[])).unwrap();
    assert_eq!(p.finish(), Ok(()));

    let mut p = first_of_two(&[0x5a; 9]);
    p.read_obu(&obu(TD, &[])).unwrap();
    assert_eq!(p.finish(), Err(error));
    assert_eq!(p.read_obu(&obu(TD, &[])), Err(error));

    assert_eq!(first_of_two(&[0x5a; 9]).finish(), Err(error));

    let not_the_next = obu(TILE_GROUP, &[0x80, TILE]);
    assert_eq!(first_of_two(&[0x5a; 9]).read_obu(&not_the_next), Err(error));
    assert_eq!(
        first_of_two(&[TILE]).read_obu(&not_the_next),
        Err(Error::Invalid("tg_start is not the next tile"))
    );
}

/// The first error a caller sees ends the stream, whether it comes from the
/// frame or from the next OBU.
#[test]
fn an_error_a_picture_returned_ends_the_stream() {
    let mut p = Parser::new(Limits::default()).with_threads(2);
    p.read_obu(&still_sequence()).unwrap();
    p.read_obu(&still_frame(&[0x5a; 9])).unwrap();
    let error = p.picture().unwrap().wait().unwrap_err();
    assert_eq!(p.read_obu(&obu(TD, &[])), Err(error));
}

#[test]
fn threads_set_again_end_the_frame_being_read() {
    let mut p = Parser::new(Limits::default()).with_threads(2);
    p.read_obu(&still_sequence()).unwrap();
    let header = obu(FRAME_HEADER, &payload(&still_frame_fields()));
    p.read_obu(&header).unwrap();
    let mut p = p.with_threads(1);
    assert!(p.read_obu(&obu(TILE_GROUP, &[TILE])).is_err());
    assert!(shown(p.read_obu(&still_frame(&[TILE]))));
}

#[test]
fn pictures_the_caller_holds_leave_room_for_fewer_frames_in_flight() {
    let limits = Limits {
        max_memory_bytes: 4 << 20,
        ..Limits::default()
    };
    let depth = |held: usize| {
        let mut p = Parser::new(limits).with_threads(4);
        p.read_obu(&still_sequence()).unwrap();
        let mut pictures = Vec::new();
        for _ in 0..200 {
            p.read_obu(&still_frame(&[TILE])).unwrap();
            let picture = p.picture().unwrap().clone();
            picture.wait().unwrap();
            pictures.push(picture);
            pictures.truncate(held);
        }
        p.frames_in_flight()
    };
    assert_eq!((depth(0), depth(200)), (4, 1));
}

/// The copy of a tile that a thread would read counts in the budget, so a
/// tile that leaves no room for it is decoded where it is.
#[test]
fn a_tile_too_large_to_copy_within_the_budget_is_decoded_as_it_is_read() {
    let limits = Limits {
        max_memory_bytes: 8 << 20,
        ..Limits::default()
    };
    let read = |threads, tile: &[u8]| {
        let mut p = Parser::new(limits).with_threads(threads);
        p.read_obu(&still_sequence()).unwrap();
        let frame = p.read_obu(&still_frame(tile));
        (frame, p.finish())
    };
    let (small, large) = (vec![0x5a; 9], vec![0x5a; 8 << 20]);
    assert!(read(2, &small).0.is_ok() && read(2, &small).1.is_err());
    let error = read(1, &large).0.unwrap_err();
    assert_eq!(read(2, &large), (Err(error), Err(error)));
}

#[test]
fn known_metadata_ends_in_its_trailing_bits() {
    let mut p = Parser::new(Limits::default());
    assert!(matches!(
        p.read_obu(&obu(METADATA, &[1, 0, 10, 0, 5, 0x80])),
        Ok((Obu::Metadata(Metadata::HdrCll { .. }), _))
    ));
    assert!(p.read_obu(&obu(METADATA, &[1, 0, 10, 0, 5, 0])).is_err());
}

#[test]
fn a_tile_list_ends_after_its_entries() {
    let mut p = Parser::new(Limits::default());
    let valid = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80];
    assert!(matches!(
        p.read_obu(&obu(TILE_LIST, &valid)),
        Ok((Obu::TileList { tile_count: 1 }, _))
    ));
    assert!(
        p.read_obu(&obu(TILE_LIST, &[valid.as_slice(), &[0x42]].concat()))
            .is_err()
    );
}

/// A shown key frame with frame id `id`, then a temporal delimiter.
fn with_shown_key(id: u32) -> Parser {
    let mut p = Parser::new(Limits::default());
    p.read_obu(&sequence(64)).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, true, false, id, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    p.read_obu(&obu(TD, &[])).unwrap();
    p
}

#[test]
fn a_frame_id_follows_the_previous_one_modulo_its_width() {
    for (id, accept) in [(0, true), (7, false), (3, false)] {
        let mut p = with_shown_key(7);
        let read = p.read_obu(&obu(FRAME_HEADER, &payload(&header(2, false, true, id, 1))));
        assert_eq!(read.is_ok(), accept, "{id}: {read:?}");
    }
}

#[test]
fn each_reference_has_the_frame_id_its_delta_gives() {
    for (delta, accept) in [(0, true), (1, false)] {
        let mut p = with_shown_key(1);
        let mut fields = vec![
            (0, 1),
            (1, 2),
            (1, 1),
            (1, 1),
            (1, 1),
            (2, 3),
            (0, 1),
            (1, 8),
        ];
        for i in 0..7 {
            fields.extend([(0, 3), (if i == 6 { delta } else { 0 }, 2)]);
        }
        fields.extend([(0, 1), (0, 1), (1, 1), (0, 1), (1, 1)]);
        fields.extend([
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
            (0, 1),
            (0, 7),
        ]);
        let read = p.read_obu(&obu(FRAME_HEADER, &payload(&fields)));
        assert_eq!(read.is_ok(), accept, "{delta}: {read:?}");
    }
}

#[test]
fn a_hidden_key_frame_is_shown_once_whatever_slot_names_it() {
    let mut p = with_shown_key(1);
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, false, true, 2, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    assert!(matches!(
        p.read_obu(&show_existing(2)),
        Ok((Obu::FrameHeader { shown: Some(_), .. }, _))
    ));
    p.read_obu(&obu(TD, &[])).unwrap();
    let from_another_slot = obu(FRAME_HEADER, &payload(&[(1, 1), (1, 3), (2, 3)]));
    assert!(p.read_obu(&from_another_slot).is_err());
}

/// A shown key frame with id 1, then a hidden showable intra-only frame
/// with id 2 in slot 0 whose tile group holds `tile`, read by `p`.
fn hidden_intra_only(mut p: Parser, tile: &[u8]) -> (Parser, bool) {
    p.read_obu(&obu(TD, &[])).unwrap();
    p.read_obu(&sequence(64)).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, true, false, 1, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    p.read_obu(&obu(TD, &[])).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(2, false, true, 2, 1))))
        .unwrap();
    let read = p.read_obu(&obu(TILE_GROUP, tile)).is_ok();
    (p, read)
}

#[test]
fn keyframes_only_decodes_no_other_frame_and_gives_no_picture_of_a_slot_it_refreshed() {
    let bad = [0xff, 0xff, 0xff, 0xff];
    assert!(!hidden_intra_only(Parser::new(Limits::default()), &bad).1);
    let (mut p, read) =
        hidden_intra_only(Parser::new(Limits::default()).with_keyframes_only(), &bad);
    assert!(read);
    assert!(matches!(
        p.read_obu(&show_existing(2)),
        Ok((Obu::FrameHeader { shown: Some(_), .. }, _))
    ));
    assert!(p.picture().is_none());
    p.read_obu(&obu(TD, &[])).unwrap();
    p.read_obu(&obu(FRAME_HEADER, &payload(&header(0, false, true, 3, 1))))
        .unwrap();
    p.read_obu(&obu(TILE_GROUP, &[TILE])).unwrap();
    assert!(matches!(
        p.read_obu(&show_existing(3)),
        Ok((Obu::FrameHeader { shown: Some(_), .. }, _))
    ));
    assert!(p.picture().is_some());
}
