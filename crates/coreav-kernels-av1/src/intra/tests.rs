use super::*;
use crate::hash_samples;

const DEPTH: BitDepth = BitDepth::Eight;

/// A 64x64 plane whose samples are `f(x, y)`.
fn plane_of(f: impl Fn(usize, usize) -> u8) -> Vec<u8> {
    (0..64 * 64).map(|i| f(i % 64, i / 64)).collect()
}

fn intra(x: usize, y: usize, log2w: u32, log2h: u32, mode: IntraMode) -> Intra {
    Intra {
        x,
        y,
        log2w,
        log2h,
        have_left: x > 0,
        have_above: y > 0,
        have_above_right: false,
        have_below_left: false,
        max_x: 63,
        max_y: 63,
        mode,
        edge_filter: None,
    }
}

fn predict(samples: &mut [u8], p: &Intra) -> Option<()> {
    let mut plane = PlaneMut::new(samples, 64, 64, 64).unwrap();
    predict_intra(&mut plane, p, DEPTH)
}

fn block(samples: &[u8], x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
    (0..h)
        .flat_map(|i| samples[(y + i) * 64 + x..][..w].to_vec())
        .collect()
}

#[test]
fn dc_without_neighbours_is_the_middle_value() {
    let mut s = plane_of(|_, _| 7);
    predict(&mut s, &intra(0, 0, 3, 2, IntraMode::Dc)).unwrap();
    assert!(block(&s, 0, 0, 8, 4).iter().all(|&v| v == 128));
}

#[test]
fn dc_averages_the_neighbours_it_has() {
    let mut s = plane_of(|x, y| {
        if y == 7 {
            10
        } else if x == 7 {
            30
        } else {
            0
        }
    });
    predict(&mut s, &intra(8, 8, 2, 3, IntraMode::Dc)).unwrap();
    assert!(
        block(&s, 8, 8, 4, 8)
            .iter()
            .all(|&v| u32::from(v) == (4 * 10 + 8 * 30 + 6) / 12)
    );
}

#[test]
fn vertical_and_horizontal_copy_their_edge() {
    let mut s = plane_of(|x, y| (x + 3 * y) as u8);
    predict(&mut s, &intra(16, 16, 3, 3, IntraMode::Directional(90))).unwrap();
    for i in 0..8 {
        for j in 0..8 {
            assert_eq!(s[(16 + i) * 64 + 16 + j], (16 + j + 45) as u8);
        }
    }
    let mut s = plane_of(|x, y| (x + 3 * y) as u8);
    predict(&mut s, &intra(16, 16, 3, 3, IntraMode::Directional(180))).unwrap();
    for i in 0..8 {
        for j in 0..8 {
            assert_eq!(s[(16 + i) * 64 + 16 + j], (15 + 3 * (16 + i)) as u8);
        }
    }
}

#[test]
fn every_predictor_keeps_a_flat_neighbourhood_flat() {
    let mut modes = vec![
        IntraMode::Dc,
        IntraMode::Smooth,
        IntraMode::SmoothV,
        IntraMode::SmoothH,
        IntraMode::Paeth,
    ];
    modes.extend((0..5).map(IntraMode::Filter));
    modes.extend(
        [36, 45, 67, 87, 90, 93, 113, 135, 157, 180, 183, 203, 212].map(IntraMode::Directional),
    );
    for mode in modes {
        for (log2w, log2h) in [(2, 2), (2, 4), (3, 2), (4, 4), (5, 3), (6, 6)] {
            for edge_filter in [None, Some(false), Some(true)] {
                let mut s = plane_of(|_, _| 77);
                let mut p = intra(0, 0, log2w, log2h, mode);
                p.x = if log2w == 6 { 0 } else { 8 };
                p.y = if log2h == 6 { 0 } else { 8 };
                p.have_left = p.x > 0;
                p.have_above = p.y > 0;
                p.have_above_right = true;
                p.have_below_left = true;
                p.edge_filter = edge_filter;
                if matches!(mode, IntraMode::Filter(_)) && (log2w > 5 || log2h > 5) {
                    continue;
                }
                predict(&mut s, &p).unwrap();
                let (w, h) = (1 << log2w, 1 << log2h);
                let expected = if p.have_left || p.have_above { 77 } else { 128 };
                if p.have_left || p.have_above || mode == IntraMode::Dc {
                    assert!(
                        block(&s, p.x, p.y, w, h).iter().all(|&v| v == expected),
                        "{mode:?} {w}x{h} {edge_filter:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn paeth_picks_the_closest_edge() {
    let mut s = plane_of(|x, y| match (x, y) {
        (7, 7) => 50,
        (_, 7) => 100,
        (7, _) => 60,
        _ => 0,
    });
    predict(&mut s, &intra(8, 8, 2, 2, IntraMode::Paeth)).unwrap();
    assert!(block(&s, 8, 8, 4, 4).iter().all(|&v| v == 100));
}

#[test]
fn what_is_not_inside_or_not_defined_is_refused_unwritten() {
    let mut s = plane_of(|_, _| 5);
    let refused = [
        intra(62, 0, 2, 2, IntraMode::Dc),
        intra(0, 0, 7, 2, IntraMode::Dc),
        intra(0, 0, 1, 2, IntraMode::Dc),
        intra(8, 8, 2, 2, IntraMode::Directional(35)),
        intra(8, 8, 2, 2, IntraMode::Directional(213)),
        intra(8, 8, 2, 2, IntraMode::Directional(267)),
        intra(8, 8, 2, 2, IntraMode::Filter(5)),
        Intra {
            max_x: 64,
            ..intra(8, 8, 2, 2, IntraMode::Dc)
        },
        Intra {
            have_left: true,
            ..intra(0, 8, 2, 2, IntraMode::Dc)
        },
        Intra {
            have_above: true,
            ..intra(8, 0, 2, 2, IntraMode::Dc)
        },
        Intra {
            max_x: 7,
            ..intra(8, 8, 2, 2, IntraMode::Dc)
        },
    ];
    for p in refused {
        assert_eq!(predict(&mut s, &p), None, "{p:?}");
    }
    assert!(s.iter().all(|&v| v == 5));
}

#[test]
fn cfl_adds_the_scaled_luma_ac_to_the_dc() {
    let luma: Vec<u8> = (0..64 * 64)
        .map(|i| if (i % 64) % 2 == 0 { 100 } else { 120 })
        .collect();
    let luma = Plane::new(&luma, 64, 64, 64).unwrap();
    let mut chroma = vec![50u8; 32 * 32];
    let mut plane = PlaneMut::new(&mut chroma, 32, 32, 32).unwrap();
    let cfl = Cfl {
        x: 0,
        y: 0,
        log2w: 2,
        log2h: 2,
        sub_x: false,
        sub_y: false,
        max_luma_w: 64,
        max_luma_h: 64,
        alpha: 8,
    };
    predict_cfl(&mut plane, &luma, &cfl, DEPTH).unwrap();
    for (j, &c) in chroma.iter().take(4).enumerate() {
        let l = if j % 2 == 0 { -80 } else { 80 };
        assert_eq!(i64::from(c), 50 + round2_signed(8 * l, 6));
    }
    let mut plane = PlaneMut::new(&mut chroma, 32, 32, 32).unwrap();
    let flat = [
        Cfl { alpha: 17, ..cfl },
        Cfl {
            max_luma_w: 65,
            ..cfl
        },
        Cfl { x: 30, ..cfl },
        Cfl { log2w: 6, ..cfl },
    ];
    for c in flat {
        assert_eq!(predict_cfl(&mut plane, &luma, &c, DEPTH), None, "{c:?}");
    }
}

/// The hash is that of the kernels written from the specification's text,
/// one sample at a time.
#[test]
fn random_blocks_keep_their_known_samples() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut below = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 8) as usize % n
    };
    let mut hash = 0;
    for _ in 0..6000 {
        let bit_depth = [BitDepth::Eight, BitDepth::Ten, BitDepth::Twelve][below(3)];
        let (log2w, log2h) = (2 + below(5) as u32, 2 + below(5) as u32);
        let (have_left, have_above) = (below(6) != 0, below(6) != 0);
        let x = usize::from(have_left) + below(6);
        let y = usize::from(have_above) + below(6);
        let width = x + (1 << log2w) + below(70);
        let height = y + (1 << log2h) + below(70);
        let mode = match below(10) {
            0 => IntraMode::Dc,
            1 => IntraMode::Smooth,
            2 => IntraMode::SmoothV,
            3 => IntraMode::SmoothH,
            4 => IntraMode::Paeth,
            5 => IntraMode::Filter(below(5) as u8),
            _ => IntraMode::Directional(36 + below(177) as i32),
        };
        let block = Intra {
            x,
            y,
            log2w,
            log2h,
            have_left,
            have_above,
            have_above_right: below(2) == 0,
            have_below_left: below(2) == 0,
            max_x: x + below(width - x),
            max_y: y + below(height - y),
            mode,
            edge_filter: [None, Some(false), Some(true)][below(3)],
        };
        let max = bit_depth.max() as usize;
        let mut samples: Vec<u16> = (0..width * height).map(|_| below(max + 1) as u16).collect();
        let mut plane = PlaneMut::new(&mut samples, width, width, height).unwrap();
        predict_intra(&mut plane, &block, bit_depth).unwrap();
        hash = hash_samples(hash, &samples);
    }
    assert_eq!(hash, 0xb430_dc00_6028_38b2);
}
