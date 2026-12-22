use super::*;

const W: usize = 70;
const H: usize = 40;

fn frame(sub: bool) -> GrainFrame {
    GrainFrame {
        w: W,
        h: H,
        sub_x: sub,
        sub_y: sub,
        mono_chrome: false,
        mc_identity: false,
    }
}

fn luma_grain() -> FilmGrain {
    let mut g = FilmGrain::NONE;
    g.apply_grain = true;
    g.grain_seed = 7391;
    g.num_y_points = 2;
    g.point_y_value[..2].copy_from_slice(&[0, 255]);
    g.point_y_scaling[..2].copy_from_slice(&[255, 255]);
    g.overlap_flag = true;
    g
}

/// Three planes of `W` by `H` samples of `value`, the grain added.
fn grained(g: &FilmGrain, f: GrainFrame, value: u8) -> Option<[Vec<u8>; 3]> {
    let mut data = [vec![value; W * H], vec![value; W * H], vec![value; W * H]];
    let [y, u, v] = &mut data;
    let mut planes = [
        PlaneMut::new(y, W, W, H)?,
        PlaneMut::new(u, W, W, H)?,
        PlaneMut::new(v, W, W, H)?,
    ];
    film_grain(g, &mut planes, f, BitDepth::Eight)?;
    Some(data)
}

#[test]
fn the_random_number_process_shifts_the_register() {
    let mut random = Random(1);
    assert_eq!(random.number(11), 1024);
    assert_eq!(random.0, 0x8000);
    assert_eq!(random.number(11), 512);
    assert_eq!(random.0, 0x4000);
}

#[test]
fn the_scaling_lookup_interpolates_between_points_and_holds_their_ends() {
    let lut = scaling_lut(&[64, 128], &[32, 96], 2).unwrap();
    assert_eq!(lut[0], 32);
    assert_eq!(lut[63], 32);
    for x in 0..64 {
        assert_eq!(lut[64 + x], 32 + x as i64);
    }
    assert!(lut[128..].iter().all(|&v| v == 96));
    assert_eq!(scaling_lut(&[64, 128], &[32, 96], 0).unwrap(), [0; 256]);
    assert_eq!(scaling_lut(&[128, 64], &[32, 96], 2), None);
    assert_eq!(scaling_lut(&[64, 64], &[32, 96], 2), None);
    assert_eq!(scaling_lut(&[64], &[32], 2), None);
}

#[test]
fn above_8_bits_the_scaling_lookup_interpolates_between_entries() {
    let lut = scaling_lut(&[64, 128], &[32, 96], 2).unwrap();
    assert_eq!(scale_lut(&lut, 64 * 4 + 2, BitDepth::Ten), 33);
    assert_eq!(scale_lut(&lut, 64 * 4 + 1, BitDepth::Ten), 32);
    assert_eq!(scale_lut(&lut, 1023, BitDepth::Ten), 96);
    assert_eq!(scale_lut(&lut, 65, BitDepth::Eight), 33);
}

#[test]
fn luma_grain_changes_only_luma_and_depends_on_the_seed() {
    let g = luma_grain();
    let [y, u, v] = grained(&g, frame(true), 128).unwrap();
    assert!(y.iter().filter(|&&s| s != 128).count() > W * H / 2);
    assert!(u.iter().chain(&v).all(|&s| s == 128));
    let mut other = g;
    other.grain_seed = 7392;
    assert_ne!(grained(&other, frame(true), 128).unwrap()[0], y);
    assert_eq!(grained(&g, frame(true), 128).unwrap()[0], y);
}

#[test]
fn no_points_leave_the_frame_unchanged() {
    let mut g = luma_grain();
    g.num_y_points = 0;
    let out = grained(&g, frame(false), 99).unwrap();
    assert!(out.iter().flatten().all(|&s| s == 99));
}

#[test]
fn chroma_scaling_from_luma_adds_grain_to_both_chroma_planes() {
    let mut g = luma_grain();
    g.chroma_scaling_from_luma = true;
    let [_, u, v] = grained(&g, frame(true), 128).unwrap();
    let (cw, ch) = (W.div_ceil(2), H.div_ceil(2));
    let inside = |p: &[u8]| {
        (0..ch)
            .flat_map(|y| (0..cw).map(move |x| (x, y)))
            .filter(|&(x, y)| p[y * W + x] != 128)
            .count()
    };
    assert!(inside(&u) > cw * ch / 2);
    assert!(inside(&v) > cw * ch / 2);
    assert_ne!(u, v);
    let outside = |p: &[u8]| {
        (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .filter(|&(x, y)| x >= cw || y >= ch)
            .all(|(x, y)| p[y * W + x] == 128)
    };
    assert!(outside(&u) && outside(&v));
}

#[test]
fn the_restricted_range_bounds_every_sample() {
    let mut g = luma_grain();
    g.clip_to_restricted_range = true;
    g.chroma_scaling_from_luma = true;
    g.grain_scale_shift = 0;
    for value in [0, 128, 255] {
        let [y, u, v] = grained(&g, frame(false), value).unwrap();
        assert!(y.iter().all(|&s| (16..=235).contains(&s)), "{value}");
        assert!(
            u.iter().chain(&v).all(|&s| (16..=240).contains(&s)),
            "{value}"
        );
    }
    let mut identity = frame(false);
    identity.mc_identity = true;
    let [_, u, v] = grained(&g, identity, 255).unwrap();
    assert!(u.iter().chain(&v).all(|&s| (16..=235).contains(&s)));
}

#[test]
fn overlap_changes_only_the_samples_next_to_block_and_stripe_edges() {
    let g = luma_grain();
    let mut apart = g;
    apart.overlap_flag = false;
    let (with, without) = (
        grained(&g, frame(false), 128).unwrap(),
        grained(&apart, frame(false), 128).unwrap(),
    );
    for y in 0..H {
        for x in 0..W {
            let edge = (x % 32 < 2 && x >= 32) || (y % 32 < 2 && y >= 32);
            if !edge {
                assert_eq!(with[0][y * W + x], without[0][y * W + x], "({x}, {y})");
            }
        }
    }
    assert_ne!(with[0], without[0]);
}

#[test]
fn planes_smaller_than_the_frame_or_unordered_points_are_refused_unchanged() {
    let g = luma_grain();
    let mut small = frame(false);
    small.w = W + 1;
    assert_eq!(grained(&g, small, 128), None);
    let mut data = vec![128u8; W * H];
    let mut planes = [PlaneMut::new(&mut data, W, W, H).unwrap()];
    assert_eq!(
        film_grain(&g, &mut planes, frame(false), BitDepth::Eight),
        None
    );
    let mut unordered = g;
    unordered.point_y_value[..2].copy_from_slice(&[200, 100]);
    let mut data = [vec![128u8; W * H], vec![128u8; W * H], vec![128u8; W * H]];
    let [y, u, v] = &mut data;
    let mut planes = [
        PlaneMut::new(y, W, W, H).unwrap(),
        PlaneMut::new(u, W, W, H).unwrap(),
        PlaneMut::new(v, W, W, H).unwrap(),
    ];
    assert_eq!(
        film_grain(&unordered, &mut planes, frame(false), BitDepth::Eight),
        None
    );
    assert!(data.iter().flatten().all(|&s| s == 128));
}
