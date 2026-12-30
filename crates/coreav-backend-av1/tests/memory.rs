//! What a decoder with threads really allocates stays within its memory
//! budget, on 1080p and 4K streams, and a budget below that is refused. The
//! same for very small frames, for which the buffers of the decoder itself
//! are most of what it takes, and what the kernels allocate.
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
use coreav_kernels_av1::{
    BitDepth, FilmGrain, GrainFrame, InterBlock, InterpFilter, Plane, PlaneMut, RestorationBlock,
    Source, WORKING_BYTES, block_inter_prediction, film_grain, film_grain_bytes,
    self_guided_filter, wiener_filter,
};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// 10 frames each of FFmpeg's `testsrc2` source by its SVT-AV1 encoder
/// (`-preset 8 -crf 60`).
const STREAMS: [(&str, &[u8]); 2] = [
    ("1080p", include_bytes!("data/testsrc2-1920x1080.ivf")),
    ("4K", include_bytes!("data/testsrc2-3840x2160.ivf")),
];
const THREADS: usize = 4;

/// Streams of the `coreav-av1` crate's random test encoder, 72x198 samples
/// and smaller or little larger: inter frames, inter frames of another size,
/// intra frames with every filter, and intra block copy.
const SMALL: [(&str, &[u8]); 4] = [
    ("inter", include_bytes!("data/random-inter-72x198.ivf")),
    ("small inter", include_bytes!("data/random-inter-small.ivf")),
    ("filtered", include_bytes!("data/random-filtered.ivf")),
    ("intrabc", include_bytes!("data/random-intrabc.ivf")),
];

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

fn run(units: &[&[u8]], budget: u64, threads: usize) -> Run {
    let limits = Limits {
        max_memory_bytes: budget,
        ..Limits::default()
    };
    let ((pictures, depth), counters) = measure_process(|| {
        let mut parser = Parser::new(limits).with_threads(threads);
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
        let run = run(units, budget, THREADS);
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

/// Decodes `units` within every budget of a range from one that refuses them
/// to one with room for several frames.
fn every_small_budget(name: &str, units: &[&[u8]]) {
    for threads in [1, 3, 16] {
        let (mut accepted, mut refused, mut closest) = (0, 0, u64::MAX);
        for budget in (1..200).map(|n| n << 15) {
            let run = run(units, budget, threads);
            assert!(
                run.peak <= budget,
                "{name}, {threads}: {} > {budget}",
                run.peak
            );
            match run.pictures {
                Ok(_) => {
                    accepted += 1;
                    closest = closest.min(budget - run.peak);
                }
                Err(error) => {
                    assert_eq!(error, Error::Limit(LimitKind::Memory));
                    assert_eq!(accepted, 0, "{name}, {threads}: {budget}");
                    refused += 1;
                }
            }
        }
        println!(
            "{name}, {threads} threads: {accepted} accepted, {refused} refused, {closest} left"
        );
        assert!(accepted > 50 && refused > 0);
    }
}

/// The most bytes `kernel` allocates.
fn allocated(kernel: impl FnOnce() -> Option<()>) -> usize {
    let (done, counters) = measure_process(kernel);
    assert_eq!(done, Some(()));
    counters.peak_bytes as usize
}

/// Each kernel that allocates, on the largest block it is given.
fn kernels_allocate_no_more_than_they_say() {
    const SIDE: usize = 320;
    let samples = vec![100u16; SIDE * SIDE];
    let plane = Plane::new(&samples, SIDE, SIDE, SIDE).unwrap();
    let mut pred = vec![0; 128 * 128];
    for step in [1024, 2048] {
        for at in [-64 << 10, 8 << 10] {
            let block = InterBlock {
                x: at + 512,
                y: at + 512,
                x_step: step,
                y_step: step,
                w: 128,
                h: 128,
                last_x: SIDE - 1,
                last_y: SIDE - 1,
                filter: [InterpFilter::EightTap; 2],
                compound: true,
            };
            let bytes =
                allocated(|| block_inter_prediction(&plane, &block, BitDepth::Ten, &mut pred));
            assert!(bytes <= WORKING_BYTES, "{bytes}");
        }
    }
    let source = Source {
        curr: plane,
        cdef: plane,
        plane_end_x: SIDE - 1,
        plane_end_y: SIDE - 1,
        stripe_start_y: 64,
        stripe_end_y: 127,
    };
    let mut to = vec![0u16; SIDE * SIDE];
    let mut to = PlaneMut::new(&mut to, SIDE, SIDE, SIDE).unwrap();
    let block = RestorationBlock {
        x: 64,
        y: 64,
        w: 64,
        h: 64,
        to_y: 64,
    };
    let (sets, xqd) = ([2, 140, 1, 3236], [-32, 31]);
    for bytes in [
        allocated(|| self_guided_filter(&source, &mut to, block, sets, xqd, BitDepth::Ten)),
        allocated(|| wiener_filter(&source, &mut to, block, [[3, -7, 15]; 2], BitDepth::Ten)),
    ] {
        assert!((1..=WORKING_BYTES).contains(&bytes), "{bytes}");
    }
    for w in [1, 31, 33, 319, 320] {
        for sub in [false, true] {
            let frame = GrainFrame {
                w,
                h: 100,
                sub_x: sub,
                sub_y: sub,
                mono_chrome: false,
                mc_identity: false,
            };
            let grain = FilmGrain {
                apply_grain: true,
                grain_seed: 1234,
                update_grain: true,
                film_grain_params_ref_idx: 0,
                num_y_points: 1,
                point_y_value: [128; 14],
                point_y_scaling: [80; 14],
                chroma_scaling_from_luma: false,
                num_cb_points: 1,
                point_cb_value: [128; 10],
                point_cb_scaling: [80; 10],
                num_cr_points: 1,
                point_cr_value: [128; 10],
                point_cr_scaling: [80; 10],
                grain_scaling_minus_8: 2,
                ar_coeff_lag: 3,
                ar_coeffs_y_plus_128: [130; 24],
                ar_coeffs_cb_plus_128: [130; 25],
                ar_coeffs_cr_plus_128: [130; 25],
                ar_coeff_shift_minus_6: 1,
                grain_scale_shift: 0,
                cb_mult: 128,
                cb_luma_mult: 192,
                cb_offset: 256,
                cr_mult: 128,
                cr_luma_mult: 192,
                cr_offset: 256,
                overlap_flag: true,
                clip_to_restricted_range: false,
            };
            let mut planes = [(); 3].map(|()| vec![100u16; SIDE * SIDE]);
            let mut planes = planes
                .each_mut()
                .map(|p| PlaneMut::new(p, SIDE, SIDE, SIDE).unwrap());
            let bytes = allocated(|| film_grain(&grain, &mut planes, frame, BitDepth::Ten));
            let said = film_grain_bytes(frame);
            assert!(bytes <= said, "{w}: {bytes} > {said}");
        }
    }
    println!("test kernels_allocate_no_more_than_they_say ... ok");
}

/// `ivf` with each frame's first tile group, of two, followed by `padding`
/// bytes of 0, which the decoder reads as a part of its last tile (8.2.4).
fn padded_first_groups(ivf: &[u8], padding: usize) -> Vec<Vec<u8>> {
    const TILE_GROUP: u8 = 4;
    let mut second = false;
    let mut padded = |unit: &[u8]| {
        let (mut rest, mut out) = (unit, Vec::new());
        while let Some((&header, after)) = rest.split_first() {
            let bytes = after.iter().take_while(|&&b| b & 128 != 0).count() + 1;
            let (size, after) = after.split_at(bytes);
            let size = size.iter().rfold(0, |n, b| n << 7 | usize::from(b & 127));
            let (payload, after) = after.split_at(size);
            let mut payload = payload.to_vec();
            if header >> 3 & 15 == TILE_GROUP {
                if !second {
                    payload.resize(size + padding, 0);
                }
                second = !second;
            }
            out.push(header);
            let mut size = payload.len();
            while size > 127 {
                out.push(size as u8 | 128);
                size >>= 7;
            }
            out.push(size as u8);
            out.extend(payload);
            rest = after;
        }
        out
    };
    units(ivf).into_iter().map(&mut padded).collect()
}

/// The tiles of a frame come in as many groups, of any size, as the stream
/// likes, and wait for the last one.
fn tile_groups_keep_to_every_budget() {
    let stream = padded_first_groups(include_bytes!("data/two-groups.ivf"), 2_000_000);
    let units: Vec<&[u8]> = stream.iter().map(Vec::as_slice).collect();
    for threads in [2, 4] {
        let mut depths = Vec::new();
        for budget in (10..106).step_by(3).map(|n| n << 17) {
            let run = run(&units, budget, threads);
            assert_eq!(run.pictures, Ok(units.len()));
            assert!(run.peak <= budget, "{threads}: {} > {budget}", run.peak);
            depths.push(run.depth);
        }
        println!("{threads} threads, two tile groups: {depths:?} frames in flight");
        assert!(depths.is_sorted() && depths[0] < threads && depths.contains(&threads));
    }
    println!("test tile_groups_keep_to_every_budget ... ok");
}

/// A 16x16 key frame, then three intra-only 8192x8192 frames that no slot
/// holds, written by hand: each tile is bytes of 0 and a trailing bit.
const LARGE: &[u8] = include_bytes!("data/intra-only-8192x8192.ivf");
const LARGE_SAMPLES: usize = 8192 * 8192 * 3 / 2;
/// Little more than the least budget that lets two of the frames of
/// [`LARGE`] be in flight.
const LARGE_BUDGET: u64 = 4_977_500_000;

/// Decodes [`LARGE`] while the caller holds the first of its large frames
/// and the copy of it that the budget has room for. Returns the frames in
/// flight at the end, and the most bytes allocated at once.
fn beside_a_copy(budget: u64) -> (usize, u64) {
    let limits = Limits {
        max_memory_bytes: budget,
        ..Limits::default()
    };
    let units = units(LARGE);
    let (depth, counters) = measure_process(|| {
        let mut parser = Parser::new(limits).with_threads(2);
        let mut read = |mut unit: &[u8]| {
            while !unit.is_empty() {
                unit = &unit[parser.read_obu(unit).unwrap().1..];
            }
            (parser.frames_in_flight(), parser.picture().unwrap().clone())
        };
        read(units[0]).1.wait().unwrap();
        let first = read(units[1]).1;
        first.wait().unwrap();
        read(units[2]);
        let (depth, _) = read(units[3]);
        let copy = vec![1u8; LARGE_SAMPLES];
        parser.finish().unwrap();
        drop((copy, first));
        depth
    });
    (depth, counters.peak_bytes)
}

/// What grows with the number of superblocks is most of what a frame of this
/// size could hold uncounted.
fn the_largest_frames_keep_to_the_budget() {
    let (depth, peak) = beside_a_copy(LARGE_BUDGET);
    println!("8192x8192: {depth} frames in flight, peak {peak}");
    assert!(peak <= LARGE_BUDGET, "a budget passed");
    let below = beside_a_copy(LARGE_BUDGET - (64 << 10)).0;
    assert_eq!((depth, below), (2, 1), "LARGE_BUDGET is not near the least");
    println!("test the_largest_frames_keep_to_the_budget ... ok");
}

fn main() {
    kernels_allocate_no_more_than_they_say();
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
    for (name, ivf) in SMALL {
        every_small_budget(name, &units(ivf));
    }
    println!("test very_small_frames_keep_to_every_budget ... ok");
    tile_groups_keep_to_every_budget();
    the_largest_frames_keep_to_the_budget();
}
