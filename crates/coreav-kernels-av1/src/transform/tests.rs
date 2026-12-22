use super::*;

/// The output of the 1D `kind` transform of 2 to the `n` points whose only
/// input is `value` at `k`.
fn basis(kind: Kind, n: u32, k: usize, value: i64) -> Vec<i64> {
    let mut t = Butterfly { t: [0; 64], r: 0 };
    t.set(k, value);
    t.transform(kind, n, 32, None);
    t.t[..1 << n].to_vec()
}

#[test]
fn the_dct_is_the_inverse_dct_of_its_size() {
    for n in 2..=6u32 {
        let size = 1usize << n;
        for k in 0..size {
            let out = basis(Kind::Dct, n, k, 1 << 12);
            for (i, &v) in out.iter().enumerate() {
                let scale = if k == 0 {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                let angle = std::f64::consts::PI * ((2 * i + 1) * k) as f64 / (2 * size) as f64;
                let want = 4096.0 * scale * angle.cos();
                assert!(
                    (v as f64 - want).abs() <= 2.0 * f64::from(n),
                    "n {n} k {k} i {i}: {v} against {want}"
                );
            }
        }
    }
}

#[test]
fn the_adsts_are_the_inverse_sine_transforms_of_their_sizes() {
    for n in 2..=4u32 {
        let size = 1usize << n;
        for k in 0..size {
            let out = basis(Kind::Adst, n, k, 1 << 12);
            for (i, &v) in out.iter().enumerate() {
                let want = if n == 2 {
                    let angle = std::f64::consts::PI * ((i + 1) * (2 * k + 1)) as f64 / 9.0;
                    4096.0 * 2.0 * std::f64::consts::SQRT_2 / 3.0 * angle.sin()
                } else {
                    let angle = std::f64::consts::PI * ((2 * i + 1) * (2 * k + 1)) as f64
                        / (4 * size) as f64;
                    4096.0 * angle.sin()
                };
                assert!(
                    (v as f64 - want).abs() <= 2.0 * f64::from(n),
                    "n {n} k {k} i {i}: {v} against {want}"
                );
            }
        }
    }
}

#[test]
fn the_identity_scales_by_its_size() {
    for (n, scale) in [
        (2, std::f64::consts::SQRT_2),
        (3, 2.0),
        (4, 2.0 * std::f64::consts::SQRT_2),
        (5, 4.0),
    ] {
        let out = basis(Kind::Identity, n, 1, 1 << 12);
        assert!(
            (out[1] as f64 - 4096.0 * scale).abs() <= 1.0,
            "n {n}: {}",
            out[1]
        );
        assert!(out.iter().enumerate().all(|(i, &v)| i == 1 || v == 0));
    }
}

#[test]
fn the_wht_of_a_lossless_dc_spreads_it_evenly() {
    let mut samples = [0u8; 16];
    let mut plane = PlaneMut::new(&mut samples, 4, 4, 4).unwrap();
    let mut dequant = [0i32; 16];
    dequant[0] = 4 * 16;
    inverse_transform_add(
        &mut plane,
        0,
        0,
        TxSize::Tx4x4,
        TxType::DctDct,
        true,
        &dequant,
        BitDepth::Eight,
    )
    .unwrap();
    assert_eq!(samples, [4u8; 16]);
}

/// Every size and type the specification defines, as the decoder reaches
/// them.
fn defined_pairs() -> impl Iterator<Item = (TxSize, TxType)> {
    TxSize::ALL.into_iter().flat_map(|size| {
        TxType::ALL.into_iter().filter_map(move |ty| {
            let (log2w, log2h) = size.log2();
            let (col, _, row, _) = ty.parts();
            (defined(row, log2w) && defined(col, log2h)).then_some((size, ty))
        })
    })
}

fn run<P: Pixel>(
    size: TxSize,
    ty: TxType,
    lossless: bool,
    dequant: &[i32],
    bit_depth: BitDepth,
) -> Vec<P> {
    let mut samples = vec![P::clip(1 << (bit_depth.bits() - 1), bit_depth); 64 * 64];
    let mut plane = PlaneMut::new(&mut samples, 64, 64, 64).unwrap();
    inverse_transform_add(&mut plane, 0, 0, size, ty, lossless, dequant, bit_depth).unwrap();
    samples
}

#[test]
fn no_coefficients_overflow_the_arithmetic() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for (size, ty) in defined_pairs() {
        for depth in [BitDepth::Eight, BitDepth::Ten, BitDepth::Twelve] {
            let limit = 1i32 << (7 + depth.bits());
            let patterns: [Box<dyn Fn(usize, u64) -> i32>; 5] = [
                Box::new(|_, _| limit - 1),
                Box::new(|_, _| -limit),
                Box::new(|i, _| if i % 2 == 0 { limit - 1 } else { -limit }),
                Box::new(|i, _| if (i / 3) % 2 == 0 { i32::MAX } else { i32::MIN }),
                Box::new(|_, r| (r as i32) >> (24 - depth.bits())),
            ];
            for pattern in &patterns {
                let dequant: Vec<i32> = (0..1024).map(|i| pattern(i, next())).collect();
                run::<u16>(size, ty, false, &dequant, depth);
                if depth == BitDepth::Eight {
                    run::<u8>(size, ty, false, &dequant, depth);
                }
                if size == TxSize::Tx4x4 {
                    run::<u16>(size, ty, true, &dequant, depth);
                }
            }
        }
    }
}

#[test]
fn what_is_not_defined_or_not_inside_is_refused_unwritten() {
    let dequant = [7i32; 1024];
    let mut samples = vec![9u8; 64 * 64];
    let mut plane = PlaneMut::new(&mut samples, 64, 64, 64).unwrap();
    let refused = [
        (60, 0, TxSize::Tx8x8, TxType::DctDct, false, 1024),
        (0, 61, TxSize::Tx4x4, TxType::DctDct, false, 1024),
        (0, 0, TxSize::Tx64x64, TxType::Idtx, false, 1024),
        (0, 0, TxSize::Tx32x32, TxType::AdstDct, false, 1024),
        (0, 0, TxSize::Tx32x16, TxType::DctAdst, false, 1024),
        (0, 0, TxSize::Tx8x8, TxType::DctDct, true, 1024),
        (0, 0, TxSize::Tx8x8, TxType::DctDct, false, 63),
    ];
    for (x, y, size, ty, lossless, len) in refused {
        let got = inverse_transform_add(
            &mut plane,
            x,
            y,
            size,
            ty,
            lossless,
            &dequant[..len],
            BitDepth::Eight,
        );
        assert_eq!(got, None, "{size:?} {ty:?} at ({x}, {y})");
    }
    assert!(samples.iter().all(|&s| s == 9));
}

#[test]
fn flipped_types_mirror_the_unflipped_residual() {
    let mut dequant = [0i32; 256];
    dequant[1] = 300;
    dequant[16] = -200;
    dequant[17] = 150;
    let plain = run::<u8>(
        TxSize::Tx16x16,
        TxType::AdstAdst,
        false,
        &dequant,
        BitDepth::Eight,
    );
    for (ty, flip_ud, flip_lr) in [
        (TxType::FlipadstAdst, true, false),
        (TxType::AdstFlipadst, false, true),
        (TxType::FlipadstFlipadst, true, true),
    ] {
        let flipped = run::<u8>(TxSize::Tx16x16, ty, false, &dequant, BitDepth::Eight);
        for i in 0..16 {
            for j in 0..16 {
                let (ii, jj) = (
                    if flip_ud { 15 - i } else { i },
                    if flip_lr { 15 - j } else { j },
                );
                assert_eq!(
                    flipped[ii * 64 + jj],
                    plain[i * 64 + j],
                    "{ty:?} ({i}, {j})"
                );
            }
        }
    }
}

#[cfg(feature = "conformance")]
#[test]
fn coefficients_past_the_required_ranges_are_reported() {
    let mut samples = vec![0u8; 4 * 4];
    let mut plane = PlaneMut::new(&mut samples, 4, 4, 4).unwrap();
    let small = [8i32; 16];
    inverse_transform_add(
        &mut plane,
        0,
        0,
        TxSize::Tx4x4,
        TxType::AdstAdst,
        false,
        &small,
        BitDepth::Eight,
    )
    .unwrap();
    assert!(!conformance_broken());
    let large = [(1 << 15) - 1; 16];
    inverse_transform_add(
        &mut plane,
        0,
        0,
        TxSize::Tx4x4,
        TxType::AdstAdst,
        false,
        &large,
        BitDepth::Eight,
    )
    .unwrap();
    assert!(conformance_broken());
    assert!(!conformance_broken());
}

#[cfg(feature = "conformance")]
#[test]
fn the_first_adst4_x3_is_checked_too() {
    let mut t = Butterfly { t: [0; 64], r: 0 };
    t.t[..4].copy_from_slice(&[25_000, 5_000, 15_000, -10_000]);
    conformance_broken();
    t.transform(Kind::Adst, 2, 16, None);
    assert!(conformance_broken());
}
