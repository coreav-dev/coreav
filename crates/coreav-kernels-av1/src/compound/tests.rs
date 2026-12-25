use super::*;
use crate::{InterBlock, InterpFilter, Plane, block_inter_prediction};

type MasterMask = [[[u8; 64]; 64]; 6];

/// `MasterMask` and `WedgeMasks` built as `initialise_wedge_mask_table( )`
/// (section 7.11.3.11) builds them, for one block size.
#[allow(clippy::needless_range_loop)]
fn spec_wedge_masks(w: usize, h: usize) -> (MasterMask, Vec<[Vec<u8>; 2]>) {
    let n = MASK_MASTER_SIZE;
    let mut master = [[[0u8; 64]; 64]; 6];
    for j in 0..n {
        let mut shift = (n / 4) as i64;
        for i in (0..n).step_by(2) {
            master[WEDGE_OBLIQUE63][i][j] =
                WEDGE_MASTER_OBLIQUE_EVEN[(j as i64 - shift).clamp(0, n as i64 - 1) as usize];
            shift -= 1;
            master[WEDGE_OBLIQUE63][i + 1][j] =
                WEDGE_MASTER_OBLIQUE_ODD[(j as i64 - shift).clamp(0, n as i64 - 1) as usize];
            master[WEDGE_VERTICAL][i][j] = WEDGE_MASTER_VERTICAL[j];
            master[WEDGE_VERTICAL][i + 1][j] = WEDGE_MASTER_VERTICAL[j];
        }
    }
    for i in 0..n {
        for j in 0..n {
            let msk = master[WEDGE_OBLIQUE63][i][j];
            master[WEDGE_OBLIQUE27][j][i] = msk;
            master[WEDGE_OBLIQUE117][i][n - 1 - j] = 64 - msk;
            master[WEDGE_OBLIQUE153][n - 1 - j][i] = 64 - msk;
            master[WEDGE_HORIZONTAL][j][i] = master[WEDGE_VERTICAL][i][j];
        }
    }
    let shape = if h > w {
        0
    } else if h < w {
        1
    } else {
        2
    };
    let mut masks = Vec::new();
    for wedge in 0..16 {
        let [dir, xo, yo] = WEDGE_CODEBOOK[shape][wedge];
        let dir = usize::from(dir);
        let xoff = n / 2 - ((usize::from(xo) * w) >> 3);
        let yoff = n / 2 - ((usize::from(yo) * h) >> 3);
        let mut sum = 0usize;
        for i in 0..w {
            sum += usize::from(master[dir][yoff][xoff + i]);
        }
        for i in 1..h {
            sum += usize::from(master[dir][yoff + i][xoff]);
        }
        let avg = (sum + (w + h - 1) / 2) / (w + h - 1);
        let flip_sign = usize::from(avg < 32);
        let mut signs = [vec![0u8; w * h], vec![0u8; w * h]];
        for i in 0..h {
            for j in 0..w {
                let m = master[dir][yoff + i][xoff + j];
                signs[flip_sign][i * w + j] = m;
                signs[1 - flip_sign][i * w + j] = 64 - m;
            }
        }
        masks.push(signs);
    }
    (master, masks)
}

const WEDGE_SIZES: [(usize, usize); 9] = [
    (8, 8),
    (8, 16),
    (16, 8),
    (16, 16),
    (16, 32),
    (32, 16),
    (32, 32),
    (8, 32),
    (32, 8),
];

#[test]
fn wedge_masks_are_those_the_specification_builds() {
    for (w, h) in WEDGE_SIZES {
        let (master, masks) = spec_wedge_masks(w, h);
        for (dir, rows) in master.iter().enumerate() {
            for (i, row) in rows.iter().enumerate() {
                for (j, &m) in row.iter().enumerate() {
                    assert_eq!(master_mask(dir, i, j), m, "dir {dir} ({i}, {j})");
                }
            }
        }
        for (wedge, signs) in masks.iter().enumerate() {
            for (sign, want) in signs.iter().enumerate() {
                let mut mask = vec![0; w * h];
                wedge_mask(w, h, wedge, sign, &mut mask).unwrap();
                assert_eq!(&mask, want, "{w}x{h} wedge {wedge} sign {sign}");
            }
        }
    }
}

#[test]
fn wedge_masks_need_a_size_with_wedges() {
    let mut mask = vec![7u8; 64 * 64];
    for (w, h) in [(4, 4), (8, 4), (64, 64), (16, 64), (4, 16), (32, 64)] {
        assert_eq!(wedge_mask(w, h, 0, 0, &mut mask), None, "{w}x{h}");
    }
    assert_eq!(wedge_mask(8, 8, 16, 0, &mut mask), None);
    assert_eq!(wedge_mask(8, 8, 0, 2, &mut mask), None);
    assert_eq!(wedge_mask(16, 16, 0, 0, &mut mask[..255]), None);
    assert!(mask.iter().all(|&m| m == 7));
}

/// The distance weights process (section 7.11.3.15) as the specification
/// writes it.
fn spec_distance_weights(dist: [u32; 2]) -> (i64, i64) {
    let clip = |d: u32| d.min(MAX_FRAME_DISTANCE as u32) as usize;
    let (d0, d1) = (clip(dist[1]), clip(dist[0]));
    let order = usize::from(d0 <= d1);
    if d0 == 0 || d1 == 0 {
        return (
            i64::from(QUANT_DIST_LOOKUP[3][order]),
            i64::from(QUANT_DIST_LOOKUP[3][1 - order]),
        );
    }
    let mut i = 0;
    while i < 3 {
        let c0 = usize::from(QUANT_DIST_WEIGHT[i][order]);
        let c1 = usize::from(QUANT_DIST_WEIGHT[i][1 - order]);
        if (order == 1 && d0 * c0 > d1 * c1) || (order == 0 && d0 * c0 < d1 * c1) {
            break;
        }
        i += 1;
    }
    (
        i64::from(QUANT_DIST_LOOKUP[i][order]),
        i64::from(QUANT_DIST_LOOKUP[i][1 - order]),
    )
}

#[test]
fn distance_weights_follow_the_specification() {
    for a in 0..40 {
        for b in 0..40 {
            let (fwd, bck) = distance_weights(a, b);
            assert_eq!((fwd, bck), spec_distance_weights([a, b]), "{a} {b}");
            assert_eq!(fwd + bck, 16);
        }
    }
    assert_eq!(distance_weights(1, 1), (7, 9));
    assert_eq!(distance_weights(0, 5), (13, 3));
    assert_eq!(distance_weights(2, 1), (5, 11));
    assert_eq!(distance_weights(1, 8), (13, 3));
}

/// The compound prediction of a reference whose samples are all `v`.
fn flat_prediction(v: u16, bit_depth: BitDepth, compound: bool) -> Vec<i16> {
    let samples = vec![v; 16 * 16];
    let reference = Plane::new(&samples, 16, 16, 16).unwrap();
    let block = InterBlock {
        x: 3 << 10 | 300,
        y: 2 << 10 | 700,
        x_step: 1024,
        y_step: 1024,
        w: 8,
        h: 8,
        last_x: 15,
        last_y: 15,
        filter: [InterpFilter::EightTapSharp; 2],
        compound,
    };
    let mut pred = vec![0; 64];
    block_inter_prediction(&reference, &block, bit_depth, &mut pred).unwrap();
    pred
}

#[test]
fn every_blend_of_two_equal_predictions_of_a_flat_reference_is_the_reference() {
    for (bit_depth, v) in [
        (BitDepth::Eight, 201u16),
        (BitDepth::Ten, 777),
        (BitDepth::Twelve, 4000),
    ] {
        let pred = flat_prediction(v, bit_depth, true);
        assert!(
            pred.iter().all(|&p| i64::from(p) + COMPOUND_BIAS
                == i64::from(v) << inter_post_round(bit_depth, true))
        );
        let weights = [17u8; 64];
        let mask = Mask {
            weights: &weights,
            stride: 8,
            sub_x: false,
            sub_y: false,
        };
        for blend in [
            Blend::Average,
            Blend::Distance { fwd: 11, bck: 5 },
            Blend::Mask(&mask),
        ] {
            let mut out = vec![0u16; 64];
            let mut plane = PlaneMut::new(&mut out, 8, 8, 8).unwrap();
            write_compound(&mut plane, 0, 0, 8, 8, [&pred, &pred], 8, blend, bit_depth).unwrap();
            assert!(out.iter().all(|&s| s == v), "{bit_depth:?} {blend:?}");
        }
        let single = flat_prediction(v, bit_depth, false);
        assert!(single.iter().all(|&p| i64::from(p) == i64::from(v)));
    }
}

#[test]
fn the_compound_blends_weigh_the_predictions_as_the_specification_does() {
    let bit_depth = BitDepth::Ten;
    let post = inter_post_round(bit_depth, true);
    assert_eq!(
        (
            post,
            inter_post_round(BitDepth::Twelve, true),
            inter_post_round(bit_depth, false)
        ),
        (4, 2, 0)
    );
    let p0: Vec<i16> = (0..16).map(|i| (i * 1000) % 16000).collect();
    let p1: Vec<i16> = (0..16).map(|i| 16000 - i * 700).collect();
    let held = |p: &[i16]| -> Vec<i16> { p.iter().map(|v| v - COMPOUND_BIAS as i16).collect() };
    let weights: Vec<u8> = (0..16).map(|i| (i * 4) as u8).collect();
    type Weigh = fn(i64, i64, i64) -> i64;
    let cases: [(Blend<'_>, Weigh); 3] = [
        (Blend::Average, |a, b, _| (a + b + 16) >> 5),
        (Blend::Distance { fwd: 9, bck: 7 }, |a, b, _| {
            (9 * a + 7 * b + 128) >> 8
        }),
        (
            Blend::Mask(&Mask {
                weights: &[],
                stride: 4,
                sub_x: false,
                sub_y: false,
            }),
            |a, b, m| (m * a + (64 - m) * b + 512) >> 10,
        ),
    ];
    for (blend, f) in cases {
        let blend = match blend {
            Blend::Mask(_) => Blend::Mask(&Mask {
                weights: &weights,
                stride: 4,
                sub_x: false,
                sub_y: false,
            }),
            b => b,
        };
        let mut out = vec![0u16; 16];
        let mut plane = PlaneMut::new(&mut out, 4, 4, 4).unwrap();
        write_compound(
            &mut plane,
            0,
            0,
            4,
            4,
            [&held(&p0), &held(&p1)],
            4,
            blend,
            bit_depth,
        )
        .unwrap();
        for k in 0..16 {
            let want = f(i64::from(p0[k]), i64::from(p1[k]), i64::from(weights[k])).clamp(0, 1023);
            assert_eq!(i64::from(out[k]), want, "{blend:?} {k}");
        }
    }
}

#[test]
fn a_subsampled_plane_averages_the_luma_mask() {
    let weights: Vec<u8> = (0..16).map(|i| [0u8, 64, 32, 16][i % 4]).collect();
    let bias = COMPOUND_BIAS as i16;
    let p0 = vec![(64 << 4) - bias; 16];
    let p1 = vec![-bias; 16];
    for (sub_x, sub_y, want) in [(true, false, [32u8, 24]), (true, true, [32, 24])] {
        let mask = Mask {
            weights: &weights,
            stride: 4,
            sub_x,
            sub_y,
        };
        let mut out = vec![0u8; 4];
        let mut plane = PlaneMut::new(&mut out, 2, 2, 2).unwrap();
        write_compound(
            &mut plane,
            0,
            0,
            2,
            1,
            [&p0, &p1],
            4,
            Blend::Mask(&mask),
            BitDepth::Eight,
        )
        .unwrap();
        assert_eq!(out[..2], want, "{sub_x} {sub_y}");
    }
}

#[test]
fn the_difference_weight_mask_grows_with_the_difference() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten, BitDepth::Twelve] {
        let shift = bit_depth.bits() - 8 + inter_post_round(bit_depth, true);
        let p0 = vec![5000; 4];
        let p1 = [
            5000,
            5000 - (16 << shift),
            5000 - (400 << shift),
            5000 + (16 << shift),
        ];
        let mut mask = [0u8; 4];
        difference_weight_mask([&p0, &p1], 2, 2, 2, false, bit_depth, &mut mask).unwrap();
        assert_eq!(mask, [38, 39, 63, 39], "{bit_depth:?}");
        difference_weight_mask([&p0, &p1], 2, 2, 2, true, bit_depth, &mut mask).unwrap();
        assert_eq!(mask, [26, 25, 1, 25], "{bit_depth:?}");
    }
    let big = vec![i16::MAX; 4];
    let mut mask = [0u8; 4];
    difference_weight_mask(
        [&big, &[i16::MIN; 4]],
        2,
        2,
        2,
        false,
        BitDepth::Eight,
        &mut mask,
    )
    .unwrap();
    assert_eq!(mask, [64; 4]);
}

#[test]
fn the_inter_intra_masks_follow_the_mode() {
    let mut mask = vec![0u8; 32 * 8];
    inter_intra_mask(InterIntraMode::Dc, 32, 8, &mut mask).unwrap();
    assert!(mask.iter().all(|&m| m == 32));
    inter_intra_mask(InterIntraMode::V, 32, 8, &mut mask).unwrap();
    assert_eq!(
        (mask[0], mask[31], mask[32], mask[7 * 32]),
        (60, 60, II_WEIGHTS_1D[4], II_WEIGHTS_1D[28])
    );
    inter_intra_mask(InterIntraMode::H, 32, 8, &mut mask).unwrap();
    assert_eq!(
        (mask[0], mask[1], mask[31], mask[7 * 32 + 31]),
        (60, II_WEIGHTS_1D[4], II_WEIGHTS_1D[124], II_WEIGHTS_1D[124])
    );
    inter_intra_mask(InterIntraMode::Smooth, 32, 8, &mut mask).unwrap();
    assert_eq!(
        (mask[0], mask[31], mask[7 * 32 + 31], mask[7 * 32]),
        (60, 60, II_WEIGHTS_1D[28], 60)
    );
    assert_eq!(inter_intra_mask(InterIntraMode::V, 0, 8, &mut mask), None);
    assert_eq!(inter_intra_mask(InterIntraMode::V, 129, 1, &mut mask), None);
    assert_eq!(inter_intra_mask(InterIntraMode::V, 32, 16, &mut mask), None);
}

#[test]
fn inter_intra_blends_the_intra_samples_with_the_inter_prediction() {
    let weights = [64u8, 0, 32, 48];
    let mask = Mask {
        weights: &weights,
        stride: 2,
        sub_x: false,
        sub_y: false,
    };
    let mut out = vec![100u8, 100, 100, 100];
    let pred = [200, 300, 20, -5];
    let mut plane = PlaneMut::new(&mut out, 2, 2, 2).unwrap();
    write_inter_intra(&mut plane, 0, 0, 2, 2, &pred, 2, &mask, BitDepth::Eight).unwrap();
    assert_eq!(out, [100, 255, 60, 75]);
}

#[test]
fn blends_that_read_or_write_outside_their_inputs_write_nothing() {
    let pred = vec![100; 64];
    let weights = vec![32u8; 64];
    let mut out = vec![9u8; 64];
    let mut plane = PlaneMut::new(&mut out, 8, 8, 8).unwrap();
    let small = Mask {
        weights: &weights[..60],
        stride: 8,
        sub_x: false,
        sub_y: false,
    };
    let chroma = Mask {
        weights: &weights,
        stride: 8,
        sub_x: true,
        sub_y: true,
    };
    let e = BitDepth::Eight;
    assert_eq!(
        write_compound(&mut plane, 1, 0, 8, 8, [&pred, &pred], 8, Blend::Average, e),
        None
    );
    assert_eq!(
        write_compound(
            &mut plane,
            0,
            0,
            8,
            8,
            [&pred, &pred[..56]],
            8,
            Blend::Average,
            e
        ),
        None
    );
    assert_eq!(
        write_compound(
            &mut plane,
            0,
            0,
            8,
            8,
            [&pred, &pred],
            8,
            Blend::Mask(&small),
            e
        ),
        None
    );
    assert_eq!(
        write_compound(
            &mut plane,
            0,
            0,
            8,
            8,
            [&pred, &pred],
            8,
            Blend::Mask(&chroma),
            e
        ),
        None
    );
    assert_eq!(
        write_inter_intra(&mut plane, 0, 0, 8, 8, &pred, 8, &small, e),
        None
    );
    assert_eq!(
        write_inter_intra(&mut plane, 0, 0, 9, 1, &pred, 8, &chroma, e),
        None
    );
    let vertical = Mask {
        weights: &weights,
        stride: 8,
        sub_x: false,
        sub_y: true,
    };
    assert_eq!(
        write_compound(
            &mut plane,
            0,
            0,
            8,
            4,
            [&pred, &pred],
            8,
            Blend::Mask(&vertical),
            e
        ),
        None
    );
    assert_eq!(
        write_inter_intra(&mut plane, 0, 0, 8, 4, &pred, 8, &vertical, e),
        None
    );
    assert!(out.iter().all(|&s| s == 9));
}
