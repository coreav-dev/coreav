use super::*;

const DEPTH: BitDepth = BitDepth::Eight;

fn source<'a>(curr: &'a [u8], cdef: &'a [u8], stripe: (isize, isize)) -> Source<'a, u8> {
    Source {
        curr: Plane::new(curr, 32, 32, 32).unwrap(),
        cdef: Plane::new(cdef, 32, 32, 32).unwrap(),
        plane_end_x: 31,
        plane_end_y: 31,
        stripe_start_y: stripe.0,
        stripe_end_y: stripe.1,
    }
}

const BLOCK: Block = Block {
    x: 8,
    y: 8,
    w: 8,
    h: 4,
    to_y: 8,
};

fn wiener(src: &Source<'_, u8>, coeffs: [[i32; 3]; 2]) -> Option<Vec<u8>> {
    let mut out = vec![0u8; 32 * 32];
    let mut dst = PlaneMut::new(&mut out, 32, 32, 32).unwrap();
    wiener_filter(src, &mut dst, BLOCK, coeffs, DEPTH)?;
    Some(out)
}

fn sgr(src: &Source<'_, u8>, params: [i32; 4], xqd: [i32; 2]) -> Option<Vec<u8>> {
    let mut out = vec![0u8; 32 * 32];
    let mut dst = PlaneMut::new(&mut out, 32, 32, 32).unwrap();
    self_guided_filter(src, &mut dst, BLOCK, params, xqd, DEPTH)?;
    Some(out)
}

fn block(out: &[u8]) -> Vec<u8> {
    (8..12)
        .flat_map(|y| out[y * 32 + 8..y * 32 + 16].to_vec())
        .collect()
}

#[test]
fn constant_planes_pass_through_both_filters() {
    let plane = vec![90u8; 32 * 32];
    let src = source(&plane, &plane, (-8, 55));
    assert_eq!(
        block(&wiener(&src, [[3, -7, 15], [-1, 5, -9]]).unwrap()),
        vec![90; 32]
    );
    assert_eq!(
        block(&sgr(&src, [2, 12, 1, 4], [-32, 31]).unwrap()),
        vec![90; 32]
    );
}

#[test]
fn zero_coefficients_and_an_identity_projection_copy_the_cdef_samples() {
    let curr = vec![0u8; 32 * 32];
    let cdef: Vec<u8> = (0..32 * 32).map(|i| ((i * 37) % 251) as u8).collect();
    let src = source(&curr, &cdef, (-8, 55));
    let want: Vec<u8> = (8..12)
        .flat_map(|y| cdef[y * 32 + 8..y * 32 + 16].to_vec())
        .collect();
    assert_eq!(block(&wiener(&src, [[0; 3]; 2]).unwrap()), want);
    assert_eq!(block(&sgr(&src, [2, 12, 1, 4], [0, 1 << 7]).unwrap()), want);
}

#[test]
fn rows_outside_the_stripe_come_from_the_deblocked_frame() {
    let curr = vec![0u8; 32 * 32];
    let cdef = vec![200u8; 32 * 32];
    let inside = source(&curr, &cdef, (0, 31));
    let edge = source(&curr, &cdef, (10, 31));
    let coeffs = [[3, -7, 15], [0, 0, 0]];
    assert_eq!(block(&wiener(&inside, coeffs).unwrap()), vec![200; 32]);
    let near = block(&wiener(&edge, coeffs).unwrap());
    assert_ne!(near, vec![200; 32]);
    let params = [2, 12, 1, 4];
    assert_eq!(
        block(&sgr(&inside, params, [-32, 31]).unwrap()),
        vec![200; 32]
    );
    assert_ne!(
        block(&sgr(&edge, params, [-32, 31]).unwrap()),
        vec![200; 32]
    );
}

#[test]
fn only_two_rows_past_the_stripe_are_read() {
    let mut curr = vec![0u8; 32 * 32];
    let cdef = vec![100u8; 32 * 32];
    for y in 0..32 {
        curr[y * 32..y * 32 + 32].fill(if y == 4 || y == 5 { 50 } else { 250 });
    }
    let src = source(&curr, &cdef, (6, 31));
    let first = wiener(&src, [[3, -7, 15], [0, 0, 0]]).unwrap();
    for y in 0..4 {
        curr[y * 32..y * 32 + 32].fill(7);
    }
    let src = source(&curr, &cdef, (6, 31));
    assert_eq!(wiener(&src, [[3, -7, 15], [0, 0, 0]]).unwrap(), first);
}

#[test]
fn blocks_outside_the_planes_are_refused() {
    let plane = vec![0u8; 32 * 32];
    let src = source(&plane, &plane, (-8, 55));
    let mut out = vec![0u8; 32 * 32];
    let mut dst = PlaneMut::new(&mut out, 32, 32, 32).unwrap();
    let outside = Block {
        x: 28,
        y: 8,
        w: 8,
        h: 4,
        to_y: 8,
    };
    assert_eq!(
        wiener_filter(&src, &mut dst, outside, [[0; 3]; 2], DEPTH),
        None
    );
    assert_eq!(
        self_guided_filter(&src, &mut dst, outside, [2, 12, 1, 4], [0, 0], DEPTH),
        None
    );
    let wide = Source {
        plane_end_x: 32,
        ..src
    };
    assert_eq!(
        wiener_filter(&wide, &mut dst, BLOCK, [[0; 3]; 2], DEPTH),
        None
    );
}

#[test]
fn stripes_whose_rows_are_outside_the_planes_are_refused() {
    let plane = vec![0u8; 32 * 32];
    for (stripe, done) in [
        ((-8, 55), true),
        ((33, 55), true),
        ((34, 55), false),
        ((-64, -2), true),
        ((-64, -3), false),
    ] {
        let src = source(&plane, &plane, stripe);
        assert_eq!(wiener(&src, [[0; 3]; 2]).is_some(), done, "{stripe:?}");
        assert_eq!(
            sgr(&src, [2, 12, 1, 4], [0, 0]).is_some(),
            done,
            "{stripe:?}"
        );
    }
}
