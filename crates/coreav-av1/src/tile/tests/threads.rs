//! Frames decoded at once give the frames, their order and the first error of
//! one thread, whole streams and damaged ones, within any memory budget.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use super::inter_streams::{Stream, damage, streams};
use super::random_streams::rows;
use super::{Rng, coverage};
use crate::error::{Error, LimitKind};
use crate::filter::grain_bytes;
use crate::limits::Limits;
use crate::parser::{OWN_BYTES, Obu, Parser};
use crate::picture::Picture;
use crate::recon::Samples;
use crate::stored::{EXACT_ROWS, Stored};
use crate::threads::{Grain, Threads};

const THREADS: [usize; 4] = [2, 3, 8, 16];

/// The rows of each frame `parser` gives out for `units` and the first
/// error, holding as many pictures not waited for as it may.
fn outcome(mut parser: Parser, units: &[Vec<u8>]) -> (Vec<Vec<String>>, Option<Error>) {
    let mut held: VecDeque<Picture> = VecDeque::new();
    let mut frames = Vec::new();
    let mut take = |held: &mut VecDeque<Picture>, most: usize| {
        while held.len() > most {
            if let Some(picture) = held.pop_front() {
                picture.wait()?;
                frames.push(rows(&picture));
            }
        }
        Ok(())
    };
    let mut error = None;
    'units: for unit in units {
        let mut rest = unit.as_slice();
        while !rest.is_empty() {
            match parser.read_obu(rest) {
                Ok((obu, used)) => {
                    assert!(parser.in_flight() <= parser.frames_in_flight() as u64);
                    if let Obu::FrameHeader { shown: Some(_) }
                    | Obu::TileGroup { shown: Some(_), .. } = obu
                    {
                        held.push_back(parser.picture().unwrap().clone());
                    }
                    rest = &rest[used..];
                }
                Err(e) => {
                    error = Some(e);
                    break 'units;
                }
            }
            if let Err(e) = take(&mut held, parser.frames_in_flight() - 1) {
                error = Some(e);
                break 'units;
            }
        }
    }
    let last = take(&mut held, 0).and_then(|()| parser.finish());
    (frames, last.err().or(error))
}

fn within(budget: u64) -> Parser {
    Parser::new(Limits {
        max_memory_bytes: budget,
        ..Limits::default()
    })
}

fn same_at_every_count(units: &[Vec<u8>], budget: u64) -> Option<Error> {
    let one = outcome(within(budget), units);
    for threads in THREADS {
        let many = outcome(within(budget).with_threads(threads), units);
        assert!(many.0 == one.0, "{threads} threads, {:?}", one.1);
        assert_eq!(many.1, one.1, "{threads} threads");
    }
    one.1
}

const ROOM: u64 = 8 << 30;

#[test]
fn threads_give_the_frames_of_one() {
    for stream in streams(11, 40) {
        assert_eq!(same_at_every_count(&stream.units, ROOM), None);
    }
}

#[test]
fn threads_give_the_first_error_of_one() {
    let mut rng = Rng(0x7412_ead5_0000_0001);
    let mut failed = 0;
    for stream in streams(12, 24) {
        for _ in 0..6 {
            let mut units = stream.units.clone();
            for _ in 0..1 + rng.below(4) {
                damage(&mut rng, &mut units);
            }
            failed += usize::from(same_at_every_count(&units, ROOM).is_some());
        }
    }
    assert!((40..144).contains(&failed), "{failed}");
}

#[test]
fn a_smaller_budget_lowers_the_frames_in_flight_and_changes_nothing_else() {
    let (mut refused, mut decoded, mut depths) = (0, 0, [0; 9]);
    for stream in streams(13, 12) {
        for shift in 0..12 {
            match same_at_every_count(&stream.units, (64 << 20) >> shift) {
                Some(Error::Limit(LimitKind::Memory)) => refused += 1,
                error => {
                    assert_eq!(error, None);
                    decoded += 1;
                }
            }
            let mut parser = within((64 << 20) >> shift).with_threads(8);
            let first = &stream.units[0];
            let mut rest = first.as_slice();
            while let Ok((_, used)) = parser.read_obu(rest) {
                rest = &rest[used..];
                if rest.is_empty() {
                    depths[parser.frames_in_flight()] += 1;
                    break;
                }
            }
        }
    }
    assert!(refused > 0 && decoded > 0, "{refused} {decoded}");
    assert!(depths[1] > 0 && depths[8] > 0, "{depths:?}");
    assert!(depths[2..8].iter().any(|&n| n > 0), "{depths:?}");
}

#[test]
fn damaged_streams_within_small_budgets_give_the_first_error_of_one() {
    let mut rng = Rng(0x7412_ead5_0000_0002);
    let (mut refused, mut damaged, mut decoded) = (0, 0, 0);
    for stream in streams(20, 16) {
        for shift in 3..11 {
            let mut units = stream.units.clone();
            for _ in 0..1 + rng.below(3) {
                damage(&mut rng, &mut units);
            }
            match same_at_every_count(&units, (64 << 20) >> shift) {
                Some(Error::Limit(LimitKind::Memory)) => refused += 1,
                Some(_) => damaged += 1,
                None => decoded += 1,
            }
        }
    }
    assert!(
        refused > 5 && damaged > 20 && decoded > 5,
        "{refused} {damaged} {decoded}"
    );
}

fn read(parser: &mut Parser, unit: &[u8]) -> Result<(), Error> {
    let mut rest = unit;
    while !rest.is_empty() {
        let (_, used) = parser.read_obu(rest)?;
        rest = &rest[used..];
    }
    Ok(())
}

#[test]
fn records_of_finished_frames_are_kept_for_the_next_ones_within_the_budget() {
    let (mut kept, mut lowered) = (0, 0);
    for stream in streams(16, 10) {
        let mut parser = within(ROOM).with_threads(4);
        for unit in &stream.units {
            read(&mut parser, unit).unwrap();
            assert!(parser.records_kept() <= 4);
        }
        parser.finish().unwrap();
        kept += parser.records_kept();
        let fits_one = |budget: &u64| {
            let mut one = within(ROOM);
            for unit in &stream.units {
                read(&mut one, unit).unwrap();
            }
            one.set_max_memory_bytes(*budget);
            read(&mut one, &stream.units[0]).is_ok()
        };
        let budget = (0..).map(|n| n << 16).find(fits_one).unwrap();
        parser.set_max_memory_bytes(budget);
        read(&mut parser, &stream.units[0]).unwrap();
        assert_eq!((parser.frames_in_flight(), parser.records_kept()), (1, 0));
        for n in (0..64).rev() {
            parser.keep_records(4);
            parser.set_max_memory_bytes(budget + (n << 18));
            read(&mut parser, &stream.units[0]).unwrap();
            parser.finish().unwrap();
            let depth = parser.frames_in_flight();
            assert!(depth == 1 || parser.records_kept() <= depth, "{n}");
            lowered += usize::from((2..4).contains(&depth));
        }
    }
    assert!(kept > 0 && lowered > 0, "{kept} {lowered}");
}

#[test]
fn samples_nothing_reads_are_kept_for_later_frames_within_the_budget() {
    let (mut frames, mut lowered) = (0, 0);
    for stream in streams(19, 12) {
        let mut parser = within(ROOM).with_threads(4);
        for unit in &stream.units {
            read(&mut parser, unit).unwrap();
        }
        parser.finish().unwrap();
        frames += parser.buffers().kept();
        for n in (0..128).rev() {
            parser.set_max_memory_bytes(n << 18);
            if read(&mut parser, &stream.units[0]).is_err() {
                break;
            }
            let depth = parser.frames_in_flight() as u64;
            parser.finish().unwrap();
            let kept = parser.buffers().bytes();
            let limit = if depth == 1 { 0 } else { n << 18 };
            assert!(kept <= limit, "{kept} {depth} {limit}");
            lowered += usize::from((2..4).contains(&depth) && kept > 0);
        }
    }
    assert!(frames > 0 && lowered > 0, "{frames} {lowered}");
}

/// Whatever the size of the frame admitted before it.
#[test]
fn the_samples_kept_leave_room_for_what_the_frames_in_flight_need() {
    let mut threads = Threads::start(4).unwrap();
    let mut sizes = HashSet::new();
    for stream in streams(19, 12) {
        let mut parser = within(ROOM);
        for unit in &stream.units {
            read(&mut parser, unit).unwrap();
            let (hdr, _) = parser.last_frame().unwrap();
            let seq = parser.sequence_header().unwrap();
            let need = Threads::bytes(seq, &hdr, 100);
            for frames in 2..=4 {
                threads.admit(seq, &hdr, 100, frames * need + 5).unwrap();
                assert_eq!(threads.depth() as u64, frames);
                assert_eq!(threads.buffers().limit(), 5);
            }
            sizes.insert(need);
            let mut threads = Threads::start(4).unwrap();
            let source = Stored::of(Samples::new(seq, &hdr).unwrap());
            let grain = Grain {
                sequence: *seq,
                header: hdr,
                output: Arc::new(Stored::new(source.bytes())),
                source,
            };
            let bytes = grain.bytes();
            threads.grain(grain, 3 * bytes + 5).unwrap();
            assert_eq!((threads.depth(), threads.buffers().limit()), (3, 5));
            threads.wait().unwrap();
        }
    }
    assert!(sizes.len() > 1);
}

/// The copy with film grain of a frame shown again is as large as the frame,
/// however small the last one decoded was.
#[test]
fn grain_copies_of_frames_shown_again_count_in_the_budget() {
    let mut again = 0;
    for stream in streams(17, 40) {
        let mut one = within(ROOM);
        let mut parser = within(ROOM).with_threads(8);
        for unit in &stream.units {
            let mut rest = unit.as_slice();
            while !rest.is_empty() {
                let (obu, used) = one.read_obu(rest).unwrap();
                let copied = one.held_bytes() > one.retained_bytes();
                let shown = matches!(obu, Obu::FrameHeader { shown: Some(_) });
                if shown && copied {
                    // The least that one thread makes the copy with.
                    let (hdr, _) = one.last_frame().unwrap();
                    let copy = grain_bytes(one.sequence_header().unwrap(), &hdr);
                    parser.set_max_memory_bytes(one.retained_bytes() + copy + OWN_BYTES);
                }
                parser.read_obu(rest).unwrap();
                if shown && copied {
                    assert_eq!(parser.frames_in_flight(), 1);
                    assert_eq!(parser.buffers().limit(), 0);
                    parser.set_max_memory_bytes(ROOM);
                    again += 1;
                }
                rest = &rest[used..];
            }
        }
        parser.finish().unwrap();
    }
    assert!(again > 0);
}

/// The room for frames in flight is the budget less every frame something
/// holds, what one more frame like the last leaves, and one copy of the
/// largest.
#[test]
fn the_room_for_frames_in_flight_leaves_out_all_that_is_held() {
    let (mut decoded, mut copied, mut again) = (0, 0, 0);
    for stream in streams(18, 30) {
        let mut parser = within(ROOM).with_threads(4);
        let mut held: Vec<Arc<Stored>> = Vec::new();
        for unit in &stream.units {
            let mut rest = unit.as_slice();
            while !rest.is_empty() {
                let (obu, used) = parser.read_obu(rest).unwrap();
                rest = &rest[used..];
                let picture = match obu {
                    Obu::FrameHeader { shown: Some(_) } | Obu::TileGroup { shown: Some(_), .. } => {
                        parser.picture()
                    }
                    Obu::TileGroup {
                        frame_complete: true,
                        ..
                    } => None,
                    _ => continue,
                };
                let before = held.len();
                let frames = parser.slots().chain(picture.map(Picture::stored));
                for stored in frames {
                    if !held.iter().any(|h| Arc::ptr_eq(h, stored)) {
                        held.push(Arc::clone(stored));
                    }
                }
                let left: u64 = held[before..].iter().map(|s| s.bytes()).sum();
                let (header, room) = parser.last_frame().unwrap();
                let grain = picture.is_some_and(|p| !p.stored().is_referenced());
                if left == 0 || !header.show_existing_frame && header.refresh_frame_flags == 0 {
                    continue;
                }
                let all: u64 = held.iter().map(|s| s.bytes()).sum();
                let largest = held.iter().map(|s| s.bytes()).fold(left, u64::max);
                assert_eq!(room, ROOM - all - left - largest);
                decoded += 1;
                copied += usize::from(grain && !header.show_existing_frame);
                again += usize::from(grain && header.show_existing_frame);
            }
        }
        parser.finish().unwrap();
    }
    assert!(
        decoded > 50 && copied > 0 && again > 0,
        "{decoded} {copied} {again}"
    );
}

/// No prediction reads past the rows it waits for, whatever the threads
/// would find.
#[test]
fn references_that_end_with_the_last_row_asked_for_give_the_same_frames() {
    let streams: Vec<Stream> = streams(14, 60);
    coverage::take();
    EXACT_ROWS.set(true);
    for stream in &streams {
        let (frames, error) = outcome(within(ROOM), &stream.units);
        assert_eq!(error, None);
        assert!(frames == stream.outputs);
    }
    let seen = coverage::take();
    let [all, fewer] = seen.exact_reads;
    assert!(all > 700 && fewer > 200, "{seen:?}");
    assert!(seen.scaled_predictions > 0, "{seen:?}");
    assert!(seen.warps.iter().all(|&n| n > 0), "{seen:?}");
}

#[test]
fn a_parser_dropped_with_frames_in_flight_stops_them() {
    for stream in streams(15, 10) {
        let mut parser = within(ROOM).with_threads(8);
        let mut pictures = Vec::new();
        for unit in &stream.units {
            let mut rest = unit.as_slice();
            while !rest.is_empty() {
                let (_, used) = parser.read_obu(rest).unwrap();
                pictures.extend(parser.picture().cloned());
                rest = &rest[used..];
            }
        }
        drop(parser);
        for picture in &pictures {
            assert!(picture.is_ready());
            if picture.wait().is_err() {
                assert!(picture.row(0, 0).is_none());
            }
        }
    }
}

/// No budget counts what the threads kept once they are gone.
#[test]
fn threads_that_end_keep_no_samples_for_the_frames_still_held() {
    for stream in streams(19, 12) {
        for again in [false, true] {
            let mut parser = within(ROOM).with_threads(4);
            let mut pictures = Vec::new();
            for unit in &stream.units {
                read(&mut parser, unit).unwrap();
                pictures.extend(parser.picture().cloned());
            }
            parser.finish().unwrap();
            for picture in &pictures {
                picture.wait().unwrap();
            }
            let buffers = Arc::downgrade(&parser.shared_buffers());
            let parser = again.then(|| parser.with_threads(1));
            pictures.truncate(1);
            let kept = buffers.upgrade().map_or(0, |b| b.bytes());
            assert_eq!(kept, 0, "threads set again: {again}");
            drop(parser);
        }
    }
}

/// A picture that outlives its decoder keeps its own samples alone.
#[test]
fn a_picture_that_outlives_the_decoder_keeps_no_other_samples() {
    let mut most = 0;
    for stream in streams(19, 12) {
        let mut parser = within(ROOM).with_threads(4);
        let mut pictures = Vec::new();
        for unit in &stream.units {
            read(&mut parser, unit).unwrap();
            pictures.extend(parser.picture().cloned());
        }
        parser.finish().unwrap();
        let buffers = parser.shared_buffers();
        drop(parser);
        pictures.truncate(1);
        most = most.max(buffers.bytes());
    }
    assert_eq!(most, 0);
}
