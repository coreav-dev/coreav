//! Random sequences with failures in random calls: a failed call leaves the
//! encoder as it was, and streams depend neither on failures nor on the
//! worker count.
use super::*;
use crate::tests::{
    MOTION_RESERVE_REFUSED, REFUSED_B_ORDER, SLOT_RESERVE_REFUSED, decoded_pictures,
};

#[test]
fn a_change_is_slight_from_a_hundredth_to_a_fifth_of_the_intra_cost() {
    for (cost, change) in [
        (0, Change::None),
        (9, Change::None),
        (10, Change::Slight),
        (200, Change::Slight),
        (201, Change::Large),
        (1000, Change::Large),
    ] {
        assert_eq!(Change::new((cost, 1000)), change, "{cost}");
    }
    assert_eq!(Change::new((0, 0)), Change::None);
}

#[test]
fn a_change_counts_moved_blocks_as_unchanged_and_new_ones_as_intra() {
    let luma = |shift: usize, new: usize| -> Lowres {
        let raw: Vec<u8> = (0..64 * 64)
            .map(|p| {
                let (x, y) = ((p % 64 + shift) / 4, p / 64 / 4);
                let value = (x * 37 + y * 91) % 200;
                (if p / 64 < new { 255 - value } else { value }) as u8
            })
            .collect();
        let mut lowres = Lowres::default();
        lowres.fill(Plane::new(&raw, 64, 64, 64).unwrap()).unwrap();
        lowres
    };
    let anchor = luma(0, 0);
    let costs = |picture: Lowres| {
        let mut vectors = Vec::new();
        picture.search(&anchor, &mut vectors).unwrap();
        let costs = picture.costs(&anchor, &vectors).unwrap();
        (costs.inter, costs.intra)
    };
    assert_eq!(costs(luma(0, 0)).0, 0);
    let (moved, intra) = costs(luma(4, 0));
    assert!(moved * 3 < intra, "{moved} of {intra}");
    let (new, intra) = costs(luma(0, 64));
    assert!(new <= intra && new * 2 > intra, "{new} of {intra}");
}

struct Random(u64);

impl Random {
    fn below(&mut self, count: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % count as u64) as usize
    }
}

fn picture(raw: &[u8], width: usize, height: usize) -> Picture<'_> {
    let (y, chroma) = raw.split_at(width * height);
    let (cb, cr) = chroma.split_at(width * height / 4);
    Picture {
        y: Plane::new(y, width, width, height).unwrap(),
        cb: Plane::new(cb, width / 2, width / 2, height / 2).unwrap(),
        cr: Plane::new(cr, width / 2, width / 2, height / 2).unwrap(),
    }
}

/// Fills a square of `side` luma samples at (`x0`, `y0`), cut at the
/// picture's edges, with random 4x4 blocks.
fn blocks(
    random: &mut Random,
    frame: &mut [u8],
    (width, height): (usize, usize),
    (x0, y0, side): (usize, usize, usize),
) {
    for y in (y0..height.min(y0 + side)).step_by(4) {
        for x in (x0..width.min(x0 + side)).step_by(4) {
            let value = random.below(256) as u8;
            for row in y..height.min(y + 4) {
                frame[row * width + x..row * width + width.min(x + 4)].fill(value);
            }
        }
    }
}

/// Pictures that are still, change in one macroblock, cut, flash, turn flat,
/// pan or gather noise, a few pictures at a time.
fn frames(random: &mut Random, size: (usize, usize), count: usize) -> Vec<Vec<u8>> {
    let mut base = vec![128; size.0 * size.1 * 3 / 2];
    blocks(random, &mut base, size, (0, 0, 128));
    let mut frames = vec![base.clone()];
    let mut mode = random.below(10);
    while frames.len() < count {
        if random.below(3) == 0 {
            mode = random.below(10);
        }
        let mut frame = base.clone();
        match mode {
            0 => {}
            1..=4 => {
                let (x, y) = (
                    random.below(size.0.div_ceil(16)) * 16,
                    random.below(size.1.div_ceil(16)) * 16,
                );
                blocks(random, &mut frame, size, (x, y, 16));
            }
            5 | 6 => blocks(random, &mut frame, size, (0, 0, 128)),
            7 => frame.fill([0, 16, 128, 255][random.below(4)]),
            8 => {
                for row in frame[..size.0 * size.1].chunks_exact_mut(size.0) {
                    row.rotate_left(3);
                }
            }
            _ => frame
                .iter_mut()
                .for_each(|sample| *sample = sample.wrapping_add(random.below(5) as u8)),
        }
        if !matches!(mode, 6 | 7) {
            base.clone_from(&frame);
        }
        frames.push(frame);
    }
    frames
}

/// Everything a later call can read.
fn state(encoder: &Encoder) -> impl PartialEq + use<> {
    let held: Vec<_> = encoder
        .held
        .iter()
        .map(|held| {
            (
                held.samples.clone(),
                held.forward.clone(),
                held.costs,
                format!("{:?}", held.lowres),
            )
        })
        .collect();
    (
        (encoder.frames, encoder.bytes, encoder.reference_at),
        (encoder.next_idr_id, encoder.next_frame_num),
        (encoder.middle, encoder.run),
        held,
        format!("{:?}", encoder.anchor),
        encoder.older.iter().map(|(_, at)| *at).collect::<Vec<_>>(),
        encoder.previous_motion.clone(),
    )
}

/// The quarter-resolution luma kept is the last reference picture's, and
/// what each picture held remembers is measured from it.
fn check_held(encoder: &Encoder, taken: &[&Vec<u8>], (width, height): (usize, usize)) {
    if encoder.reorders() == 0 || encoder.reference.is_none() {
        return;
    }
    let lowres = |at: usize| {
        let mut lowres = Lowres::default();
        lowres.fill(picture(taken[at], width, height).y).unwrap();
        lowres
    };
    let anchor = lowres(encoder.reference_at as usize);
    assert_eq!(format!("{:?}", encoder.anchor), format!("{anchor:?}"));
    let first = taken.len() - encoder.held.len();
    for (at, held) in encoder.held.iter().enumerate() {
        let mut fresh = Held {
            lowres: lowres(first + at),
            ..Held::default()
        };
        fresh.follow(&anchor).unwrap();
        assert_eq!(held.forward, fresh.forward);
        assert_eq!(held.costs, fresh.costs);
    }
}

#[test]
fn failed_calls_in_random_sequences_change_no_state_and_no_stream() {
    let (mut failures, mut splits, mut divided) = (0, 0, 0);
    for seed in 1..=120u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let size = [(16, 16), (18, 34), (64, 48), (96, 64)][random.below(4)];
        let interval = [1, 3, 5, 9, 32][random.below(5)];
        let settings = Settings {
            frame_rate: FrameRate::default(),
            sample_aspect_ratio: SampleAspectRatio::default(),
            width: size.0,
            height: size.1,
            rate_mode: RateMode::FixedQp([10, 20, 28, 40][random.below(4)]),
            deblocking: Deblocking::Enabled,
            gop: Gop::Fixed {
                idr_interval: interval,
            },
            colour: Colour {
                full_range: false,
                primaries: 1,
                transfer: 1,
                matrix: 1,
                chroma_location: 0,
            },
        };
        let count = 8 + random.below(8);
        let frames = frames(&mut random, size, count);
        let limits = Limits::default();
        let threads = [2, 3, 8][random.below(3)];
        let mut control = Encoder::with_threads(settings, limits, 1).unwrap();
        let mut encoder = Encoder::with_threads(settings, limits, threads).unwrap();
        let (mut taken, mut coded_units) = (Vec::new(), Vec::new());
        let mut calls: Vec<_> = frames.iter().map(Some).collect();
        calls.insert(1 + random.below(count), None);
        calls.push(None);
        for raw in calls {
            let call = |encoder: &mut Encoder| match raw {
                Some(raw) => encoder.encode(picture(raw, size.0, size.1)),
                None => encoder.finish(),
            };
            let mut copy = control.duplicate().unwrap();
            assert!(state(&copy) == state(&control), "seed {seed}");
            // Half of the limits refuse the largest picture this call codes.
            let largest = call(&mut copy)
                .unwrap()
                .iter()
                .map(|unit| unit.nals.iter().map(Vec::len).sum::<usize>())
                .max();
            let cap = match (random.below(2), largest) {
                (0, Some(largest)) => largest - 1 - random.below(largest / 8 + 1),
                _ => limits.access_unit_bytes,
            };
            control.limits.access_unit_bytes = cap;
            encoder.limits.access_unit_bytes = cap;
            let before = state(&control);
            let expected = call(&mut control);
            control.limits.access_unit_bytes = limits.access_unit_bytes;
            if expected.is_err() {
                assert!(state(&control) == before, "seed {seed}");
            }
            let mut coded = None;
            for kind in 0..5 {
                match (kind, &expected) {
                    (0, _) => encoder.limits.access_unit_bytes = 1 + random.below(6),
                    (1, _) => encoder.limits.total_bytes = encoder.bytes,
                    (2, Ok(units)) if units.len() > 1 => {
                        // Of four units, the second and the last are B pictures.
                        let b = &units[[1, units.len() / 4 * 2 + 1][random.below(2)]];
                        let order = b.presentation % u64::from(interval);
                        REFUSED_B_ORDER.set(Some(order as u32));
                    }
                    (3, _) => SLOT_RESERVE_REFUSED.set(true),
                    (4, _) => MOTION_RESERVE_REFUSED.set(true),
                    _ => continue,
                }
                let before = state(&encoder);
                let codes = expected.as_ref().map_or(true, |units| !units.is_empty());
                let result = codes.then(|| call(&mut encoder));
                encoder.limits.access_unit_bytes = cap;
                encoder.limits.total_bytes = limits.total_bytes;
                SLOT_RESERVE_REFUSED.set(false);
                MOTION_RESERVE_REFUSED.set(false);
                REFUSED_B_ORDER.set(None);
                if let Some(Ok(units)) = result {
                    // Some calls reserve nothing that can be refused.
                    assert!(kind > 2, "seed {seed}, kind {kind}");
                    coded = Some(units);
                    break;
                }
                failures += usize::from(codes);
                assert!(state(&encoder) == before, "seed {seed}, kind {kind}");
            }
            let actual = coded.map_or_else(|| call(&mut encoder), Ok);
            let bytes = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
            match (&expected, &actual) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(expected.len(), actual.len());
                    for (a, b) in expected.iter().zip(actual) {
                        assert!(a.nals == b.nals && a.reconstruction == b.reconstruction);
                        assert_eq!(a.presentation, b.presentation);
                    }
                    taken.extend(raw);
                    let first = expected.first().map_or(u64::MAX, |unit| unit.presentation);
                    let newest = expected.iter().map(|unit| unit.presentation).max();
                    splits += usize::from(newest.is_some_and(|at| at + 1 < control.frames));
                    divided += usize::from(newest.is_some_and(|at| at > first));
                    if let [anchor, b] = &expected[..] {
                        let cheap = bytes(b) * B_RUN_RATIO < bytes(anchor);
                        assert_eq!(control.run, if cheap { B_PICTURES } else { 1 });
                    }
                }
                (Err(expected), Err(actual)) => assert_eq!(expected, actual),
                _ => panic!("seed {seed}: {} {}", expected.is_ok(), actual.is_ok()),
            }
            coded_units.extend(expected.into_iter().flatten());
            let total: usize = coded_units.iter().map(bytes).sum();
            assert_eq!(control.bytes, total as u64);
            encoder.limits.access_unit_bytes = limits.access_unit_bytes;
            assert!(state(&control) == state(&encoder), "seed {seed}");
            assert!(encoder.held.len() <= B_PICTURES);
            check_held(&encoder, &taken, size);
        }
        let nals: Vec<_> = coded_units.iter().flat_map(|u| u.nals.clone()).collect();
        coded_units.sort_by_key(|unit| unit.presentation);
        let decoded = decoded_pictures(&nals);
        assert_eq!(decoded.len(), coded_units.len());
        for (decoded, unit) in decoded.iter().zip(&coded_units) {
            assert!(decoded == &unit.reconstruction, "seed {seed}");
        }
    }
    assert!(
        failures > 1000 && splits > 30 && divided > 5,
        "{failures} {splits} {divided}"
    );
}
