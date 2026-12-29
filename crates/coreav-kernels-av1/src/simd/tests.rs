//! Every AVX2 kernel against its scalar twin, on random inputs that reach
//! each size, filter, mask and edge.

use crate::tables::SUBPEL_FILTERS;
use crate::{
    BitDepth, Blend, CdefStrength, Cfl, FilmGrain, FilterSize, GrainFrame, InterBlock,
    InterpFilter, Intra, IntraMode, Mask, Pass, Pixel, Plane, PlaneMut, RestorationBlock, Source,
    Strength, TxSize, TxType, WarpBlock, block_inter_prediction, block_warp, cdef_direction,
    cdef_filter, difference_weight_mask, film_grain, inverse_transform_add, loop_filter_edge,
    overlap_blend, predict_cfl, predict_intra, self_guided_filter, setup_shear, wiener_filter,
    without_simd, write_compound, write_inter_intra, write_prediction,
};

pub(super) struct Random(u64);

impl Random {
    pub(super) fn new() -> Self {
        Random(0x9e37_79b9_7f4a_7c15)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number from `low` to `high`.
    pub(super) fn range(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next() >> 8) as i64 % (high - low + 1)
    }

    pub(super) fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.range(0, from.len() as i64 - 1) as usize]
    }

    /// `n` samples: any, or only the smallest and largest.
    pub(super) fn samples<P: Pixel>(&mut self, n: usize, bit_depth: BitDepth) -> Vec<P> {
        let extremes = self.next() & 1 == 0;
        (0..n)
            .map(|_| {
                let v = self.range(0, bit_depth.max());
                let v = if extremes {
                    (v & 1) * bit_depth.max()
                } else {
                    v
                };
                P::clip(v, bit_depth)
            })
            .collect()
    }
}

/// Runs `test` where the CPU has AVX2, which CI's hosts must have.
pub(super) fn with_avx2(test: impl FnOnce(&mut Random)) {
    if super::Avx2::detect().is_none() {
        assert!(
            std::env::var_os("COREAV_REQUIRE_AVX2").is_none(),
            "this host must have AVX2"
        );
        return;
    }
    test(&mut Random::new());
}

/// `f` with the AVX2 kernels, checked to equal `f` with the scalar ones.
pub(super) fn same<T: PartialEq + core::fmt::Debug>(context: &str, f: impl Fn() -> T) -> T {
    let result = f();
    assert!(result == without_simd(&f), "{context}");
    result
}

const FILTERS: [InterpFilter; 4] = [
    InterpFilter::EightTap,
    InterpFilter::EightTapSmooth,
    InterpFilter::EightTapSharp,
    InterpFilter::Bilinear,
];
const SIDES: [usize; 7] = [2, 4, 8, 16, 32, 64, 128];

fn side(random: &mut Random) -> usize {
    if random.range(0, 7) == 0 {
        random.range(1, 128) as usize
    } else {
        random.pick(&SIDES)
    }
}

fn prediction<P: Pixel>(
    random: &mut Random,
    bit_depth: BitDepth,
    compound: bool,
    (w, h): (usize, usize),
) -> Vec<i16> {
    let (width, height) = (random.range(1, 180) as usize, random.range(1, 180) as usize);
    let stride = width + random.range(0, 40) as usize;
    let data = random.samples::<P>(stride * height, bit_depth);
    let at = |random: &mut Random, last: usize, side: usize| {
        let whole = random.range(-(side as i64) - 12, last as i64 + 12);
        let fraction = if random.range(0, 3) == 0 {
            0
        } else {
            random.range(0, 1023)
        };
        whole * 1024 + fraction
    };
    // The picture can end before the plane that holds it.
    let last = |random: &mut Random, side: usize| {
        let past = random.pick(&[0, 0, 1, 2, 9]).min(side as i64 - 1);
        side - 1 - past as usize
    };
    let (last_x, last_y) = (last(random, width), last(random, height));
    let block = InterBlock {
        x: at(random, last_x, w),
        y: at(random, last_y, h),
        x_step: 1024,
        y_step: 1024,
        w,
        h,
        last_x,
        last_y,
        filter: [random.pick(&FILTERS), random.pick(&FILTERS)],
        compound,
    };
    let len = w * h + random.range(0, 3) as usize;
    same(&format!("{block:?} {bit_depth:?} {width} {height}"), || {
        let reference = Plane::new(&data, stride, width, height).unwrap();
        let mut pred = vec![i16::MIN; len];
        block_inter_prediction(&reference, &block, bit_depth, &mut pred).unwrap();
        pred
    })
}

/// Predictions at every whole position around each edge and corner of a
/// picture that ends before its plane does.
fn inter_edges<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    for (w, h) in [(2, 8), (4, 4), (8, 8), (12, 3), (16, 8), (17, 5), (64, 2)] {
        for (right, below) in [(0, 0), (1, 2), (24, 1), (40, 0)] {
            let (last_x, last_y) = (w + 23, h + 23);
            let (width, height) = (last_x + 1 + right, last_y + 1 + below);
            let data = random.samples::<P>(width * height, bit_depth);
            let around = |last: usize, side: usize| {
                let end = (last - side) as i64;
                (-9..=4).chain(end - 6..=end + 3)
            };
            let inside = 9;
            let along_x = around(last_x, w).map(|x| (x, inside));
            // The last column whose filter stays inside the picture.
            let end = (last_x - w - 3) as i64;
            let along_y = around(last_y, h).flat_map(|y| [(inside, y), (3, y), (-2, y), (end, y)]);
            for (x, y) in along_x.chain(along_y) {
                let block = InterBlock {
                    x: x * 1024 + 7 * 64,
                    y: y * 1024 + 9 * 64,
                    x_step: 1024,
                    y_step: 1024,
                    w,
                    h,
                    last_x,
                    last_y,
                    filter: [InterpFilter::EightTapSharp; 2],
                    compound: random.next() & 1 == 0,
                };
                same(&format!("{block:?} {bit_depth:?} {width} {height}"), || {
                    let reference = Plane::new(&data, width, width, height).unwrap();
                    let mut pred = vec![i16::MIN; w * h];
                    block_inter_prediction(&reference, &block, bit_depth, &mut pred).unwrap();
                    pred
                });
            }
        }
    }
}

#[test]
fn inter_prediction_repeats_the_edges_of_a_picture_smaller_than_its_plane() {
    with_avx2(|random| {
        inter_edges::<u8>(random, BitDepth::Eight);
        inter_edges::<u16>(random, BitDepth::Ten);
        inter_edges::<u16>(random, BitDepth::Twelve);
    });
}

fn inter<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (w, h) = (side(random), side(random));
    let single = prediction::<P>(random, bit_depth, false, (w, h));
    let preds = [(); 2].map(|()| prediction::<P>(random, bit_depth, true, (w, h)));
    let (x, y) = (random.range(0, 9) as usize, random.range(0, 3) as usize);
    let (vw, vh) = (
        random.range(1, w as i64) as usize,
        random.range(1, h as i64) as usize,
    );
    let (vw, vh) = random.pick(&[(w, h), (w, h), (vw, vh)]);
    let (width, height) = (
        x + vw + random.range(0, 5) as usize,
        y + vh + random.range(0, 1) as usize,
    );
    let before = random.samples::<P>(width * height, bit_depth);
    let written = |f: &dyn Fn(&mut PlaneMut<'_, P>) -> Option<()>| {
        let mut data = before.clone();
        f(&mut PlaneMut::new(&mut data, width, width, height).unwrap()).unwrap();
        data
    };
    let context = format!("{w}x{h} {vw}x{vh} {bit_depth:?}");
    same(&format!("write {context}"), || {
        written(&|p| write_prediction(p, x, y, vw, vh, &single, w, bit_depth))
    });

    let shift = random.pick(&[(false, false), (true, false), (true, true)]);
    let (mw, mh) = (w << u8::from(shift.0), h << u8::from(shift.1));
    let stride = mw + random.range(0, 3) as usize;
    let weights: Vec<u8> = (0..(mh - 1) * stride + mw)
        .map(|_| random.pick(&[0, 64, 1, 63, 32, 17]))
        .collect();
    let mask = Mask {
        weights: &weights,
        stride,
        sub_x: shift.0,
        sub_y: shift.1,
    };
    same(&format!("inter-intra {context} {shift:?}"), || {
        written(&|p| write_inter_intra(p, x, y, vw, vh, &single, w, &mask, bit_depth))
    });
    let (fwd, bck) = random.pick(&[(9, 7), (11, 5), (12, 4), (13, 3), (7, 9), (3, 13)]);
    for blend in [
        Blend::Average,
        Blend::Distance { fwd, bck },
        Blend::Mask(&mask),
    ] {
        same(&format!("compound {context} {shift:?} {blend:?}"), || {
            let preds = [&preds[0][..], &preds[1][..]];
            written(&|p| write_compound(p, x, y, vw, vh, preds, w, blend, bit_depth))
        });
    }
    let inverse = random.next() & 1 == 0;
    same(&format!("difference {context}"), || {
        let mut mask = vec![99; w * h + 1];
        let preds = [&preds[0][..], &preds[1][..]];
        difference_weight_mask(preds, w, h, w, inverse, bit_depth, &mut mask).unwrap();
        mask
    });
    let from_left = random.next() & 1 == 0;
    let weights = &weights[..if from_left { vw } else { vh }];
    same(&format!("overlap {context} {from_left}"), || {
        written(&|p| {
            overlap_blend(
                p,
                (x, y),
                (vw, vh),
                &single,
                w,
                weights,
                from_left,
                bit_depth,
            )
        })
    });
}

#[test]
fn inter_prediction_and_its_writes_equal_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..2000 {
            inter::<u8>(random, BitDepth::Eight);
            inter::<u16>(random, BitDepth::Ten);
            inter::<u16>(random, BitDepth::Twelve);
        }
    });
}

#[test]
fn a_region_without_columns_or_rows_is_left_alone() {
    with_avx2(|_| {
        for (w, h) in [(0, 0), (0, 1), (0, 5), (1, 0), (20, 0)] {
            for stride in [w, w + 3] {
                let context = format!("{w}x{h} rows {stride} apart");
                let mask = Mask {
                    weights: &[],
                    stride,
                    sub_x: false,
                    sub_y: false,
                };
                let bit_depth = BitDepth::Eight;
                let written = |f: &dyn Fn(&mut PlaneMut<'_, u8>) -> Option<()>| {
                    let mut data = [7; 32 * 8];
                    let done = f(&mut PlaneMut::new(&mut data, 32, 32, 8).unwrap());
                    assert_eq!(data, [7; 32 * 8]);
                    done
                };
                same(&format!("write {context}"), || {
                    written(&|p| write_prediction(p, 1, 1, w, h, &[], stride, bit_depth))
                });
                same(&format!("inter-intra {context}"), || {
                    written(&|p| write_inter_intra(p, 1, 1, w, h, &[], stride, &mask, bit_depth))
                });
                for blend in [Blend::Average, Blend::Mask(&mask)] {
                    let preds = [&[][..]; 2];
                    same(&format!("compound {context}"), || {
                        written(&|p| write_compound(p, 1, 1, w, h, preds, stride, blend, bit_depth))
                    });
                }
                for from_left in [false, true] {
                    same(&format!("overlap {context}"), || {
                        let (at, size, weights) = ((1, 1), (w, h), [64; 32]);
                        written(&|p| {
                            overlap_blend(p, at, size, &[], stride, &weights, from_left, bit_depth)
                        })
                    });
                }
                let difference = same(&format!("difference {context}"), || {
                    let mut mask = [9; 4];
                    let preds = [&[][..]; 2];
                    let done =
                        difference_weight_mask(preds, w, h, stride, false, bit_depth, &mut mask);
                    (done, mask)
                });
                assert_eq!(difference.1, [9; 4]);
                if stride == 0 {
                    assert_eq!(difference.0, Some(()));
                }
            }
        }
    });
}

#[test]
fn eight_bit_filters_halve_without_loss() {
    assert!(
        SUBPEL_FILTERS
            .iter()
            .flatten()
            .flatten()
            .all(|tap| tap % 2 == 0)
    );
}

fn cdef<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (w, h) = random.pick(&[(8, 8), (4, 4), (4, 8), (8, 4), (2, 6)]);
    let around = |random: &mut Random| random.pick(&[0, 1, 2, 3, 9]) as usize;
    let (x, y) = (around(random), around(random));
    let (width, height) = (x + w + around(random), y + h + around(random));
    let stride = width + around(random);
    // Samples close to each other, which the strengths let through, or any.
    let near = random.next() & 1 == 0;
    let middle = random.range(0, bit_depth.max());
    let reach = random.pick(&[3, 20, 80]) << (bit_depth.bits() - 8);
    let mut data = random.samples::<P>(stride * height, bit_depth);
    if near {
        for sample in &mut data {
            *sample = P::clip(middle + random.range(-reach, reach), bit_depth);
        }
    }
    let shift = bit_depth.bits() - 8;
    let strength = CdefStrength {
        pri: random.pick(&[0, 0, 1, 2, 5, 9, 14, 15]) << shift,
        sec: random.pick(&[0, 0, 1, 2, 4]) << shift,
        damping: random.range(2, 6) + i64::from(shift),
        dir: random.range(0, 7) as usize,
    };
    let to_y = around(random);
    let context =
        format!("cdef {w}x{h} at {x},{y} to {to_y} of {width}x{height} {bit_depth:?} {strength:?}");
    same(&context, || {
        let mut to = vec![P::default(); stride * (to_y + h)];
        let src = Plane::new(&data, stride, width, height).unwrap();
        let mut dst = PlaneMut::new(&mut to, stride, width, to_y + h).unwrap();
        cdef_filter(src, &mut dst, x, y, to_y, w, h, strength, bit_depth).unwrap();
        to
    });
    if (w, h) == (8, 8) {
        same(&format!("direction {bit_depth:?}"), || {
            let src = Plane::new(&data, stride, width, height).unwrap();
            cdef_direction(src, x, y, bit_depth).unwrap()
        });
    }
}

#[test]
fn cdef_equals_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..20000 {
            cdef::<u8>(random, BitDepth::Eight);
            cdef::<u16>(random, BitDepth::Ten);
            cdef::<u16>(random, BitDepth::Twelve);
        }
    });
}

/// Coefficients in some, all or one of the first rows and columns, up to
/// beyond the ends of their range: most blocks leave the ranges section
/// 7.13.2 requires of a conforming stream, and must give the same as well.
fn coefficients(random: &mut Random, (w, h): (usize, usize), bit_depth: BitDepth) -> Vec<i32> {
    let largest = 1i64 << random.range(1, 9 + i64::from(bit_depth.bits()));
    let (columns, rows) = (random.range(1, w as i64), random.range(1, h as i64));
    let sparse = random.pick(&[0, 1, 7, 60]);
    let extremes = random.range(0, 3) == 0;
    let mut out = vec![0; w * h];
    for (i, c) in out.iter_mut().enumerate() {
        let (x, y) = ((i % w) as i64, (i / w) as i64);
        if x < columns && y < rows && random.range(0, sparse) == 0 {
            *c = if extremes {
                random.pick(&[-largest, largest - 1])
            } else {
                random.range(-largest, largest - 1)
            } as i32;
        }
    }
    out
}

fn transform<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (size, ty, w, h) = loop {
        let size = TxSize::from_value(random.range(0, 18) as usize).unwrap();
        let ty = TxType::from_value(random.range(0, 15) as usize).unwrap();
        let (w, h) = size.log2();
        let mut plane = [P::default(); 64 * 64];
        let mut plane = PlaneMut::new(&mut plane, 64, 64, 64).unwrap();
        if inverse_transform_add(&mut plane, 0, 0, size, ty, false, &[0; 1024], bit_depth).is_some()
        {
            break (size, ty, 1usize << w, 1usize << h);
        }
    };
    let dequant = coefficients(random, (w.min(32), h.min(32)), bit_depth);
    let (x, y) = (random.range(0, 20) as usize, random.range(0, 2) as usize);
    let stride = x + w + random.range(0, 20) as usize;
    let before = random.samples::<P>(stride * (y + h), bit_depth);
    same(
        &format!("{size:?} {ty:?} {bit_depth:?} {dequant:?}"),
        || {
            let mut data = before.clone();
            let mut plane = PlaneMut::new(&mut data, stride, stride, y + h).unwrap();
            inverse_transform_add(&mut plane, x, y, size, ty, false, &dequant, bit_depth).unwrap();
            data
        },
    );
}

#[test]
fn inverse_transforms_equal_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..30000 {
            transform::<u8>(random, BitDepth::Eight);
            transform::<u16>(random, BitDepth::Eight);
            transform::<u16>(random, BitDepth::Ten);
            transform::<u16>(random, BitDepth::Twelve);
        }
    });
}

fn deblock<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let size = random.pick(&[FilterSize::Four, FilterSize::Eight, FilterSize::Sixteen]);
    let pass = random.pick(&[Pass::Vertical, Pass::Horizontal]);
    let chroma = random.next() & 1 == 0;
    let lines = match random.range(0, 7) {
        0 => random.range(0, 44),
        _ => 4 * random.range(1, 11),
    } as usize;
    let across = random.range(7, 9) as usize;
    let along = random.range(0, 3) as usize;
    let (long, wide) = (
        along + lines + random.range(0, 3) as usize,
        across + random.range(7, 9) as usize,
    );
    let (x, y, width, height) = match pass {
        Pass::Vertical => (across, along, wide, long),
        Pass::Horizontal => (along, across, long, wide),
    };
    let stride = width + random.range(0, 3) as usize;
    let mut data = random.samples::<P>(stride * height, bit_depth);
    // Samples close to each other, on which the wide filters run, a step at
    // the edge, or any.
    let shift = bit_depth.bits() - 8;
    let step = random.pick(&[0, 0, 2, 9, 40]) << shift;
    if random.range(0, 7) != 0 {
        let (middle, reach) = (
            random.range(0, bit_depth.max()),
            random.pick(&[0, 1, 1, 2, 6]) << shift,
        );
        for (i, sample) in data.iter_mut().enumerate() {
            let past = match pass {
                Pass::Vertical => i % stride >= x,
                Pass::Horizontal => i / stride >= y,
            };
            let near = middle + random.range(-reach, reach) / 2;
            *sample = P::clip(near + if past { step } else { 0 }, bit_depth);
        }
    }
    let any = |random: &mut Random| random.range(0, 255) as u8;
    let strength = Strength {
        limit: random.pick(&[1, 5, 20, 63, 255]),
        blimit: any(random),
        thresh: random.pick(&[0, 1, 3, 255]),
    };
    let context =
        format!("{lines} lines {size:?} {pass:?} chroma {chroma} {strength:?} {bit_depth:?}");
    same(&context, || {
        let mut data = data.clone();
        let mut plane = PlaneMut::new(&mut data, stride, width, height).unwrap();
        loop_filter_edge(
            &mut plane, x, y, pass, lines, size, chroma, strength, bit_depth,
        )
        .unwrap();
        data
    });
}

#[test]
fn deblocking_equals_the_scalar_kernel() {
    with_avx2(|random| {
        for _ in 0..100_000 {
            deblock::<u8>(random, BitDepth::Eight);
            deblock::<u16>(random, BitDepth::Ten);
            deblock::<u16>(random, BitDepth::Twelve);
        }
    });
}

fn restoration<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let small = |random: &mut Random| random.pick(&[0, 1, 2, 3, 5, 20]) as usize;
    let (w, h) = (
        random.pick(&[0, 1, 2, 7, 8, 15, 16, 17, 40, 64, 64, 100, 256]),
        random.pick(&[0, 1, 2, 4, 4, 7, 32, 64]),
    );
    let block = RestorationBlock {
        x: small(random),
        y: small(random),
        w,
        h,
        to_y: small(random),
    };
    let (width, height) = (
        (block.x + w + small(random)).max(1),
        (block.y.max(block.to_y) + h + small(random)).max(1),
    );
    let stride = width + small(random);
    // Samples close to each other, a flat area, or any.
    let spread = random.pick(&[0, 2, 12, 60]) << (bit_depth.bits() - 8);
    let near = random.range(0, 2) != 0;
    let middle = random.range(0, bit_depth.max());
    let mut samples = || {
        let mut data = random.samples::<P>(stride * height, bit_depth);
        if near {
            for sample in &mut data {
                *sample = P::clip(middle + random.range(-spread, spread), bit_depth);
            }
        }
        data
    };
    let (curr, cdef) = (samples(), samples());
    // No stream has a block outside its stripe or past the plane's end.
    let past =
        |random: &mut Random, side: usize| (random.pick(&[0, 0, 0, 1, 9]) as usize).min(side - 1);
    let stripe_start_y = block.y as isize - random.pick(&[-2, 0, 1, 2, 3, 8, 60]);
    let source = Source {
        curr: Plane::new(&curr, stride, width, height).unwrap(),
        cdef: Plane::new(&cdef, stride, width, height).unwrap(),
        plane_end_x: width - 1 - past(random, width),
        plane_end_y: height - 1 - past(random, height),
        stripe_start_y,
        stripe_end_y: (block.y + h) as isize - 1 + random.pick(&[-2, 0, 1, 2, 3, 30]),
    };
    let read_inside =
        stripe_start_y <= source.plane_end_y as isize + 2 && source.stripe_end_y >= -2;
    let ends = (source.plane_end_x, source.plane_end_y, source.stripe_end_y);
    let context = format!("{block:?} to {ends:?} from {stripe_start_y} {bit_depth:?}");
    let restored = |f: &dyn Fn(&mut PlaneMut<'_, P>) -> Option<()>| {
        let mut data = vec![P::default(); stride * height];
        let done = f(&mut PlaneMut::new(&mut data, stride, width, height).unwrap());
        assert_eq!(done.is_some(), read_inside, "{context}");
        data
    };
    let coeffs = [(); 2].map(|()| {
        random.pick(&[
            [10, 8, 46],
            [-5, -23, -17],
            [10, -23, 46],
            [3, -7, 15],
            [0, 0, 0],
        ])
    });
    same(&format!("wiener {coeffs:?} {context}"), || {
        restored(&|to| wiener_filter(&source, to, block, coeffs, bit_depth))
    });
    let params = random.pick(&[
        [2, 12, 1, 4],
        [2, 29, 1, 11],
        [2, 68, 1, 15],
        [0, 0, 1, 5],
        [2, 75, 0, 0],
        [1, 1, 2, 255],
    ]);
    let xqd = [random.range(-96, 31) as i32, random.range(-32, 95) as i32];
    same(&format!("self guided {params:?} {xqd:?} {context}"), || {
        restored(&|to| self_guided_filter(&source, to, block, params, xqd, bit_depth))
    });
}

#[test]
fn loop_restoration_equals_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..1500 {
            restoration::<u8>(random, BitDepth::Eight);
            restoration::<u16>(random, BitDepth::Ten);
            restoration::<u16>(random, BitDepth::Twelve);
        }
    });
}

fn intra<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (log2w, log2h) = (random.range(2, 6) as u32, random.range(2, 6) as u32);
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let coin = |random: &mut Random| random.next() & 1 == 0;
    let (have_left, have_above) = (random.range(0, 5) != 0, random.range(0, 5) != 0);
    let (x, y) = (
        usize::from(have_left) + random.range(0, 5) as usize,
        usize::from(have_above) + random.range(0, 5) as usize,
    );
    let (width, height) = (
        x + w + random.range(0, 70) as usize,
        y + h + random.range(0, 70) as usize,
    );
    let stride = width + random.range(0, 3) as usize;
    let mode = match random.range(0, 11) {
        0 => IntraMode::Dc,
        1 => IntraMode::Smooth,
        2 => IntraMode::SmoothV,
        3 => IntraMode::SmoothH,
        4 => IntraMode::Paeth,
        5 => IntraMode::Filter(random.range(0, 4) as u8),
        6 => IntraMode::Directional(random.pick(&[90, 180])),
        // Any angle, and those a stream can have.
        7 => IntraMode::Directional(random.range(36, 212) as i32),
        _ => IntraMode::Directional(3 * random.range(12, 70) as i32),
    };
    let intra = Intra {
        x,
        y,
        log2w,
        log2h,
        have_left,
        have_above,
        have_above_right: coin(random),
        have_below_left: coin(random),
        max_x: random.range(x as i64, width as i64 - 1) as usize,
        max_y: random.range(y as i64, height as i64 - 1) as usize,
        mode,
        edge_filter: random.pick(&[None, Some(false), Some(true)]),
    };
    let before = random.samples::<P>(stride * height, bit_depth);
    same(&format!("{intra:?} {bit_depth:?}"), || {
        let mut data = before.clone();
        let mut plane = PlaneMut::new(&mut data, stride, width, height).unwrap();
        predict_intra(&mut plane, &intra, bit_depth).unwrap();
        data
    });
}

#[test]
fn intra_prediction_equals_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..40000 {
            intra::<u8>(random, BitDepth::Eight);
            intra::<u16>(random, BitDepth::Ten);
            intra::<u16>(random, BitDepth::Twelve);
        }
    });
}

fn cfl<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (log2w, log2h) = (random.range(2, 5) as u32, random.range(2, 5) as u32);
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let (x, y) = (random.range(0, 9) as usize, random.range(0, 9) as usize);
    let (sub_x, sub_y) = random.pick(&[(false, false), (true, false), (true, true)]);
    let (step_x, step_y) = (1usize << u8::from(sub_x), 1usize << u8::from(sub_y));
    let (width, height) = ((x + w) * step_x + 3, (y + h) * step_y + 3);
    let cfl = Cfl {
        x,
        y,
        log2w,
        log2h,
        sub_x,
        sub_y,
        max_luma_w: random.range(step_x as i64, width as i64) as usize,
        max_luma_h: random.range(step_y as i64, height as i64) as usize,
        alpha: random.range(-16, 16) as i32,
    };
    let luma = random.samples::<P>(width * height, bit_depth);
    let before = random.samples::<P>((x + w + 2) * (y + h), bit_depth);
    same(&format!("{cfl:?} {bit_depth:?}"), || {
        let mut data = before.clone();
        let luma = Plane::new(&luma, width, width, height).unwrap();
        let mut chroma = PlaneMut::new(&mut data, x + w + 2, x + w, y + h).unwrap();
        predict_cfl(&mut chroma, &luma, &cfl, bit_depth).unwrap();
        data
    });
}

#[test]
fn chroma_from_luma_equals_the_scalar_kernel() {
    with_avx2(|random| {
        for _ in 0..20000 {
            cfl::<u8>(random, BitDepth::Eight);
            cfl::<u16>(random, BitDepth::Ten);
            cfl::<u16>(random, BitDepth::Twelve);
        }
    });
}

/// Up to `most` scaling points in increasing order.
fn points<const N: usize>(random: &mut Random, most: usize) -> (u8, [u8; N], [u8; N]) {
    let count = random.range(0, most as i64) as usize;
    let (mut values, mut scalings) = ([0; N], [0; N]);
    let mut next = random.range(0, 40);
    for (value, scaling) in values.iter_mut().zip(&mut scalings).take(count) {
        *value = next as u8;
        *scaling = random.pick(&[0, 40, 96, 255, 255]);
        next += random
            .range(1, (255 - next) / 14 + 1)
            .min(255 - next)
            .max(1);
    }
    (count as u8, values, scalings)
}

fn grain<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let coin = |random: &mut Random| random.next() & 1 == 0;
    let (num_y_points, point_y_value, point_y_scaling) = points(random, 14);
    let (num_cb_points, point_cb_value, point_cb_scaling) = points(random, 10);
    let (num_cr_points, point_cr_value, point_cr_scaling) = points(random, 10);
    let grain = FilmGrain {
        apply_grain: true,
        grain_seed: random.next() as u16,
        num_y_points,
        point_y_value,
        point_y_scaling,
        chroma_scaling_from_luma: random.range(0, 3) == 0,
        num_cb_points,
        point_cb_value,
        point_cb_scaling,
        num_cr_points,
        point_cr_value,
        point_cr_scaling,
        grain_scaling_minus_8: random.range(0, 3) as u8,
        ar_coeff_lag: random.range(0, 3) as u8,
        ar_coeffs_y_plus_128: [(); 24].map(|()| random.range(100, 156) as u8),
        ar_coeffs_cb_plus_128: [(); 25].map(|()| random.range(100, 156) as u8),
        ar_coeffs_cr_plus_128: [(); 25].map(|()| random.range(100, 156) as u8),
        ar_coeff_shift_minus_6: random.range(0, 3) as u8,
        grain_scale_shift: random.range(0, 3) as u8,
        cb_mult: random.next() as u8,
        cb_luma_mult: random.next() as u8,
        cb_offset: random.range(0, 511) as u16,
        cr_mult: random.next() as u8,
        cr_luma_mult: random.next() as u8,
        cr_offset: random.range(0, 511) as u16,
        overlap_flag: coin(random),
        clip_to_restricted_range: coin(random),
        ..FilmGrain::NONE
    };
    let (sub_x, sub_y) = random.pick(&[(false, false), (true, false), (true, true)]);
    let frame = GrainFrame {
        w: random.range(1, 90) as usize,
        h: random.range(1, 80) as usize,
        sub_x,
        sub_y,
        mono_chrome: random.range(0, 5) == 0,
        mc_identity: coin(random),
    };
    let sides = [(false, false), (sub_x, sub_y), (sub_x, sub_y)].map(|(x, y)| {
        let halved = |side: usize, sub: bool| (side + usize::from(sub)) >> u8::from(sub);
        (halved(frame.w, x), halved(frame.h, y))
    });
    let before = sides.map(|(w, h)| random.samples::<P>((w + 2) * h, bit_depth));
    same(&format!("{grain:?} {frame:?} {bit_depth:?}"), || {
        let mut data = before.clone();
        let mut sides = sides.iter();
        let mut planes = data.each_mut().map(|data| {
            let &(w, h) = sides.next().unwrap();
            PlaneMut::new(data, w + 2, w, h).unwrap()
        });
        film_grain(&grain, &mut planes, frame, bit_depth).unwrap();
        data
    });
}

#[test]
fn film_grain_equals_the_scalar_kernels() {
    with_avx2(|random| {
        for _ in 0..700 {
            grain::<u8>(random, BitDepth::Eight);
            grain::<u16>(random, BitDepth::Ten);
            grain::<u16>(random, BitDepth::Twelve);
        }
    });
}

/// Parameters whose shears are valid, of small and of the largest changes.
fn warp_params(random: &mut Random) -> [i64; 6] {
    loop {
        let most = random.pick(&[0, 40, 2000, 1 << 13, 1 << 14]);
        let mut near = |v: i64| v + random.range(-most, most);
        let [a, b, c, d] = [near(1 << 16), near(0), near(0), near(1 << 16)];
        let mut far = || random.range(-(1 << 21), 1 << 21);
        let params = [far(), far(), a, b, c, d];
        if setup_shear(&params).is_some() {
            return params;
        }
    }
}

fn warp<P: Pixel>(random: &mut Random, bit_depth: BitDepth) {
    let (width, height) = (random.range(1, 90) as usize, random.range(1, 90) as usize);
    let stride = width + random.range(0, 20) as usize;
    let data = random.samples::<P>(stride * height, bit_depth);
    let side = |random: &mut Random| match random.range(0, 3) {
        0 => random.range(8, 40) as usize,
        _ => random.pick(&[8, 16, 32]),
    };
    let block = WarpBlock {
        params: warp_params(random),
        x: random.range(0, 80) as usize,
        y: random.range(0, 80) as usize,
        w: side(random),
        h: side(random),
        sub_x: random.next() & 1 == 0,
        sub_y: random.next() & 1 == 0,
        last_x: width - 1 - random.range(0, 3).min(width as i64 - 1) as usize,
        last_y: height - 1 - random.range(0, 3).min(height as i64 - 1) as usize,
        compound: random.next() & 1 == 0,
    };
    let len = block.w * block.h + random.range(0, 3) as usize;
    same(&format!("{block:?} {bit_depth:?} {width} {height}"), || {
        let reference = Plane::new(&data, stride, width, height).unwrap();
        let mut pred = vec![i16::MIN; len];
        block_warp(&reference, &block, bit_depth, &mut pred).unwrap();
        pred
    });
}

#[test]
fn block_warp_equals_the_scalar_kernel() {
    with_avx2(|random| {
        for _ in 0..3000 {
            warp::<u8>(random, BitDepth::Eight);
            warp::<u16>(random, BitDepth::Ten);
            warp::<u16>(random, BitDepth::Twelve);
        }
    });
}
