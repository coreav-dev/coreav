use super::*;
use crate::hash_samples;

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

struct Draw(u64);

impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len() as u64) as usize]
    }

    fn byte(&mut self) -> u8 {
        let any = self.below(256) as u8;
        self.pick(&[0, 1, 128, 254, 255, any])
    }

    fn points(&mut self, values: &mut [u8], scaling: &mut [u8], sorted: bool) {
        let step = 256 / values.len() as u64;
        for (i, (value, scale)) in values.iter_mut().zip(scaling).enumerate() {
            *value = if sorted {
                (i as u64 * step + self.below(step)) as u8
            } else {
                self.byte()
            };
            *scale = self.byte();
        }
    }

    fn grain(&mut self) -> FilmGrain {
        let mut g = FilmGrain::NONE;
        g.apply_grain = true;
        g.grain_seed = self.below(1 << 16) as u16;
        let sorted = self.below(4) != 0;
        let any = self.below(16) as u8;
        g.num_y_points = self.pick(&[0, 1, 14, any]);
        self.points(&mut g.point_y_value, &mut g.point_y_scaling, sorted);
        let any = self.below(16) as u8;
        g.num_cb_points = self.pick(&[0, 1, 10, any]);
        self.points(&mut g.point_cb_value, &mut g.point_cb_scaling, sorted);
        let any = self.below(16) as u8;
        g.num_cr_points = self.pick(&[0, 1, 10, any]);
        self.points(&mut g.point_cr_value, &mut g.point_cr_scaling, sorted);
        g.chroma_scaling_from_luma = self.below(3) == 0;
        g.grain_scaling_minus_8 = self.below(4) as u8;
        g.ar_coeff_lag = self.below(4) as u8;
        for c in g.ar_coeffs_y_plus_128.iter_mut() {
            *c = self.byte();
        }
        for c in g
            .ar_coeffs_cb_plus_128
            .iter_mut()
            .chain(&mut g.ar_coeffs_cr_plus_128)
        {
            *c = self.byte();
        }
        g.ar_coeff_shift_minus_6 = self.below(4) as u8;
        g.grain_scale_shift = self.below(4) as u8;
        for (mult, luma_mult, offset) in [
            (&mut g.cb_mult, &mut g.cb_luma_mult, &mut g.cb_offset),
            (&mut g.cr_mult, &mut g.cr_luma_mult, &mut g.cr_offset),
        ] {
            *mult = self.byte();
            *luma_mult = self.byte();
            let any = self.below(512) as u16;
            *offset = self.pick(&[0, 256, 511, any]);
        }
        g.overlap_flag = self.below(2) == 0;
        g.clip_to_restricted_range = self.below(2) == 0;
        g
    }

    fn size(&mut self) -> usize {
        let extra = self.below(3) * self.below(80);
        self.pick(&[1, 2, 3, 31, 33, 63, 65, 97]) + extra as usize
    }

    fn samples(&mut self, n: usize, max: u64) -> Vec<u16> {
        (0..n)
            .map(|_| match self.below(4) {
                0 => 0,
                1 => max as u16,
                _ => self.below(max + 1) as u16,
            })
            .collect()
    }
}

fn add_grain<P: Pixel>(
    g: &FilmGrain,
    frame: GrainFrame,
    bit_depth: BitDepth,
    data: &mut [Vec<P>; 3],
    chroma: (usize, usize),
) -> Option<()> {
    let (w, h) = (frame.w, frame.h);
    let [y, u, v] = data;
    let mut planes = vec![PlaneMut::new(y, w, w, h)?];
    if !frame.mono_chrome {
        planes.push(PlaneMut::new(u, chroma.0, chroma.0, chroma.1)?);
        planes.push(PlaneMut::new(v, chroma.0, chroma.0, chroma.1)?);
    }
    film_grain(g, &mut planes, frame, bit_depth)
}

/// The planes of a random frame with random grain added, or `None` when the
/// grain is refused, and its largest sample.
fn random_frame(draw: &mut Draw) -> (Option<[Vec<u16>; 3]>, u16) {
    let g = draw.grain();
    let bits = draw.pick(&[8u8, 10, 12]);
    let bit_depth = BitDepth::from_bits(bits).unwrap();
    let (mono_chrome, sub_x, sub_y) = draw.pick(&[
        (true, true, true),
        (false, true, true),
        (false, true, false),
        (false, false, false),
    ]);
    let (w, h) = (draw.size(), draw.size());
    let frame = GrainFrame {
        w,
        h,
        sub_x,
        sub_y,
        mono_chrome,
        mc_identity: draw.below(2) == 0,
    };
    let chroma = (
        (w + sub_x as usize) >> sub_x as usize,
        (h + sub_y as usize) >> sub_y as usize,
    );
    let max = (1u64 << bits) - 1;
    let mut data = [
        draw.samples(w * h, max),
        draw.samples(chroma.0 * chroma.1, max),
        draw.samples(chroma.0 * chroma.1, max),
    ];
    let result = if bits == 8 {
        let mut bytes = data.map(|plane| plane.into_iter().map(|s| s as u8).collect::<Vec<_>>());
        let result = add_grain(&g, frame, bit_depth, &mut bytes, chroma);
        data = bytes.map(|plane| plane.into_iter().map(u16::from).collect());
        result
    } else {
        add_grain(&g, frame, bit_depth, &mut data, chroma)
    };
    (result.map(|()| data), max as u16)
}

#[test]
fn random_parameters_and_sizes_keep_every_sample_in_range() {
    let mut draw = Draw(0x9e37_79b9_7f4a_7c15);
    let mut applied = 0;
    for k in 0..1500 {
        let (data, max) = random_frame(&mut draw);
        if let Some(data) = data {
            assert!(data.iter().flatten().all(|&s| s <= max), "frame {k}");
            applied += 1;
        }
    }
    assert!(applied > 500, "{applied}");
}

/// The hash is that of the kernels written from the specification's text,
/// one sample at a time, before they worked in rows.
#[test]
fn random_frames_keep_their_known_samples() {
    let mut draw = Draw(0x2545_f491_4f6c_dd1d);
    let mut hash = 0;
    for _ in 0..600 {
        let (data, _) = random_frame(&mut draw);
        hash = hash_samples(hash, data.iter().flatten().flatten());
    }
    assert_eq!(hash, 0x00e1_452b_cd67_ef20);
}
