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

fn cost((inter, intra): (u64, u64)) -> Costs {
    let mut costs = Costs::default();
    (costs.inter, costs.intra) = (inter, intra);
    costs
}

#[test]
fn a_picture_breaks_from_four_fifths_of_the_intra_cost_and_three_quarters_of_a_level() {
    for (costs, breaks) in [
        ((80, 100), true),
        ((79, 100), false),
        ((24, 24), true),
        ((23, 23), false),
    ] {
        let held = Held {
            costs: cost(costs),
            forward: vec![(0, 0); 2],
            ..Held::default()
        };
        assert_eq!(held.breaks(), breaks, "{costs:?}");
    }
}

#[test]
fn a_flash_repeats_at_less_than_half_the_cost_of_the_last_reference_picture() {
    let luma = |change: u8| {
        let raw: Vec<u8> = (0..64 * 64u32)
            .map(|p| (p.wrapping_mul(2_654_435_761) >> 25) as u8 + change * u8::from(p % 64 < 32))
            .collect();
        let mut lowres = Lowres::default();
        lowres.fill(Plane::new(&raw, 64, 64, 64).unwrap()).unwrap();
        lowres
    };
    let mut encoder =
        Encoder::with_threads(settings_of(64, 64, 26, 32), Limits::default(), 1).unwrap();
    let (flash, again) = (luma(0), luma(9));
    let mut forward = Vec::new();
    again.search(&flash, &mut forward).unwrap();
    let half = again.costs(&flash, &forward).unwrap().inter;
    assert!(half * 2 > 12 * forward.len() as u64);
    let mut picture = Held {
        lowres: again,
        forward,
        ..Held::default()
    };
    let mut repeats = |encoder: &Encoder, inter| {
        picture.costs = cost((inter, inter));
        encoder.resembles(&picture).unwrap()
    };
    assert!(!repeats(&encoder, half * 2 + 1));
    encoder.flash = flash;
    assert!(repeats(&encoder, half * 2 + 1));
    assert!(!repeats(&encoder, half * 2));
    let copy = encoder.duplicate().unwrap();
    assert!(repeats(&copy, half * 2 + 1));
}

#[test]
fn the_flash_remembered_is_the_last_one_or_a_light_that_stayed_on() {
    let random = |seed: u64| {
        let mut frame = vec![128; 64 * 48 * 3 / 2];
        blocks(&mut Random(seed), &mut frame, (64, 48), (0, 0, 64));
        frame
    };
    let (still, flash) = (random(1), random(2));
    let mut later = flash.clone();
    blocks(&mut Random(3), &mut later, (64, 48), (0, 0, 16));
    let show = |frames: &[&Vec<u8>]| {
        let mut encoder =
            Encoder::with_threads(settings_of(64, 48, 26, 60), Limits::default(), 1).unwrap();
        for raw in frames {
            encoder.encode(picture(raw, 64, 48)).unwrap();
        }
        encoder.finish().unwrap();
        (format!("{:?}", encoder.flash), encoder.long.is_some())
    };
    let lowres = |raw: &[u8]| {
        let mut lowres = Lowres::default();
        lowres.fill(picture(raw, 64, 48).y).unwrap();
        format!("{lowres:?}")
    };
    // The light stays on, returns, stays on again at a later flash, and
    // returns from that one.
    let none = format!("{:?}", Lowres::default());
    let returned = [
        &still, &still, &still, &flash, &still, &still, &still, &still, &later,
    ];
    assert_eq!(
        show(&[&still, &still, &still, &flash, &flash, &flash]),
        (none, false)
    );
    assert_eq!(show(&returned[..8]), (lowres(&flash), false));
    assert_eq!(show(&returned), (lowres(&later), false));
    let again: Vec<_> = returned.into_iter().chain([&still; 2]).collect();
    assert_eq!(show(&again), (lowres(&later), true));
}

#[test]
fn a_flash_breaks_from_the_picture_before_it_and_the_light_returns_to_that_one() {
    let random = |seed: u64, base: Option<&Vec<u8>>, side: usize| {
        let mut frame = base.map_or_else(|| vec![128; 64 * 48 * 3 / 2], Vec::clone);
        blocks(&mut Random(seed), &mut frame, (64, 48), (0, 0, side));
        frame
    };
    let still = random(1, None, 64);
    let [flash, other, cut] = [2, 3, 4].map(|seed| random(seed, None, 64));
    let later = random(5, Some(&still), 40);
    let lowres = |raw: &[u8]| {
        let mut lowres = Lowres::default();
        lowres.fill(picture(raw, 64, 48).y).unwrap();
        lowres
    };
    for (run, after, expected) in [
        (vec![&flash], &still, Some(0)),
        (vec![&flash], &flash, None),
        (vec![&still, &flash], &still, Some(1)),
        // The last of two.
        (vec![&flash, &still, &other], &still, Some(2)),
        // The picture before the flash is not the last reference picture.
        (vec![&later, &flash], &later, Some(1)),
        // The light has returned before the scene changes.
        (vec![&flash, &still], &cut, Some(0)),
        (vec![&flash], &cut, None),
    ] {
        let mut encoder =
            Encoder::with_threads(settings_of(64, 48, 26, 60), Limits::default(), 1).unwrap();
        encoder.anchor = lowres(&still);
        let held: Vec<_> = run
            .into_iter()
            .map(|raw| {
                let mut held = Held {
                    lowres: lowres(raw),
                    ..Held::default()
                };
                held.follow(&encoder.anchor).unwrap();
                held
            })
            .collect();
        assert_eq!(encoder.flash_of(&held, &lowres(after)).unwrap(), expected);
    }
}

#[test]
fn a_picture_like_the_one_before_it_starts_no_flash() {
    let random = |seed: u64| {
        let mut frame = vec![128; 64 * 48 * 3 / 2];
        blocks(&mut Random(seed), &mut frame, (64, 48), (0, 0, 64));
        frame
    };
    let (still, flash) = (random(1), random(2));
    let lowres = |raw: &[u8]| {
        let mut lowres = Lowres::default();
        lowres.fill(picture(raw, 64, 48).y).unwrap();
        lowres
    };
    let mut encoder =
        Encoder::with_threads(settings_of(64, 48, 26, 60), Limits::default(), 1).unwrap();
    (encoder.anchor, encoder.flash) = (lowres(&still), lowres(&flash));
    let measured = |encoder: &Encoder| {
        let mut held = Held {
            lowres: lowres(&flash),
            ..Held::default()
        };
        held.follow(&encoder.anchor).unwrap();
        held
    };
    let mut held = measured(&encoder);
    assert!(encoder.repeats(&mut held).unwrap());
    encoder.held.push(held);
    let mut held = measured(&encoder);
    let costs = held.costs;
    assert!(!encoder.repeats(&mut held).unwrap());
    // It is still measured from the last reference picture.
    assert_eq!(held.costs, costs);
}

/// Whether an encoder with this limit codes a 64x48 sequence of pictures of a
/// still scene (`.`), a flash (`#`), another scene (`x`), and the still scene
/// with noise (`n`). All but the first have new noise of up to `noise` levels
/// each time. With `forget`, no flash repeats.
fn codes(
    sequence: &str,
    (qp, noise, idr_interval): (u8, usize, u32),
    cap: usize,
    forget: bool,
) -> bool {
    let mut noisy = Random(9);
    let frames: Vec<_> = sequence
        .bytes()
        .map(|at| {
            let scene = match at {
                b'#' => 2,
                b'x' => 4,
                _ => 1,
            };
            let mut frame = vec![128; 64 * 48 * 3 / 2];
            blocks(&mut Random(scene), &mut frame, (64, 48), (0, 0, 64));
            if at != b'.' {
                for sample in &mut frame[..64 * 48] {
                    *sample = sample.saturating_add(noisy.below(noise + 1) as u8);
                }
            }
            frame
        })
        .collect();
    fits(&frames, settings_of(64, 48, qp, idr_interval), cap, forget)
}

/// Whether an encoder with this limit codes `frames`. With `forget`, no flash
/// repeats.
fn fits(frames: &[Vec<u8>], settings: Settings, cap: usize, forget: bool) -> bool {
    let forget = |encoder: &mut Encoder| {
        if forget {
            encoder.flash = Lowres::default();
        }
    };
    coded(frames, settings, cap, forget).is_ok()
}

/// The NAL units of `frames` with this limit, with `change` made to the
/// encoder after every picture.
fn coded(
    frames: &[Vec<u8>],
    settings: Settings,
    cap: usize,
    change: impl Fn(&mut Encoder),
) -> Result<Vec<Vec<u8>>> {
    let limits = Limits {
        access_unit_bytes: cap,
        ..Limits::default()
    };
    let mut encoder = Encoder::with_threads(settings, limits, 1)?;
    let mut units = Vec::new();
    for frame in frames {
        units.extend(encoder.encode(picture(frame, settings.width, settings.height))?);
        change(&mut encoder);
    }
    units.extend(encoder.finish()?);
    Ok(units.into_iter().flat_map(|unit| unit.nals).collect())
}

/// Pictures of a still scene (`.`), a flash (`#`) and two other scenes (`X`,
/// `Y`), of 4x4 blocks at different levels. All but the first have new noise
/// of up to `noise` levels each time, `%` and `x` a little less than `#` and
/// `X`. `n` is the still scene with noise, and in `,` a corner of it changes.
fn noisy(sequence: &str, (width, height): (usize, usize), noise: usize, seed: u64) -> Vec<Vec<u8>> {
    let mut random = Random(seed);
    let mut texture = || -> Vec<u8> {
        (0..width * height / 16)
            .map(|_| random.below(41) as u8)
            .collect()
    };
    let scenes = [texture(), texture(), texture(), texture()];
    let mut frames = Vec::new();
    for at in sequence.bytes() {
        let (scene, level, noise) = match at {
            b'#' => (1, 130, noise),
            b'%' => (1, 130, noise - noise / 16),
            b'X' => (2, 170, noise),
            b'x' => (2, 170, noise - noise / 16),
            b'Y' => (3, 100, noise),
            b'n' => (0, 60, noise),
            _ => (0, 60, 0),
        };
        let mut frame = vec![128; width * height * 3 / 2];
        let corner = random.below(41) as u8;
        for (p, sample) in frame[..width * height].iter_mut().enumerate() {
            let (x, y) = (p % width / 4, p / width / 4);
            let changed = at == b',' && x < width / 16 && y < height / 16;
            let block = scenes[scene][y * width / 4 + x];
            let block = if changed {
                (block + corner) % 41
            } else {
                block
            };
            *sample = level + block + random.below(noise + 1) as u8 - (noise / 2) as u8;
        }
        frames.push(frame);
    }
    frames
}

#[test]
fn a_repeated_flash_refuses_no_picture_that_fits_without_it() {
    let (mut both, mut neither) = (0, 0);
    for sequence in [
        "....#....#x.....",
        "...#...#x...#..",
        "...#...#.x..#..",
        "..#..#..##x..",
        "...#...####x..",
    ] {
        for cap in (150..400).step_by(2) {
            let [without, with] =
                [true, false].map(|forget| codes(sequence, (28, 0, 250), cap, forget));
            assert!(with || !without, "{sequence} {cap}");
            both += usize::from(with && without);
            neither += usize::from(!with && !without);
        }
    }
    assert!(both > 50 && neither > 50, "{both} {neither}");
}

#[test]
fn a_flash_kept_earlier_refuses_no_later_picture_that_fits_without_it() {
    for (main, late) in [(true, 1370..1420), (false, 1480..1530)] {
        crate::tests::MAIN_PROFILE.set(main);
        for (sequence, settings, caps) in [
            (".....#...#...##.....x.", (16, 32, 250), 1380..1580),
            (".....#.#.#.#x...", (16, 32, 250), 1360..1580),
            (".....#.#.#.xx...", (16, 32, 250), 1360..1700),
            // Codes at the end only when n and x are not split before.
            (
                "..#...#...#.................nx..",
                (10, 16, 250),
                late.clone(),
            ),
            ("..#...#...#.................nx..", (16, 16, 250), 850..900),
            // The last call codes x.
            (".....#.#.#.#x", (16, 16, 250), 1340..1370),
            // The lengths of runs differ after the IDR picture too.
            ("......#...#...#...##....", (16, 16, 16), 1020..1320),
        ] {
            let step = (caps.len() / 5).max(10);
            let mut both = 0;
            for cap in caps.step_by(step) {
                let [without, with] =
                    [true, false].map(|forget| codes(sequence, settings, cap, forget));
                assert!(with || !without, "{sequence} {cap}");
                both += usize::from(with && without);
            }
            assert!(both > 1, "{sequence} {both}");
        }
    }
}

#[test]
fn an_outer_b_picture_that_a_kept_flash_moves_within_its_group_is_not_refused() {
    let (qp10, qp12, crf10) = (
        RateMode::FixedQp(10),
        RateMode::FixedQp(12),
        RateMode::Crf(10),
    );
    // Each at the smallest size where it needs coarser B pictures.
    for (sequence, idr_interval, rate_mode, seed, size, noise, cap) in [
        (".#.#...#...x.##...Y..", 250, qp12, 1097, (16, 16), 20, 130),
        (".#.#...#...x.##...Y..", 250, qp12, 2097, (16, 16), 14, 107),
        (
            "..#....%................Xn.",
            250,
            qp10,
            2436,
            (16, 16),
            6,
            79,
        ),
        (
            "..#....%................Xn.",
            250,
            qp10,
            3436,
            (16, 16),
            24,
            146,
        ),
        (
            "..%......#.....%.....nnX..",
            32,
            crf10,
            2651,
            (32, 32),
            20,
            473,
        ),
        (
            "..%......#.....%.....nnX..",
            32,
            crf10,
            3651,
            (16, 16),
            20,
            134,
        ),
        (
            ".#...#......,,,,,,,,,,,,,,x..",
            250,
            qp10,
            3721,
            (64, 48),
            6,
            742,
        ),
        (
            ".#...#......,,,,,,,,,,,,,,x..",
            250,
            qp10,
            4721,
            (32, 16),
            12,
            209,
        ),
        ("....#......%........X..", 32, qp10, 4289, (16, 16), 20, 143),
        ("....#......%........X..", 32, qp10, 5289, (16, 16), 9, 98),
        (
            "..#....##........#...xn.....Y..",
            250,
            qp10,
            7685,
            (16, 16),
            15,
            124,
        ),
        (
            "..#....##........#...xn.....Y..",
            250,
            qp10,
            8685,
            (16, 16),
            9,
            97,
        ),
        (
            ".....#....#....#...............xX..",
            250,
            qp10,
            7960,
            (16, 16),
            24,
            148,
        ),
        (
            ".....#....#....#...............xX..",
            250,
            qp10,
            8960,
            (16, 16),
            17,
            131,
        ),
    ] {
        let frames = noisy(sequence, size, noise, seed);
        let settings = Settings {
            rate_mode,
            ..settings_of(size.0, size.1, 10, idr_interval)
        };
        assert_eq!(
            [true, false].map(|forget| fits(&frames, settings, cap, forget)),
            [true; 2],
            "{sequence} {seed}"
        );
    }
    // Only a coarser middle picture of three fits here.
    let frames = noisy("..%......#.....%.....nnX..", (16, 16), 6, 9);
    assert!(fits(&frames, settings_of(16, 16, 10, 32), 76, false));
}

#[test]
fn a_stream_that_fits_without_coarser_pictures_has_none() {
    // Pictures n and x fit as B pictures of one group, but not when the group
    // is divided.
    let sequence = "..#...#...#.................nX..";
    let mut same = 0;
    for (noise, seed) in [6, 9, 12, 16, 20, 24]
        .into_iter()
        .flat_map(|noise| (1..5).map(move |seed| (noise, seed)))
    {
        let frames = noisy(sequence, (32, 32), noise, seed);
        let settings = settings_of(32, 32, 10, 250);
        for cap in (200..700).step_by(10) {
            let never = coded(&frames, settings, cap, |encoder| encoder.regrouped = false);
            if let Ok(never) = never {
                assert!(coded(&frames, settings, cap, |_| ()) == Ok(never), "{cap}");
                same += 1;
            }
        }
    }
    assert!(same > 100, "{same}");
}

#[test]
fn choosing_the_transform_size_refuses_no_picture_that_fits_without_it() {
    let bytes = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
    let (mut intra, mut inter) = (0, 0);
    for seed in 1..=60 {
        let sequence = ["nn", "n..n", ".nnnn", "..XnX", ".#..n#nn"][seed as usize % 5];
        let (qp, interval) = (
            [10, 14, 20][seed as usize % 3],
            [2, 5, 250][seed as usize % 4 % 3],
        );
        let size = [(32, 32), (64, 48)][seed as usize % 2];
        let frames = noisy(sequence, size, 8 + seed as usize % 25, seed);
        let mut settings = settings_of(size.0, size.1, qp, interval);
        if seed % 7 == 0 {
            settings.rate_mode = RateMode::Crf(qp);
        }
        let units = |cap: usize, threads: usize| -> Result<Vec<AccessUnit>> {
            let limits = Limits {
                access_unit_bytes: cap,
                ..Limits::default()
            };
            let mut encoder = Encoder::with_threads(settings, limits, threads)?;
            let mut units = Vec::new();
            for frame in &frames {
                units.extend(encoder.encode(picture(frame, size.0, size.1))?);
            }
            units.extend(encoder.finish()?);
            assert_eq!(encoder.limits.access_unit_bytes, cap);
            Ok(units)
        };
        let largest = |units: &[AccessUnit]| units.iter().map(bytes).max().unwrap();
        crate::tests::MAIN_PROFILE.set(true);
        let without = units(1_000_000, 1).unwrap();
        let cap = largest(&without);
        // Below its size, the pictures are coded again for size. The larger
        // parameter sets matter too much where the pictures are tiny.
        let smaller = units(cap - 1, 1)
            .ok()
            .map(|units| largest(&units))
            .filter(|cap| *cap > 300);
        crate::tests::MAIN_PROFILE.set(false);
        let with = units(1_000_000, 1).unwrap();
        let sets = |units: &[AccessUnit]| units[0].nals[..units[0].nals.len() - 1].concat().len();
        assert!(sets(&with) < sets(&without) + TRANSFORM_SET_BYTES);
        match with.iter().find(|unit| bytes(unit) > cap) {
            Some(unit) if unit.nals.len() > 1 => intra += 1,
            Some(_) => inter += 1,
            None => {}
        }
        for cap in [Some(cap), smaller].into_iter().flatten() {
            let mut fitting =
                units(cap, 1).unwrap_or_else(|error| panic!("{seed}, {cap}: {error:?}"));
            assert!(largest(&fitting) <= cap, "{seed}");
            for (unit, other) in fitting.iter().zip(units(cap, 3).unwrap()) {
                assert!(unit.nals == other.nals, "{seed}");
            }
            let nals: Vec<_> = fitting.iter().flat_map(|unit| unit.nals.clone()).collect();
            fitting.sort_by_key(|unit| unit.presentation);
            let shown: Vec<_> = fitting
                .into_iter()
                .map(|unit| unit.reconstruction)
                .collect();
            assert!(decoded_pictures(&nals) == shown, "{seed}");
        }
    }
    assert!(intra > 5 && inter > 5, "{intra} {inter}");
}

#[test]
fn choosing_the_transform_size_refuses_no_macroblock_that_fits_without_it() {
    // A macroblock of the first picture takes 3200 bits without the flag of
    // the transform size.
    for seed in [588, 14_668, 36_362, 45_348] {
        let mut random = Random(seed * 7919 + 1);
        assert_eq!(random.below(3), 2);
        let (qp, spread) = (10 + random.below(3) as u8, 100 + random.below(40));
        let base = random.below(256 - spread);
        let frames: Vec<Vec<u8>> = (0..2)
            .map(|_| {
                (0..32 * 32 * 3 / 2)
                    .map(|_| (base + random.below(spread)) as u8)
                    .collect()
            })
            .collect();
        let [without, with] = [true, false].map(|main| {
            crate::tests::MAIN_PROFILE.set(main);
            let nals = coded(&frames, settings_of(32, 32, qp, 250), 1_000_000, |_| ());
            decoded_pictures(&nals.unwrap())
        });
        assert_eq!(with.len(), 2, "{seed}");
        // It is coded as without the transform, not coarser or for size.
        assert!(with[0] == without[0], "{seed}");
    }
}

fn settings_of(width: usize, height: usize, qp: u8, idr_interval: u32) -> Settings {
    Settings {
        width,
        height,
        frame_rate: FrameRate::default(),
        sample_aspect_ratio: SampleAspectRatio::default(),
        rate_mode: RateMode::FixedQp(qp),
        deblocking: Deblocking::Enabled,
        gop: Gop::Fixed { idr_interval },
        colour: Colour {
            full_range: false,
            primaries: 1,
            transfer: 1,
            matrix: 1,
            chroma_location: 0,
        },
    }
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

/// Pictures that stay the same or change in one macroblock while the same
/// light goes on for one to four of every few pictures.
fn flashes(random: &mut Random, size: (usize, usize), count: usize) -> Vec<Vec<u8>> {
    let mut base = vec![128; size.0 * size.1 * 3 / 2];
    blocks(random, &mut base, size, (0, 0, 128));
    let mut light = base.clone();
    blocks(random, &mut light, size, (0, 0, 128));
    let (dark, lit) = (1 + random.below(6), 1 + random.below(4));
    (0..count)
        .map(|at| {
            if at % (dark + lit) >= dark {
                return light.clone();
            }
            if random.below(6) == 0 {
                let (x, y) = (random.below(size.0) / 16, random.below(size.1) / 16);
                blocks(random, &mut base, size, (x * 16, y * 16, 16));
            }
            base.clone()
        })
        .collect()
}

/// Everything a later call can read.
fn state(encoder: &Encoder) -> impl PartialEq + use<> {
    let held: Vec<_> = [&encoder.held, &encoder.lit]
        .into_iter()
        .flatten()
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
        (
            encoder.middle,
            encoder.regrouped,
            encoder.run,
            encoder.trend,
        ),
        (
            encoder.lit.len(),
            encoder.stays,
            encoder.long.as_ref().map(|(_, at)| *at),
        ),
        held,
        format!("{:?}", encoder.anchor),
        format!("{:?}", encoder.flash),
        encoder.older.iter().map(|(_, at)| *at).collect::<Vec<_>>(),
        encoder.previous_motion.clone(),
    )
}

/// The quarter-resolution luma kept is the last reference picture's, and
/// what each picture held remembers is measured from it, or from the last of
/// them for the flashes that wait.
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
    let lit = taken.len() - encoder.lit.len();
    let first = lit - encoder.held.len();
    let before = if first < lit {
        lowres(lit - 1)
    } else {
        anchor.clone()
    };
    for (at, held) in (first..).zip(encoder.held.iter().chain(&encoder.lit)) {
        let mut fresh = Held {
            lowres: lowres(at),
            ..Held::default()
        };
        fresh
            .follow(if at < lit { &anchor } else { &before })
            .unwrap();
        assert_eq!(held.forward, fresh.forward);
        assert_eq!(held.costs, fresh.costs);
    }
}

#[test]
fn failed_calls_in_random_sequences_change_no_state_and_no_stream() {
    let (mut failures, mut splits, mut divided) = (0, 0, 0);
    let (mut kept, mut waited) = (0, 0);
    for seed in 1..=180u64 {
        let flashing = seed > 120;
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let size = [(16, 16), (18, 34), (64, 48), (96, 64)][random.below(4)];
        let interval = [1, 3, 5, 9, 32][random.below(5)];
        let settings = settings_of(size.0, size.1, [10, 20, 28, 40][random.below(4)], interval);
        let count = 8 + random.below(8) + usize::from(flashing) * 12;
        let frames = if flashing {
            flashes(&mut random, size, count)
        } else {
            frames(&mut random, size, count)
        };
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
                // Too large before a flash, the pictures held may wait instead.
                let waits = codes && kind < 3 && call(&mut encoder.duplicate().unwrap()).is_ok();
                let result = (codes && !waits).then(|| call(&mut encoder));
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
                failures += usize::from(codes && !waits);
                waited += usize::from(waits);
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
                    // A kept flash comes before pictures that follow it.
                    if let [anchor, b] = &expected[..]
                        && b.presentation < anchor.presentation
                    {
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
            assert!(encoder.held.len() <= B_PICTURES && encoder.lit.len() <= B_PICTURES);
            check_held(&encoder, &taken, size);
            kept += usize::from(encoder.long.is_some());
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
        failures > 1000 && splits > 30 && divided > 5 && kept > 40 && waited < 60,
        "{failures} {splits} {divided} {kept} {waited}"
    );
}
