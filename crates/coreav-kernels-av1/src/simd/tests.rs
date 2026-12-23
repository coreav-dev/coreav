//! Every AVX2 kernel against its scalar twin, on random inputs that reach
//! each size, filter, mask and edge.

use crate::tables::SUBPEL_FILTERS;
use crate::{
    BitDepth, Blend, CdefStrength, InterBlock, InterpFilter, Mask, Pixel, Plane, PlaneMut,
    block_inter_prediction, cdef_direction, cdef_filter, difference_weight_mask, overlap_blend,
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
) -> Vec<i32> {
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
        let mut pred = vec![i32::MIN; len];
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
            let along_y = around(last_y, h).flat_map(|y| [(inside, y), (3, y), (-2, y)]);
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
                    let mut pred = vec![i32::MIN; w * h];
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
    let context = format!("cdef {w}x{h} at {x},{y} of {width}x{height} {bit_depth:?} {strength:?}");
    same(&context, || {
        let mut to = vec![P::default(); data.len()];
        let src = Plane::new(&data, stride, width, height).unwrap();
        let mut dst = PlaneMut::new(&mut to, stride, width, height).unwrap();
        cdef_filter(src, &mut dst, x, y, w, h, strength, bit_depth).unwrap();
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
