#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use super::*;
use crate::BlockSize;
use std::vec::Vec;

#[test]
fn eight_bit_add_preserves_the_full_residual_domain_and_short_last_rows() {
    let residuals = [
        i32::MIN,
        i32::MIN + 255,
        -32768,
        -256,
        -255,
        -1,
        0,
        1,
        254,
        255,
        256,
        32767,
        i32::MAX - 255,
        i32::MAX,
    ];
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n).unwrap();
        for p in 0..=255u16 {
            let mut prediction = std::vec![u16::MAX; (n - 1) * (n + 1) + n];
            let mut residual = std::vec![i32::MIN; (n - 1) * (n + 2) + n];
            let mut output = std::vec![u16::MAX; (n - 1) * (n + 3) + n];
            for offset in 0..residuals.len() {
                for y in 0..n {
                    for x in 0..n {
                        prediction[y * (n + 1) + x] = p;
                        residual[y * (n + 2) + x] =
                            residuals[(y * n + x + offset) % residuals.len()];
                    }
                }
                add_residual(
                    BitDepth::new(8).unwrap(),
                    Block::new(&prediction, n + 1, size).unwrap(),
                    Block::new(&residual, n + 2, size).unwrap(),
                    BlockMut::new(&mut output, n + 3, size).unwrap(),
                )
                .unwrap();
                for y in 0..n {
                    for x in 0..n {
                        assert_eq!(
                            output[y * (n + 3) + x],
                            (i64::from(p) + i64::from(residual[y * (n + 2) + x])).clamp(0, 255)
                                as u16
                        );
                    }
                    if y + 1 < n {
                        assert_eq!(&output[y * (n + 3) + n..(y + 1) * (n + 3)], &[u16::MAX; 3]);
                    }
                }
            }
        }
    }
}

#[test]
fn every_invalid_eight_bit_prediction_position_preserves_the_whole_output() {
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n).unwrap();
        let residual = std::vec![0; n * n];
        for invalid in 0..n * n {
            let mut prediction = std::vec![255; n * n];
            prediction[invalid] = 256;
            let mut output = std::vec![1234; n * n];
            assert_eq!(
                add_residual(
                    BitDepth::new(8).unwrap(),
                    Block::new(&prediction, n, size).unwrap(),
                    Block::new(&residual, n, size).unwrap(),
                    BlockMut::new(&mut output, n, size).unwrap(),
                ),
                Err(Error::Sample)
            );
            assert!(output.iter().all(|&sample| sample == 1234));
        }
    }
}

#[test]
fn main10_add_preserves_the_full_residual_domain_and_short_last_rows() {
    let residuals = [
        i32::MIN,
        i32::MIN + 1023,
        -32768,
        -1024,
        -1023,
        -1,
        0,
        1,
        1022,
        1023,
        1024,
        32767,
        i32::MAX - 1023,
        i32::MAX,
    ];
    let predictions = (0..=1023u16)
        .step_by(7)
        .chain([1, 2, 511, 512, 1021, 1022, 1023]);
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n).unwrap();
        for p in predictions.clone() {
            let mut prediction = std::vec![u16::MAX; (n - 1) * (n + 1) + n];
            let mut residual = std::vec![i32::MIN; (n - 1) * (n + 2) + n];
            let mut output = std::vec![u16::MAX; (n - 1) * (n + 3) + n];
            for offset in 0..residuals.len() {
                for y in 0..n {
                    for x in 0..n {
                        prediction[y * (n + 1) + x] = p;
                        residual[y * (n + 2) + x] =
                            residuals[(y * n + x + offset) % residuals.len()];
                    }
                }
                add_residual(
                    BitDepth::new(10).unwrap(),
                    Block::new(&prediction, n + 1, size).unwrap(),
                    Block::new(&residual, n + 2, size).unwrap(),
                    BlockMut::new(&mut output, n + 3, size).unwrap(),
                )
                .unwrap();
                for y in 0..n {
                    for x in 0..n {
                        assert_eq!(
                            output[y * (n + 3) + x],
                            (i64::from(p) + i64::from(residual[y * (n + 2) + x])).clamp(0, 1023)
                                as u16
                        );
                    }
                    if y + 1 < n {
                        assert_eq!(&output[y * (n + 3) + n..(y + 1) * (n + 3)], &[u16::MAX; 3]);
                    }
                }
            }
        }
    }
}

#[test]
fn every_invalid_main10_prediction_position_preserves_the_whole_output() {
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n).unwrap();
        let residual = std::vec![0; n * n];
        for invalid in 0..n * n {
            let mut prediction = std::vec![1023; n * n];
            prediction[invalid] = 1024;
            let mut output = std::vec![1234; n * n];
            assert_eq!(
                add_residual(
                    BitDepth::new(10).unwrap(),
                    Block::new(&prediction, n, size).unwrap(),
                    Block::new(&residual, n, size).unwrap(),
                    BlockMut::new(&mut output, n, size).unwrap(),
                ),
                Err(Error::Sample)
            );
            assert!(output.iter().all(|&sample| sample == 1234));
        }
    }
}

fn compare_mirrored<const N: usize>(matrix: &[[i32; N]; N], next: &mut impl FnMut() -> u64) {
    let size = BlockSize::new(N).unwrap();
    for case in 0..300 {
        let mut storage = [0i16; 1024];
        let levels = &mut storage[..N * N];
        let density = 1 + next() % 8;
        let extreme = case % 5 == 0;
        for level in levels.iter_mut() {
            if next() % 8 < density {
                *level = if extreme {
                    [i16::MIN, i16::MAX][(next() % 2) as usize]
                } else {
                    next() as i16 >> (next() % 15)
                };
            }
        }
        let mut scaling = [16u8; 1024];
        if case % 3 != 0 {
            for factor in &mut scaling {
                *factor = 1 + (next() % 255) as u8;
            }
        }
        let config = Reconstruction {
            depth: BitDepth::new(if case % 2 == 0 { 8 } else { 10 }).unwrap(),
            transform: InverseTransform::Dct,
            qp: (next() % 64) as u8,
        };
        let coefficients = Block::new(&storage[..N * N], N, size).unwrap();
        let mut direct = [0i32; 1024];
        let mut folded = [0i32; 1024];
        multiply::<N, false>(
            config,
            matrix,
            coefficients,
            &scaling,
            BlockMut::new(&mut direct, N, size).unwrap(),
        )
        .unwrap();
        multiply::<N, true>(
            config,
            matrix,
            coefficients,
            &scaling,
            BlockMut::new(&mut folded, N, size).unwrap(),
        )
        .unwrap();
        assert_eq!(direct, folded, "size {N} case {case}");
    }
}

#[test]
fn mirrored_products_equal_the_direct_matrix_product() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    compare_mirrored(&DCT_8, &mut next);
    compare_mirrored(&DCT_16, &mut next);
    compare_mirrored(&DCT_32, &mut next);
}

fn generator(mut seed: u64) -> impl FnMut() -> u64 {
    move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    }
}

#[test]
fn automatic_inverse_matches_scalar_for_every_size_depth_qp_and_density() {
    let mut next = generator(0x9e37_79b9_7f4a_7c15);
    for case in 0..6000 {
        let n = [4, 4, 8, 16, 32][case % 5];
        let size = BlockSize::new(n).unwrap();
        let depth = BitDepth::new(if case % 2 == 0 { 8 } else { 10 }).unwrap();
        let transform = match (n, next() % 4) {
            (4, 0) => InverseTransform::IntraLumaDst4,
            (4, 1) => InverseTransform::Skip,
            _ => InverseTransform::Dct,
        };
        let coefficient_stride = n + (next() % 3) as usize;
        let output_stride = n + (next() % 3) as usize;
        let mut coefficients = std::vec![0i16; (n - 1) * coefficient_stride + n];
        let rows = 1 + (next() % n as u64) as usize;
        let columns = 1 + (next() % n as u64) as usize;
        let density = next() % 9;
        let extreme = case % 7 == 0;
        for y in 0..rows {
            for x in 0..columns {
                if next() % 8 < density {
                    coefficients[y * coefficient_stride + x] = if extreme {
                        [i16::MIN, i16::MAX, -1, 1][(next() % 4) as usize]
                    } else {
                        next() as i16 >> (next() % 16)
                    };
                }
            }
        }
        let mut scaling = std::vec![16u8; n * n];
        if case % 3 == 0 {
            for factor in &mut scaling {
                *factor = 1 + (next() % 255) as u8;
            }
        }
        let config = Reconstruction {
            depth,
            transform,
            qp: (next() % (52 + 6 * u64::from(depth.bits() - 8))) as u8,
        };
        let block = Block::new(&coefficients, coefficient_stride, size).unwrap();
        let mut automatic = std::vec![i32::MIN; (n - 1) * output_stride + n];
        let mut scalar = automatic.clone();
        inverse_residual(
            config,
            block,
            &scaling,
            BlockMut::new(&mut automatic, output_stride, size).unwrap(),
        )
        .unwrap();
        inverse_residual_scalar(
            config,
            block,
            &scaling,
            BlockMut::new(&mut scalar, output_stride, size).unwrap(),
        )
        .unwrap();
        assert_eq!(automatic, scalar, "case {case} size {n} {config:?}");
    }
}

#[test]
fn automatic_add_matches_scalar_and_in_place_add() {
    let mut next = generator(0x2545_f491_4f6c_dd1d);
    for case in 0..4000 {
        let n = [4, 8, 16, 32][case % 4];
        let size = BlockSize::new(n).unwrap();
        let depth = BitDepth::new(if case % 2 == 0 { 8 } else { 10 }).unwrap();
        let max = depth.max_sample();
        let stride = n + (next() % 3) as usize;
        let len = (n - 1) * stride + n;
        let mut prediction = std::vec![u16::MAX; len];
        let mut residual = std::vec![i32::MIN; len];
        for y in 0..n {
            for x in 0..n {
                prediction[y * stride + x] = (next() % (u64::from(max) + 1)) as u16;
                residual[y * stride + x] = match next() % 4 {
                    0 => next() as i32,
                    1 => [i32::MIN, i32::MAX, -65537, 65537][(next() % 4) as usize],
                    _ => (next() % 2048) as i32 - 1024,
                };
            }
        }
        if case % 5 == 0 {
            let y = (next() % n as u64) as usize;
            let x = (next() % n as u64) as usize;
            prediction[y * stride + x] = max + 1 + (next() % 100) as u16;
        }
        let prediction_block = Block::new(&prediction, stride, size).unwrap();
        let residual_block = Block::new(&residual, stride, size).unwrap();
        let mut automatic = std::vec![7u16; len];
        let mut scalar = automatic.clone();
        let first = add_residual(
            depth,
            prediction_block,
            residual_block,
            BlockMut::new(&mut automatic, stride, size).unwrap(),
        );
        let second = add_residual_scalar(
            depth,
            prediction_block,
            residual_block,
            BlockMut::new(&mut scalar, stride, size).unwrap(),
        );
        assert_eq!((first, &automatic), (second, &scalar), "case {case}");
        let mut in_place = prediction.clone();
        let mut in_place_scalar = prediction.clone();
        let third = add_residual_in_place(
            depth,
            residual_block,
            BlockMut::new(&mut in_place, stride, size).unwrap(),
        );
        let fourth = add_residual_in_place_scalar(
            depth,
            residual_block,
            BlockMut::new(&mut in_place_scalar, stride, size).unwrap(),
        );
        assert_eq!(
            (third, &in_place),
            (fourth, &in_place_scalar),
            "case {case}"
        );
        assert_eq!(third, first);
        if first.is_ok() {
            for y in 0..n {
                assert_eq!(
                    in_place[y * stride..y * stride + n],
                    automatic[y * stride..y * stride + n]
                );
            }
        } else {
            assert_eq!(in_place, prediction);
        }
    }
}

fn basis(n: usize, dst: bool, frequency: usize, position: usize) -> i32 {
    match (n, dst) {
        (4, true) => DST_4[frequency][position],
        (4, false) => DCT_4[frequency][position],
        (8, _) => DCT_8[frequency][position],
        (16, _) => DCT_16[frequency][position],
        _ => DCT_32[frequency][position],
    }
}

fn adversarial_levels(
    next: &mut impl FnMut() -> u64,
    n: usize,
    kind: usize,
    dst: bool,
) -> Vec<i16> {
    let mut levels = std::vec![0i16; n * n];
    let extreme =
        |next: &mut dyn FnMut() -> u64| [32767i16, -32768, -32767, 32766][(next() % 4) as usize];
    match kind {
        0 => levels.iter_mut().for_each(|level| *level = extreme(next)),
        1 => levels.fill(-32768),
        2 => levels.fill(32767),
        3 => levels[(next() % (n * n) as u64) as usize] = extreme(next),
        4 => {
            let (p, q) = ((next() % n as u64) as usize, (next() % n as u64) as usize);
            let sign = if next() % 2 == 0 { 1 } else { -1 };
            for k in 0..n {
                for x in 0..n {
                    let s = sign * basis(n, dst, k, p).signum() * basis(n, dst, x, q).signum();
                    levels[k * n + x] = match s {
                        1 => 32767,
                        -1 => -32768,
                        _ => 0,
                    };
                }
            }
        }
        5 => levels.iter_mut().for_each(|level| *level = next() as i16),
        _ => levels
            .iter_mut()
            .for_each(|level| *level = (next() % 7) as i16 - 3),
    }
    levels
}

#[test]
fn automatic_inverse_matches_scalar_on_saturating_patterns_offsets_and_every_qp() {
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    assert_eq!(
        crate::simd::Avx2::detect().is_some(),
        std::is_x86_feature_detected!("avx2")
    );
    let mut next = generator(0x1234_5678_9abc_def1);
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n).unwrap();
        let transforms: &[InverseTransform] = if n == 4 {
            &[
                InverseTransform::Dct,
                InverseTransform::IntraLumaDst4,
                InverseTransform::Skip,
                InverseTransform::Bypass,
            ]
        } else {
            &[InverseTransform::Dct, InverseTransform::Bypass]
        };
        for &transform in transforms {
            for bits in [8u8, 10] {
                let depth = BitDepth::new(bits).unwrap();
                for qp in 0..=51 + 6 * (bits - 8) {
                    let kind = usize::from(qp) % 7;
                    let levels = adversarial_levels(
                        &mut next,
                        n,
                        kind,
                        transform == InverseTransform::IntraLumaDst4,
                    );
                    let scaling: Vec<u8> = match next() % 4 {
                        0 => std::vec![16; n * n],
                        1 => std::vec![255; n * n],
                        2 => std::vec![1; n * n],
                        _ => (0..n * n).map(|_| 1 + (next() % 255) as u8).collect(),
                    };
                    let stride = n + (next() % 3) as usize;
                    let offset = (next() % 4) as usize;
                    let mut coefficients = std::vec![0x5a5a; offset + (n - 1) * stride + n + 2];
                    for y in 0..n {
                        coefficients[offset + y * stride..][..n]
                            .copy_from_slice(&levels[y * n..][..n]);
                    }
                    let output_stride = n + (next() % 4) as usize;
                    let output_offset = (next() % 4) as usize;
                    let sentinel = next() as i32;
                    let mut automatic =
                        std::vec![sentinel; output_offset + (n - 1) * output_stride + n + 2];
                    let mut scalar = automatic.clone();
                    let config = Reconstruction {
                        depth,
                        transform,
                        qp,
                    };
                    let block = Block::new(&coefficients[offset..], stride, size).unwrap();
                    assert_eq!(
                        inverse_residual(
                            config,
                            block,
                            &scaling,
                            BlockMut::new(&mut automatic[output_offset..], output_stride, size)
                                .unwrap(),
                        ),
                        inverse_residual_scalar(
                            config,
                            block,
                            &scaling,
                            BlockMut::new(&mut scalar[output_offset..], output_stride, size)
                                .unwrap(),
                        )
                    );
                    assert_eq!(automatic, scalar, "size {n} {config:?} kind {kind}");
                }
            }
        }
    }
}

#[test]
fn reconstruction_matches_the_scalar_transform_followed_by_the_scalar_add() {
    let mut next = generator(0x9e37_79b9_7f4a_7c15);
    for case in 0..24_000 {
        let n = [4, 8, 16, 32][case % 4];
        let size = BlockSize::new(n).unwrap();
        let depth = BitDepth::new(if next() % 2 == 0 { 8 } else { 10 }).unwrap();
        let transform = match next() % 8 {
            0 if n == 4 => InverseTransform::Skip,
            1 | 2 if n == 4 => InverseTransform::IntraLumaDst4,
            3 => InverseTransform::Bypass,
            _ => InverseTransform::Dct,
        };
        let dst = transform == InverseTransform::IntraLumaDst4;
        let levels = match next() % 4 {
            0 => adversarial_levels(&mut next, n, case / 4 % 7, dst),
            1 => {
                let mut levels = std::vec![0; n * n];
                levels[0] = next() as i16 >> (next() % 16);
                levels
            }
            _ => {
                let reach = 1 + (next() % n as u64) as usize;
                let mut levels = std::vec![0; n * n];
                for _ in 0..1 + next() % 12 {
                    let (x, y) = (next() as usize % reach, next() as usize % reach);
                    levels[y * n + x] = next() as i16 >> (next() % 16);
                }
                levels
            }
        };
        let listed = next() % 3 == 0;
        let mut scaling = std::vec![16u8; n * n];
        if listed {
            scaling.fill_with(|| 1 + (next() % 255) as u8);
            if next() % 50 == 0 {
                scaling[next() as usize % (n * n)] = 0;
            }
        }
        let limit = 52 + 6 * u64::from(depth.bits() - 8);
        let config = Reconstruction {
            depth,
            transform,
            qp: (next() % (limit + u64::from(next() % 50 == 0))) as u8,
        };
        let coefficients = Block::new(&levels, n, size).unwrap();
        let max = depth.max_sample();
        let stride = n + (next() % 3) as usize;
        let mut samples = std::vec![u16::MAX; (n - 1) * stride + n];
        for row in samples.chunks_mut(stride) {
            row[..n].fill_with(|| match next() % 4 {
                0 => 0,
                1 => max,
                _ => next() as u16 & max,
            });
        }
        if next() % 20 == 0 {
            let (x, y) = (next() as usize % n, next() as usize % n);
            samples[y * stride + x] = (max + 1) << (next() % 6);
        }
        let mut expected = samples.clone();
        let mut residual = std::vec![0; n * n];
        let reference = inverse_residual_scalar(
            config,
            coefficients,
            &scaling,
            BlockMut::new(&mut residual, n, size).unwrap(),
        )
        .and_then(|()| {
            add_residual_in_place_scalar(
                depth,
                Block::new(&residual, n, size).unwrap(),
                BlockMut::new(&mut expected, stride, size).unwrap(),
            )
        });
        for reconstruct in [reconstruct_residual, reconstruct_residual_scalar] {
            let mut actual = samples.clone();
            let result = reconstruct(
                config,
                coefficients,
                listed.then_some(&scaling[..]),
                BlockMut::new(&mut actual, stride, size).unwrap(),
            );
            assert_eq!(result, reference, "case {case} {config:?}");
            assert_eq!(actual, expected, "case {case} size {n} {config:?}");
        }
    }
}
