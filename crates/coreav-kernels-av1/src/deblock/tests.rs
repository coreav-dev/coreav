use super::*;

const DEPTH: BitDepth = BitDepth::Eight;
const OPEN: Strength = Strength {
    limit: 63,
    blimit: 193,
    thresh: 3,
};

/// A 16x16 plane whose samples are `f(x, y)`.
fn plane_of(f: impl Fn(usize, usize) -> u8) -> Vec<u8> {
    (0..16 * 16).map(|i| f(i % 16, i / 16)).collect()
}

fn filter(
    samples: &mut [u8],
    x: usize,
    y: usize,
    pass: Pass,
    size: FilterSize,
    chroma: bool,
    s: Strength,
) -> Option<()> {
    let mut plane = PlaneMut::new(samples, 16, 16, 16).unwrap();
    loop_filter_edge(&mut plane, x, y, pass, 4, size, chroma, s, DEPTH)
}

#[test]
fn the_narrow_filter_moves_the_two_samples_beside_a_small_step() {
    let mut samples = plane_of(|x, _| if x < 8 { 100 } else { 104 });
    filter(
        &mut samples,
        8,
        4,
        Pass::Vertical,
        FilterSize::Four,
        false,
        OPEN,
    )
    .unwrap();
    for y in 0..16 {
        let row = &samples[y * 16 + 4..y * 16 + 12];
        let want: &[u8] = if (4..8).contains(&y) {
            &[100, 100, 101, 101, 102, 103, 104, 104]
        } else {
            &[100, 100, 100, 100, 104, 104, 104, 104]
        };
        assert_eq!(row, want, "row {y}");
    }
}

#[test]
fn horizontal_edges_filter_the_transposed_lines() {
    let step = |a: usize| if a < 8 { 90 } else { 93 + (a % 3) as u8 };
    for size in [FilterSize::Four, FilterSize::Eight, FilterSize::Sixteen] {
        let mut across = plane_of(|x, y| step(x).wrapping_add(y as u8));
        let mut down = plane_of(|x, y| step(y).wrapping_add(x as u8));
        filter(&mut across, 8, 0, Pass::Vertical, size, false, OPEN).unwrap();
        filter(&mut down, 0, 8, Pass::Horizontal, size, false, OPEN).unwrap();
        for y in 0..16 {
            for x in 0..16 {
                assert_eq!(across[y * 16 + x], down[x * 16 + y], "{size:?} at {x}, {y}");
            }
        }
    }
}

#[test]
fn flat_sides_take_the_wide_filters() {
    let step = plane_of(|x, _| if x < 8 { 100 } else { 110 });
    let mut wide = step.clone();
    filter(
        &mut wide,
        8,
        0,
        Pass::Vertical,
        FilterSize::Sixteen,
        false,
        OPEN,
    )
    .unwrap();
    assert_eq!(
        wide[..16],
        [
            100, 100, 101, 101, 102, 103, 103, 104, 106, 107, 108, 108, 109, 109, 110, 110
        ]
    );
    let mut eight = step.clone();
    filter(
        &mut eight,
        8,
        0,
        Pass::Vertical,
        FilterSize::Eight,
        false,
        OPEN,
    )
    .unwrap();
    assert_eq!(
        eight[..16],
        [
            100, 100, 100, 100, 100, 101, 103, 104, 106, 108, 109, 110, 110, 110, 110, 110
        ]
    );
}

#[test]
fn a_step_above_the_limits_is_left_alone() {
    let before = plane_of(|x, _| if x < 8 { 10 } else { 250 });
    for size in [FilterSize::Four, FilterSize::Eight, FilterSize::Sixteen] {
        let mut samples = before.clone();
        filter(&mut samples, 8, 0, Pass::Vertical, size, false, OPEN).unwrap();
        assert_eq!(samples, before);
    }
}

#[test]
fn constant_planes_are_unchanged() {
    let before = plane_of(|_, _| 77);
    for (size, chroma) in [
        (FilterSize::Four, false),
        (FilterSize::Eight, false),
        (FilterSize::Eight, true),
        (FilterSize::Sixteen, false),
    ] {
        let mut samples = before.clone();
        filter(&mut samples, 8, 8, Pass::Horizontal, size, chroma, OPEN).unwrap();
        assert_eq!(samples, before);
    }
}

#[test]
fn ten_bit_samples_filter_at_their_own_precision() {
    let mut ten: Vec<u16> = (0..16 * 16)
        .map(|i| if i % 16 < 8 { 400 } else { 416 })
        .collect();
    let mut plane = PlaneMut::new(&mut ten, 16, 16, 16).unwrap();
    loop_filter_edge(
        &mut plane,
        8,
        0,
        Pass::Vertical,
        4,
        FilterSize::Four,
        false,
        OPEN,
        BitDepth::Ten,
    )
    .unwrap();
    assert_eq!(ten[4..12], [400, 400, 403, 406, 410, 413, 416, 416]);
}

#[test]
fn edges_whose_filter_would_leave_the_plane_are_refused() {
    let before = plane_of(|x, _| x as u8);
    for (x, size) in [
        (1, FilterSize::Four),
        (3, FilterSize::Eight),
        (6, FilterSize::Sixteen),
        (10, FilterSize::Sixteen),
    ] {
        let mut samples = before.clone();
        assert_eq!(
            filter(&mut samples, x, 0, Pass::Vertical, size, false, OPEN),
            None,
            "{x} {size:?}"
        );
        assert_eq!(samples, before);
    }
    let mut samples = before.clone();
    assert_eq!(
        filter(
            &mut samples,
            8,
            13,
            Pass::Vertical,
            FilterSize::Four,
            false,
            OPEN
        ),
        None
    );
}

/// A 48x48 plane of samples close to each other, by a linear congruential
/// generator, with a step of 6 every 16 samples both ways.
fn noise() -> Vec<u8> {
    let mut state = 1u32;
    (0..48 * 48)
        .map(|i| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let steps = (i % 48) / 16 + (i / 48) / 16;
            100 + 6 * steps as u8 + (state >> 16) as u8 % 3
        })
        .collect()
}

#[test]
fn a_run_of_lines_is_filtered_as_its_fours_are() {
    for pass in [Pass::Vertical, Pass::Horizontal] {
        for (size, chroma) in [
            (FilterSize::Four, false),
            (FilterSize::Eight, false),
            (FilterSize::Eight, true),
            (FilterSize::Sixteen, false),
        ] {
            for lines in (4..=40).step_by(4) {
                let before = noise();
                let (mut run, mut fours) = (before.clone(), before.clone());
                let filter = |samples: &mut [u8], along: usize, lines: usize| {
                    let (x, y) = match pass {
                        Pass::Vertical => (16, along),
                        Pass::Horizontal => (along, 16),
                    };
                    let mut plane = PlaneMut::new(samples, 48, 48, 48).unwrap();
                    loop_filter_edge(&mut plane, x, y, pass, lines, size, chroma, OPEN, DEPTH)
                };
                filter(&mut run, 4, lines).unwrap();
                for four in (0..lines).step_by(4) {
                    filter(&mut fours, 4 + four, 4).unwrap();
                }
                assert_ne!(run, before);
                assert_eq!(run, fours, "{pass:?} {size:?} chroma {chroma} {lines}");
            }
        }
    }
}

#[test]
fn a_run_that_leaves_the_plane_is_refused() {
    for (pass, x, y) in [(Pass::Vertical, 16, 36), (Pass::Horizontal, 36, 16)] {
        let before = noise();
        let mut samples = before.clone();
        let mut plane = PlaneMut::new(&mut samples, 48, 48, 48).unwrap();
        let size = FilterSize::Sixteen;
        let done = loop_filter_edge(&mut plane, x, y, pass, 16, size, false, OPEN, DEPTH);
        assert_eq!(done, None);
        assert_eq!(samples, before);
    }
}
