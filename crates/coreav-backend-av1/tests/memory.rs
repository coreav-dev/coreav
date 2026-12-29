//! What a decoder with threads really allocates stays within its memory
//! budget, on 1080p and 4K streams, and a budget below that is refused.
//!
//! No test harness: the counts cover the whole process, and libtest's main
//! thread still allocates after it has started a test.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::VecDeque;

use coreav_av1::{Error, LimitKind, Limits, Obu, Parser, Picture};
use coreav_counting_alloc::{CountingAllocator, measure_process};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// 10 frames each of FFmpeg's `testsrc2` source by its SVT-AV1 encoder
/// (`-preset 8 -crf 60`).
const STREAMS: [(&str, &[u8]); 2] = [
    ("1080p", include_bytes!("data/testsrc2-1920x1080.ivf")),
    ("4K", include_bytes!("data/testsrc2-3840x2160.ivf")),
];
const THREADS: usize = 4;

fn units(ivf: &[u8]) -> Vec<&[u8]> {
    let mut rest = &ivf[32..];
    let mut units = Vec::new();
    while let Some((size, _)) = rest.split_first_chunk() {
        let (unit, next) = rest[12..].split_at(u32::from_le_bytes(*size) as usize);
        units.push(unit);
        rest = next;
    }
    units
}

/// What decoding `units` within `budget` gave, with as many pictures waiting
/// as there may be.
struct Run {
    /// The pictures, or the error.
    pictures: Result<usize, Error>,
    /// The most frames that could be in flight at once.
    depth: usize,
    /// The most bytes allocated at once.
    peak: u64,
}

fn run(units: &[&[u8]], budget: u64) -> Run {
    let limits = Limits {
        max_memory_bytes: budget,
        ..Limits::default()
    };
    let ((pictures, depth), counters) = measure_process(|| {
        let mut parser = Parser::new(limits).with_threads(THREADS);
        let mut depth = 0;
        let mut decode = || {
            let mut waiting: VecDeque<Picture> = VecDeque::new();
            let mut pictures = 0;
            for unit in units {
                let mut rest = *unit;
                while !rest.is_empty() {
                    let (obu, used) = parser.read_obu(rest)?;
                    rest = &rest[used..];
                    depth = parser.frames_in_flight();
                    if let Obu::FrameHeader { shown: Some(_) }
                    | Obu::TileGroup { shown: Some(_), .. } = obu
                    {
                        waiting.extend(parser.picture().cloned());
                        pictures += 1;
                    }
                    while waiting.len() >= parser.frames_in_flight() {
                        waiting.pop_front().unwrap().wait()?;
                    }
                }
            }
            parser.finish()?;
            Ok(pictures)
        };
        let pictures = decode();
        (pictures, depth)
    });
    Run {
        pictures,
        depth,
        peak: counters.peak_bytes,
    }
}

/// Decodes `units` with all the memory they can use, then again and again
/// with one byte less than the last time really took, until the decoder
/// refuses. Each budget lowers how many frames are in flight, or refuses
/// the stream; none is passed. Returns the depths of the decodes.
fn lower_until_refused(name: &str, units: &[&[u8]]) -> Vec<usize> {
    let mut budget = 8 << 30;
    let mut depths = Vec::new();
    loop {
        let run = run(units, budget);
        println!(
            "{name}, {} units: budget {budget}, {} frames in flight, peak {}, {:?}",
            units.len(),
            run.depth,
            run.peak,
            run.pictures
        );
        match run.pictures {
            Ok(pictures) => {
                assert_eq!(pictures, units.len());
                assert!(run.peak <= budget, "a budget passed");
                assert!(depths.len() < 16, "a budget that nothing refuses");
            }
            Err(error) => {
                assert_eq!(error, Error::Limit(LimitKind::Memory));
                return depths;
            }
        }
        depths.push(run.depth);
        budget = run.peak - 1;
    }
}

fn main() {
    for (name, ivf) in STREAMS {
        let units = units(ivf);
        assert_eq!(units.len(), 10);
        let depths = lower_until_refused(name, &units);
        assert_eq!((depths[0], depths.last()), (THREADS, Some(&1)));
        assert!(depths.is_sorted_by(|a, b| a >= b), "{depths:?}");
        assert!(depths.iter().any(|d| (2..THREADS).contains(d)));
        assert!(!lower_until_refused(name, &units[..1]).is_empty());
    }
    println!("test a_budget_below_what_a_decode_took_is_kept_to_or_refused ... ok");
}
