use super::*;
use crate::tables::WARPED_FILTERS;

/// A small deterministic generator of test inputs.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }
}

fn spec_round2(x: i64, n: u32) -> i64 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

/// The block warp process (section 7.11.3.5) for one 8x8 section, as the
/// specification writes it, with its shears from [`setup_shear`].
#[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
fn spec_block_warp(
    reference: &[u16],
    stride: usize,
    b: &WarpBlock,
    i8: usize,
    j8: usize,
    bit_depth: BitDepth,
    pred: &mut [i16],
) {
    let p = b.params;
    let (sub_x, sub_y) = (u32::from(b.sub_x), u32::from(b.sub_y));
    let (round0, round1) = inter_rounds(bit_depth, b.compound);
    let bias = if b.compound { COMPOUND_BIAS } else { 0 };
    let src_x = ((b.x + j8 * 8 + 4) << sub_x) as i64;
    let src_y = ((b.y + i8 * 8 + 4) << sub_y) as i64;
    let dst_x = p[2] * src_x + p[3] * src_y + p[0];
    let dst_y = p[4] * src_x + p[5] * src_y + p[1];
    let s = setup_shear(&p).unwrap();
    let x4 = dst_x >> sub_x;
    let y4 = dst_y >> sub_y;
    let ix4 = x4 >> 16;
    let sx4 = x4 & ((1 << 16) - 1);
    let iy4 = y4 >> 16;
    let sy4 = y4 & ((1 << 16) - 1);
    let at = |r: i64, c: i64| {
        let r = r.clamp(0, b.last_y as i64) as usize;
        let c = c.clamp(0, b.last_x as i64) as usize;
        i64::from(reference[r * stride + c])
    };
    let mut intermediate = [[0i64; 8]; 15];
    for i1 in -7i64..8 {
        for i2 in -4i64..4 {
            let sx = sx4 + s.alpha * i2 + s.beta * i1;
            let offs = (spec_round2(sx, 10) + 64) as usize;
            let mut sum = 0;
            for i3 in 0..8 {
                sum += i64::from(WARPED_FILTERS[offs][i3]) * at(iy4 + i1, ix4 + i2 - 3 + i3 as i64);
            }
            intermediate[(i1 + 7) as usize][(i2 + 4) as usize] = spec_round2(sum, round0);
        }
    }
    let (w, h) = (b.w as i64, b.h as i64);
    for i1 in -4i64..4.min(h - i8 as i64 * 8 - 4) {
        for i2 in -4i64..4.min(w - j8 as i64 * 8 - 4) {
            let sy = sy4 + s.gamma * i2 + s.delta * i1;
            let offs = (spec_round2(sy, 10) + 64) as usize;
            let mut sum = 0;
            for i3 in 0..8 {
                sum += i64::from(WARPED_FILTERS[offs][i3])
                    * intermediate[(i1 + i3 as i64 + 4) as usize][(i2 + 4) as usize];
            }
            let row = (i8 as i64 * 8 + i1 + 4) as usize;
            let col = (j8 as i64 * 8 + i2 + 4) as usize;
            pred[row * b.w + col] = (spec_round2(sum, round1) - bias) as i16;
        }
    }
}

/// Random parameters of an affine transformation whose shears are valid.
fn valid_params(rng: &mut Lcg) -> [i64; 6] {
    loop {
        let p = [
            rng.range(-(1 << 20), 1 << 20),
            rng.range(-(1 << 20), 1 << 20),
            (1 << 16) + rng.range(-6000, 6000),
            rng.range(-6000, 6000),
            rng.range(-6000, 6000),
            (1 << 16) + rng.range(-6000, 6000),
        ];
        if setup_shear(&p).is_some() {
            return p;
        }
    }
}

#[test]
fn block_warp_is_the_specification_process_for_every_section() {
    let mut rng = Lcg(5);
    let (width, height) = (96usize, 80usize);
    for case in 0..300 {
        let bit_depth = [BitDepth::Ten, BitDepth::Twelve][case % 2];
        let max = (1i64 << bit_depth.bits()) - 1;
        let reference: Vec<u16> = (0..width * height)
            .map(|_| rng.range(0, max) as u16)
            .collect();
        let plane = Plane::new(&reference, width, width, height).unwrap();
        let sizes = [8, 16, 32, 64, 128];
        let b = WarpBlock {
            params: valid_params(&mut rng),
            x: rng.range(0, 100) as usize,
            y: rng.range(0, 100) as usize,
            w: sizes[rng.range(0, 4) as usize],
            h: sizes[rng.range(0, 4) as usize],
            sub_x: rng.range(0, 1) == 1,
            sub_y: rng.range(0, 1) == 1,
            last_x: rng.range(0, width as i64 - 1) as usize,
            last_y: rng.range(0, height as i64 - 1) as usize,
            compound: rng.range(0, 1) == 1,
        };
        let mut got = vec![0; b.w * b.h];
        block_warp(&plane, &b, bit_depth, &mut got).unwrap();
        let mut want = vec![0; b.w * b.h];
        for i8 in 0..=(b.h - 1) >> 3 {
            for j8 in 0..=(b.w - 1) >> 3 {
                spec_block_warp(&reference, width, &b, i8, j8, bit_depth, &mut want);
            }
        }
        assert_eq!(got, want, "case {case}: {b:?}");
    }
}

#[test]
fn a_flat_reference_warps_to_itself() {
    let mut rng = Lcg(9);
    let reference = vec![77u8; 64 * 64];
    let plane = Plane::new(&reference, 64, 64, 64).unwrap();
    for compound in [false, true] {
        let b = WarpBlock {
            params: valid_params(&mut rng),
            x: 8,
            y: 16,
            w: 16,
            h: 8,
            sub_x: false,
            sub_y: false,
            last_x: 63,
            last_y: 63,
            compound,
        };
        let mut pred = vec![0; 16 * 8];
        block_warp(&plane, &b, BitDepth::Eight, &mut pred).unwrap();
        let held = if compound {
            77 * 16 - COMPOUND_BIAS as i16
        } else {
            77
        };
        assert!(pred.iter().all(|&p| p == held), "{pred:?}");
    }
}

#[test]
fn block_warp_refuses_inputs_outside_its_range() {
    let reference = vec![1u8; 64 * 64];
    let plane = Plane::new(&reference, 64, 64, 64).unwrap();
    let b = WarpBlock {
        params: [0, 0, 1 << 16, 0, 0, 1 << 16],
        x: 0,
        y: 0,
        w: 8,
        h: 8,
        sub_x: false,
        sub_y: false,
        last_x: 63,
        last_y: 63,
        compound: false,
    };
    let mut pred = vec![-1; 64];
    for bad in [
        WarpBlock { w: 4, ..b },
        WarpBlock { h: 256, ..b },
        WarpBlock { last_x: 64, ..b },
        WarpBlock {
            params: [0, 0, 1 << 16, 1 << 15, 0, 1 << 16],
            ..b
        },
        WarpBlock {
            params: [0, 0, 0, 0, 0, 1 << 16],
            ..b
        },
    ] {
        assert_eq!(block_warp(&plane, &bad, BitDepth::Eight, &mut pred), None);
    }
    assert_eq!(
        block_warp(&plane, &b, BitDepth::Eight, &mut pred[..63]),
        None
    );
    assert!(pred.iter().all(|&p| p == -1));
}

/// The setup shear process (section 7.11.3.6) with the resolve divisor
/// process (section 7.11.3.7), as the specification writes them.
fn spec_setup_shear(p: &[i64; 6]) -> (bool, [i64; 4]) {
    let round2_signed = |x: i64, n: u32| {
        if x >= 0 {
            spec_round2(x, n)
        } else {
            -spec_round2(-x, n)
        }
    };
    let alpha0 = (p[2] - (1 << 16)).clamp(-32768, 32767);
    let beta0 = p[3].clamp(-32768, 32767);
    let d = p[2];
    let n = 63 - d.abs().leading_zeros();
    let e = d.abs() - (1 << n);
    let f = if n > 8 {
        spec_round2(e, n - 8)
    } else {
        e << (8 - n)
    };
    let div_shift = n + 14;
    let div_factor = if d < 0 {
        -i64::from(DIV_LUT[f as usize])
    } else {
        i64::from(DIV_LUT[f as usize])
    };
    let v = p[4] << 16;
    let gamma0 = round2_signed(v * div_factor, div_shift).clamp(-32768, 32767);
    let w = p[3] * p[4];
    let delta0 = (p[5] - round2_signed(w * div_factor, div_shift) - (1 << 16)).clamp(-32768, 32767);
    let r = |v: i64| round2_signed(v, 6) << 6;
    let s = [r(alpha0), r(beta0), r(gamma0), r(delta0)];
    let valid =
        4 * s[0].abs() + 7 * s[1].abs() < 1 << 16 && 4 * s[2].abs() + 4 * s[3].abs() < 1 << 16;
    (valid, s)
}

#[test]
fn setup_shear_is_the_specification_process() {
    let mut rng = Lcg(3);
    let mut valid = 0;
    for _ in 0..20000 {
        let p = [
            0,
            0,
            ((1 << 16) + rng.range(-12000, 12000)) * if rng.range(0, 7) == 0 { -1 } else { 1 },
            rng.range(-12000, 12000),
            rng.range(-12000, 12000),
            (1 << 16) + rng.range(-12000, 12000),
        ];
        let (ok, s) = spec_setup_shear(&p);
        let got = setup_shear(&p);
        assert_eq!(got.is_some(), ok, "{p:?}");
        if let Some(g) = got {
            valid += 1;
            assert_eq!([g.alpha, g.beta, g.gamma, g.delta], s, "{p:?}");
        }
    }
    assert!(valid > 1000, "{valid}");
}

/// The warp estimation process (section 7.11.3.8), as the specification
/// writes it.
#[allow(clippy::needless_range_loop)]
fn spec_warp_estimation(
    cand: &[[i32; 4]],
    mi_row: i64,
    mi_col: i64,
    w4: i64,
    h4: i64,
    mv: [i32; 2],
) -> Option<[i64; 6]> {
    let mut a = [[0i64; 2]; 2];
    let mut bx = [0i64; 2];
    let mut by = [0i64; 2];
    let mid_y = mi_row * 4 + h4 * 2 - 1;
    let mid_x = mi_col * 4 + w4 * 2 - 1;
    let suy = mid_y * 8;
    let sux = mid_x * 8;
    let duy = suy + i64::from(mv[0]);
    let dux = sux + i64::from(mv[1]);
    let ls = |a: i64, b: i64| ((a * b) >> 2) + (a + b);
    for c in cand {
        let sy = i64::from(c[0]) - suy;
        let sx = i64::from(c[1]) - sux;
        let dy = i64::from(c[2]) - duy;
        let dx = i64::from(c[3]) - dux;
        if (sx - dx).abs() < 256 && (sy - dy).abs() < 256 {
            a[0][0] += ls(sx, sx) + 8;
            a[0][1] += ls(sx, sy) + 4;
            a[1][1] += ls(sy, sy) + 8;
            bx[0] += ls(sx, dx) + 8;
            bx[1] += ls(sy, dx) + 4;
            by[0] += ls(sx, dy) + 4;
            by[1] += ls(sy, dy) + 8;
        }
    }
    let det = a[0][0] * a[1][1] - a[0][1] * a[0][1];
    if det == 0 {
        return None;
    }
    let n = 63 - det.abs().leading_zeros();
    let e = det.abs() - (1 << n);
    let f = if n > 8 {
        spec_round2(e, n - 8)
    } else {
        e << (8 - n)
    };
    let mut div_shift = i64::from(n) + 14;
    let mut div_factor = i64::from(DIV_LUT[f as usize]) * det.signum();
    div_shift -= 16;
    if div_shift < 0 {
        div_factor <<= -div_shift;
        div_shift = 0;
    }
    let rs = |x: i128| {
        let n = div_shift as u32;
        let r = |x: i128| if n == 0 { x } else { (x + (1 << (n - 1))) >> n };
        (if x >= 0 { r(x) } else { -r(-x) }) as i64
    };
    let nondiag = |v: i64| rs(i128::from(v) * i128::from(div_factor)).clamp(-8192 + 1, 8192 - 1);
    let diag = |v: i64| {
        rs(i128::from(v) * i128::from(div_factor)).clamp((1 << 16) - 8192 + 1, (1 << 16) + 8192 - 1)
    };
    let mut p = [0i64; 6];
    p[2] = diag(a[1][1] * bx[0] - a[0][1] * bx[1]);
    p[3] = nondiag(-a[0][1] * bx[0] + a[0][0] * bx[1]);
    p[4] = nondiag(a[1][1] * by[0] - a[0][1] * by[1]);
    p[5] = diag(-a[0][1] * by[0] + a[0][0] * by[1]);
    let mvx = i64::from(mv[1]);
    let mvy = i64::from(mv[0]);
    let vx = mvx * (1 << 13) - (mid_x * (p[2] - (1 << 16)) + mid_y * p[3]);
    let vy = mvy * (1 << 13) - (mid_x * p[4] + mid_y * (p[5] - (1 << 16)));
    p[0] = vx.clamp(-(1 << 23), (1 << 23) - 1);
    p[1] = vy.clamp(-(1 << 23), (1 << 23) - 1);
    Some(p)
}

#[test]
fn warp_estimation_is_the_specification_process() {
    let mut rng = Lcg(11);
    let mut found = 0;
    for _ in 0..20000 {
        let w4 = 1 << rng.range(1, 5);
        let h4 = 1 << rng.range(1, 5);
        let mi_row = rng.range(0, 200);
        let mi_col = rng.range(0, 200);
        let mv = [rng.range(-400, 400) as i32, rng.range(-400, 400) as i32];
        let n = rng.range(1, 8) as usize;
        let (cy, cx) = (mi_row * 32 + h4 * 16, mi_col * 32 + w4 * 16);
        let cand: Vec<[i32; 4]> = (0..n)
            .map(|_| {
                let sy = cy + rng.range(-400, 400);
                let sx = cx + rng.range(-400, 400);
                [
                    sy as i32,
                    sx as i32,
                    (sy + i64::from(mv[0]) + rng.range(-300, 300)) as i32,
                    (sx + i64::from(mv[1]) + rng.range(-300, 300)) as i32,
                ]
            })
            .collect();
        let got = warp_estimation(
            &cand,
            (mi_row as usize, mi_col as usize),
            (w4 as usize, h4 as usize),
            mv,
        );
        let want = spec_warp_estimation(&cand, mi_row, mi_col, w4, h4, mv);
        assert_eq!(got, want, "{cand:?} {mv:?}");
        found += usize::from(got.is_some());
    }
    assert!(found > 10000, "{found}");
    assert_eq!(warp_estimation(&[], (0, 0), (2, 2), [0, 0]), None);
}

#[test]
fn overlap_blend_weighs_the_neighbour_prediction_by_row_or_column() {
    let mut out = vec![100u8; 8 * 4];
    let mut plane = PlaneMut::new(&mut out, 8, 8, 4).unwrap();
    let pred = vec![300; 8 * 4];
    let mask = obmc_mask(4);
    assert_eq!(mask, [39, 50, 59, 64]);
    overlap_blend(
        &mut plane,
        (0, 0),
        (8, 4),
        &pred,
        8,
        mask,
        false,
        BitDepth::Eight,
    )
    .unwrap();
    for (i, &m) in mask.iter().enumerate() {
        let want = ((m as i64 * 100 + (64 - m as i64) * 255 + 32) >> 6) as u8;
        assert!(out[i * 8..i * 8 + 8].iter().all(|&s| s == want), "{i}");
    }
    let mut out = vec![100u8; 4 * 2];
    let mut plane = PlaneMut::new(&mut out, 4, 4, 2).unwrap();
    overlap_blend(
        &mut plane,
        (0, 0),
        (4, 2),
        &[0; 8],
        4,
        obmc_mask(4),
        true,
        BitDepth::Eight,
    )
    .unwrap();
    assert_eq!(out, [61, 78, 92, 100, 61, 78, 92, 100]);
}

#[test]
fn obmc_masks_are_those_of_their_length() {
    for n in [2, 4, 8, 16, 32] {
        let m = obmc_mask(n);
        assert_eq!(m.len(), n);
        assert_eq!(m[n - 1], 64);
    }
    assert_eq!(obmc_mask(64).len(), 32);
}

#[test]
fn overlap_blend_outside_its_inputs_writes_nothing() {
    let mut out = vec![9u8; 64];
    let mut plane = PlaneMut::new(&mut out, 8, 8, 8).unwrap();
    let pred = vec![0; 64];
    let e = BitDepth::Eight;
    assert_eq!(
        overlap_blend(&mut plane, (1, 0), (8, 8), &pred, 8, obmc_mask(8), false, e),
        None
    );
    assert_eq!(
        overlap_blend(
            &mut plane,
            (0, 0),
            (8, 8),
            &pred[..56],
            8,
            obmc_mask(8),
            false,
            e
        ),
        None
    );
    assert_eq!(
        overlap_blend(&mut plane, (0, 0), (8, 8), &pred, 8, obmc_mask(4), false, e),
        None
    );
    assert_eq!(
        overlap_blend(&mut plane, (0, 0), (8, 8), &pred, 8, obmc_mask(4), true, e),
        None
    );
    assert!(out.iter().all(|&s| s == 9));
}
