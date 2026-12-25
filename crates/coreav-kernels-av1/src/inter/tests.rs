use super::*;
use crate::{Blend, Plane, difference_weight_mask, write_compound};

/// A 16x16 reference whose samples are `f(x, y)`.
fn reference_of<P: Pixel>(f: impl Fn(usize, usize) -> P) -> Vec<P> {
    (0..16 * 16).map(|i| f(i % 16, i / 16)).collect()
}

fn block(x: i64, y: i64, w: usize, h: usize, filter: InterpFilter) -> InterBlock {
    InterBlock {
        x,
        y,
        x_step: 1024,
        y_step: 1024,
        w,
        h,
        last_x: 15,
        last_y: 15,
        filter: [filter; 2],
        compound: false,
    }
}

fn predict<P: Pixel>(samples: &[P], b: &InterBlock, bit_depth: BitDepth) -> Option<Vec<i16>> {
    let reference = Plane::new(samples, 16, 16, 16).unwrap();
    let mut pred = vec![0; b.w * b.h];
    block_inter_prediction(&reference, b, bit_depth, &mut pred)?;
    Some(pred)
}

const FILTERS: [InterpFilter; 4] = [
    InterpFilter::EightTap,
    InterpFilter::EightTapSmooth,
    InterpFilter::EightTapSharp,
    InterpFilter::Bilinear,
];

#[test]
fn whole_sample_positions_copy_the_reference_at_every_depth_and_filter() {
    for (bit_depth, max) in [(BitDepth::Ten, 1023u16), (BitDepth::Twelve, 4095)] {
        let samples = reference_of(|x, y| ((x * 37 + y * 101) % (usize::from(max) + 1)) as u16);
        for filter in FILTERS {
            for (w, h) in [(2, 2), (4, 4), (8, 4), (4, 10), (8, 8)] {
                let pred =
                    predict(&samples, &block(3 << 10, 5 << 10, w, h, filter), bit_depth).unwrap();
                for i in 0..h {
                    for j in 0..w {
                        assert_eq!(pred[i * w + j], samples[(5 + i) * 16 + 3 + j] as i16);
                    }
                }
            }
        }
    }
}

#[test]
fn bilinear_fractions_weigh_the_two_neighbours() {
    let samples = reference_of(|x, y| (x * 13 + y * 7 + (x * y) % 5) as u8);
    for f in 0..16i64 {
        let horizontal = predict(
            &samples,
            &block((2 << 10) + (f << 6), 4 << 10, 8, 8, InterpFilter::Bilinear),
            BitDepth::Eight,
        )
        .unwrap();
        let vertical = predict(
            &samples,
            &block(2 << 10, (4 << 10) + (f << 6), 8, 8, InterpFilter::Bilinear),
            BitDepth::Eight,
        )
        .unwrap();
        for i in 0..8 {
            for j in 0..8 {
                let at = |x: usize, y: usize| i64::from(samples[y * 16 + x]);
                let h = (128 - 8 * f) * at(2 + j, 4 + i) + 8 * f * at(3 + j, 4 + i);
                assert_eq!(
                    i64::from(horizontal[i * 8 + j]),
                    round2(round2(h, 3), 4),
                    "f {f}"
                );
                let v = (128 - 8 * f) * at(2 + j, 4 + i) * 16 + 8 * f * at(2 + j, 5 + i) * 16;
                assert_eq!(i64::from(vertical[i * 8 + j]), round2(v, 11), "f {f}");
            }
        }
    }
}

#[test]
fn reads_beyond_the_last_sample_repeat_the_edge() {
    let samples = reference_of(|x, y| (x + 16 * y) as u8);
    let b = InterBlock {
        last_x: 9,
        last_y: 6,
        ..block(-(3 << 10), 4 << 10, 16, 8, InterpFilter::EightTap)
    };
    let pred = predict(&samples, &b, BitDepth::Eight).unwrap();
    for i in 0..8 {
        for j in 0..16 {
            let (x, y) = ((j as i64 - 3).clamp(0, 9) as usize, (4 + i).min(6));
            assert_eq!(pred[i * 16 + j], i16::from(samples[y * 16 + x]));
        }
    }
}

#[test]
fn steps_other_than_one_sample_move_through_the_reference() {
    let samples = reference_of(|x, y| (x * 3 + y * 40) as u8);
    let b = InterBlock {
        x_step: 2048,
        y_step: 512,
        ..block(1 << 10, 2 << 10, 4, 4, InterpFilter::Bilinear)
    };
    let pred = predict(&samples, &b, BitDepth::Eight).unwrap();
    for i in 0..4 {
        for j in 0..4 {
            let (x, y) = (1 + 2 * j, 2 + i / 2);
            let below = i64::from(samples[(y + 1) * 16 + x]);
            let here = i64::from(samples[y * 16 + x]);
            let expected = if i % 2 == 0 {
                here
            } else {
                (here + below + 1) >> 1
            };
            assert_eq!(i64::from(pred[i * 4 + j]), expected);
        }
    }
}

#[test]
fn out_of_range_inputs_are_refused() {
    let samples = reference_of(|_, _| 0u8);
    let good = block(0, 0, 4, 4, InterpFilter::EightTap);
    assert!(predict(&samples, &good, BitDepth::Eight).is_some());
    for bad in [
        InterBlock { w: 0, ..good },
        InterBlock { h: 129, ..good },
        InterBlock { x_step: 0, ..good },
        InterBlock {
            y_step: 2049,
            ..good
        },
        InterBlock { last_x: 16, ..good },
        InterBlock {
            last_y: usize::MAX,
            ..good
        },
    ] {
        assert!(
            predict(&samples, &bad, BitDepth::Eight).is_none(),
            "{bad:?}"
        );
    }
    let reference = Plane::new(&samples, 16, 16, 16).unwrap();
    assert!(block_inter_prediction(&reference, &good, BitDepth::Eight, &mut [0; 15]).is_none());
}

#[test]
fn write_prediction_clips_and_stays_inside_the_plane() {
    let mut samples = vec![0u16; 8 * 8];
    let mut plane = PlaneMut::new(&mut samples, 8, 8, 8).unwrap();
    let pred = [-5, 0, 1023, 1024, 7, 4095, 4096, 9];
    assert!(write_prediction(&mut plane, 6, 7, 3, 1, &pred, 4, BitDepth::Ten).is_none());
    assert!(write_prediction(&mut plane, 0, 0, 5, 1, &pred, 4, BitDepth::Ten).is_none());
    assert!(write_prediction(&mut plane, 0, 0, 4, 3, &pred, 4, BitDepth::Ten).is_none());
    write_prediction(&mut plane, 2, 3, 3, 2, &pred, 4, BitDepth::Ten).unwrap();
    assert_eq!(samples[3 * 8 + 2..3 * 8 + 5], [0, 0, 1023]);
    assert_eq!(samples[4 * 8 + 2..4 * 8 + 5], [7, 1023, 1023]);
    assert_eq!(samples.iter().filter(|&&s| s != 0).count(), 4);
}

#[test]
fn a_stride_whose_rows_overflow_writes_nothing() {
    let mut samples = vec![0u8; 4 * 4];
    let mut plane = PlaneMut::new(&mut samples, 4, 4, 4).unwrap();
    assert!(write_prediction(&mut plane, 0, 0, 1, 2, &[9], usize::MAX, BitDepth::Eight).is_none());
    assert!(samples.iter().all(|&s| s == 0));
}

/// The compound prediction furthest above and below what 16 bits hold:
/// samples of 0 and of the largest value, placed by the signs of the taps.
#[test]
fn the_widest_compound_predictions_are_held_and_blended_exactly() {
    for (bit_depth, widest) in [
        (BitDepth::Eight, [-5132i64, 9212]),
        (BitDepth::Ten, [-20588, 36956]),
        (BitDepth::Twelve, [-20602, 36983]),
    ] {
        let taps = SUBPEL_FILTERS[2][8];
        let held = [false, true].map(|above| {
            let samples = reference_of(|x, y| {
                let positive = |k: usize| taps.get(k).is_some_and(|&t| t > 0);
                if (positive(x) == positive(y)) == above {
                    bit_depth.max() as u16
                } else {
                    0
                }
            });
            let middle = 3 << 10 | 8 << 6;
            let b = InterBlock {
                compound: true,
                ..block(middle, middle, 8, 8, InterpFilter::EightTapSharp)
            };
            predict(&samples, &b, bit_depth).unwrap()
        });
        let first = [&held[0][..], &held[1][..]].map(|p| i64::from(p[0]) + COMPOUND_BIAS);
        assert_eq!(first, widest, "{bit_depth:?}");
        let blended = |a: usize, b: usize, blend: Blend<'_>| {
            let mut samples = [9u16; 64];
            let mut plane = PlaneMut::new(&mut samples, 8, 8, 8).unwrap();
            let preds = [&held[a][..], &held[b][..]];
            write_compound(&mut plane, 0, 0, 8, 8, preds, 8, blend, bit_depth).unwrap();
            i64::from(samples[0])
        };
        let post = 14 - inter_rounds(bit_depth, true).0 - 7;
        for blend in [Blend::Average, Blend::Distance { fwd: 13, bck: 3 }] {
            assert_eq!(blended(1, 1, blend), bit_depth.max(), "{bit_depth:?}");
            assert_eq!(blended(0, 0, blend), 0, "{bit_depth:?}");
            let (a, b, shift) = match blend {
                Blend::Distance { fwd, bck } => (fwd, bck, 4),
                _ => (1, 1, 1),
            };
            let sum = round2(a * widest[0] + b * widest[1], post + shift);
            let sum = sum.clamp(0, bit_depth.max());
            assert_eq!(blended(0, 1, blend), sum, "{bit_depth:?} {blend:?}");
        }
        let mut mask = [0; 64];
        let preds = [&held[0][..], &held[1][..]];
        difference_weight_mask(preds, 8, 8, 8, false, bit_depth, &mut mask).unwrap();
        assert_eq!(mask[0], 64, "{bit_depth:?}");
    }
}
