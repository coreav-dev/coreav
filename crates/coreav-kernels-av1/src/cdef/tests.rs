use super::*;

const DEPTH: BitDepth = BitDepth::Eight;

/// A 16x16 plane whose samples are `f(x, y)`.
fn plane_of(f: impl Fn(usize, usize) -> u8) -> Vec<u8> {
    (0..16 * 16).map(|i| f(i % 16, i / 16)).collect()
}

fn direction(samples: &[u8]) -> (usize, i64) {
    cdef_direction(Plane::new(samples, 16, 16, 16).unwrap(), 4, 4, DEPTH).unwrap()
}

#[test]
fn stripes_give_their_direction() {
    let (dir, var) = direction(&plane_of(|_, y| if y % 2 == 0 { 40 } else { 200 }));
    assert_eq!(dir, 2);
    assert!(var > 0);
    let (dir, var) = direction(&plane_of(|x, _| if x % 2 == 0 { 40 } else { 200 }));
    assert_eq!(dir, 6);
    assert!(var > 0);
    assert_eq!(direction(&plane_of(|_, _| 90)), (0, 0));
}

fn strength(pri: i64, sec: i64, dir: usize) -> CdefStrength {
    CdefStrength {
        pri,
        sec,
        damping: 6,
        dir,
    }
}

fn filtered(src: &[u8], w: usize, h: usize, s: CdefStrength) -> Vec<u8> {
    let mut out = src.to_vec();
    let mut dst = PlaneMut::new(&mut out, 16, 16, 16).unwrap();
    cdef_filter(
        Plane::new(src, 16, w, h).unwrap(),
        &mut dst,
        4,
        4,
        4,
        8,
        8,
        s,
        DEPTH,
    )
    .unwrap();
    out
}

#[test]
fn zero_strengths_and_constant_blocks_leave_samples_unchanged() {
    let noisy = plane_of(|x, y| ((x * 37 + y * 91) % 251) as u8);
    assert_eq!(filtered(&noisy, 16, 16, strength(0, 0, 3)), noisy);
    let flat = plane_of(|_, _| 128);
    assert_eq!(filtered(&flat, 16, 16, strength(15, 4, 5)), flat);
}

#[test]
fn filtered_samples_stay_within_the_taps_they_read() {
    let noisy = plane_of(|x, y| ((x * 37 + y * 91) % 251) as u8);
    for dir in 0..8 {
        let out = filtered(&noisy, 16, 16, strength(15, 4, dir));
        assert_ne!(out, noisy, "dir {dir}");
        for y in 4..12 {
            for x in 4..12 {
                let noisy = &noisy;
                let near = (y - 2..=y + 2)
                    .flat_map(|yy| (x - 2..=x + 2).map(move |xx| noisy[yy * 16 + xx]));
                let (lo, hi) = (near.clone().min().unwrap(), near.max().unwrap());
                assert!(
                    (lo..=hi).contains(&out[y * 16 + x]),
                    "dir {dir} at {x}, {y}"
                );
            }
        }
    }
}

#[test]
fn samples_outside_the_source_are_not_read() {
    let samples = plane_of(|x, y| if x < 12 && y < 12 { 100 } else { 110 });
    for dir in 0..8 {
        assert_eq!(
            filtered(&samples, 12, 12, strength(15, 4, dir)),
            samples,
            "dir {dir}"
        );
        assert_ne!(
            filtered(&samples, 16, 16, strength(15, 4, dir)),
            samples,
            "dir {dir}"
        );
    }
}

#[test]
fn blocks_outside_the_planes_are_refused() {
    let samples = plane_of(|_, _| 0);
    let mut out = samples.clone();
    let mut dst = PlaneMut::new(&mut out, 16, 16, 16).unwrap();
    let src = Plane::new(&samples, 16, 10, 16).unwrap();
    assert_eq!(
        cdef_filter(src, &mut dst, 4, 4, 4, 8, 8, strength(15, 4, 0), DEPTH),
        None
    );
    assert_eq!(cdef_direction(src, 4, 4, DEPTH), None);
    let src = Plane::new(&samples, 16, 16, 16).unwrap();
    for (to_y, held) in [(0, true), (8, true), (9, false)] {
        let done = cdef_filter(src, &mut dst, 4, 4, to_y, 8, 8, strength(15, 4, 0), DEPTH);
        assert_eq!(done.is_some(), held, "{to_y}");
    }
}
