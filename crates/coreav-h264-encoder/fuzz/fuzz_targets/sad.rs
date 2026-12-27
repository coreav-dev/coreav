#![no_main]
#![deny(unsafe_code)]

use coreav_h264_encoder::{Error, Result};
use libfuzzer_sys::fuzz_target;

#[path = "../../src/kernels.rs"]
mod kernels;
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
#[path = "../../src/simd.rs"]
mod simd;
#[path = "../../src/transform.rs"]
mod transform;
#[path = "../../src/transform8.rs"]
mod transform8;

fuzz_target!(|data: &[u8]| {
    let len = usize::from(data.first().copied().unwrap_or(0) % 20);
    let other_len = usize::from(data.get(1).copied().unwrap_or(0) % 20);
    let offset = usize::from(data.get(2).copied().unwrap_or(0) % 32);
    let a: Vec<_> = (0..offset + len)
        .map(|i| data.get(3 + i).copied().unwrap_or(0))
        .collect();
    let b: Vec<_> = (0..offset + other_len)
        .map(|i| data.get(3 + offset + len + i).copied().unwrap_or(255))
        .collect();
    let a = a.get(offset..).unwrap_or_default();
    let b = b.get(offset..).unwrap_or_default();
    let want = if len == other_len && len <= 16 {
        Ok(a.iter()
            .zip(b)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum())
    } else {
        Err(Error::Internal)
    };
    assert_eq!(kernels::sad(a, b), want);
    if let Ok(want) = want {
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if let Some(simd) = simd::Avx2::detect() {
            assert_eq!(simd.sad(a, b), want);
        }
    }
    four(data.get(3..).unwrap_or_default());
    averaged(data.get(3..).unwrap_or_default());
    quarter(data);
    forward8(data);
});

fn forward8(data: &[u8]) {
    let byte = |i| data.get(i).copied().unwrap_or(0);
    let stride = 8 + usize::from(byte(0) % 40);
    let at = usize::from(byte(1) % 32);
    let short = usize::from(byte(2) % 4);
    let plane = |k: usize| -> Vec<u8> {
        let len = at + 7 * stride + 8 - usize::from(short == k);
        (0..len).map(|i| byte(3 + k * 67 + i)).collect()
    };
    let (a, b) = (plane(0), plane(1));
    let scalar = transform8::forward_scalar(&a[at..], &b[at..], stride);
    assert_eq!(scalar.is_ok(), short > 1);
    assert_eq!(kernels::forward8(&a, &b, at, stride), scalar);
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = simd::Avx2::detect() {
        assert_eq!(simd.forward8(&a[at..], &b[at..], stride), scalar.ok());
    }
}

fn quarter(data: &[u8]) {
    let byte = |i| data.get(i).copied().unwrap_or(0);
    let blocks = usize::from(byte(0) % 70);
    let short = usize::from(byte(1) % 5);
    let rows: [Vec<u8>; 4] = std::array::from_fn(|k| {
        let len = (blocks * 4).saturating_sub(usize::from(short == k));
        (0..len).map(|i| byte(2 + k * 61 + i)).collect()
    });
    let rows = rows.each_ref().map(Vec::as_slice);
    let columns: Vec<u32> = (0..blocks)
        .map(|i| u32::from_le_bytes([byte(i), byte(i + 1), byte(i + 2), byte(i + 3)]))
        .collect();
    let mut want = columns.clone();
    let scalar = kernels::quarter_row_scalar(rows, &mut want);
    let mut out = columns.clone();
    assert_eq!(kernels::quarter_row(rows, &mut out), scalar);
    assert_eq!(out, want);
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = simd::Avx2::detect() {
        let mut out = columns;
        assert_eq!(simd.quarter_row(rows, &mut out), scalar.ok());
        assert_eq!(out, want);
    }
}

fn four(data: &[u8]) {
    let byte = |i| data.get(i).copied().unwrap_or(0);
    let width = match byte(0) % 4 {
        0 => 4,
        1 => 8,
        2 => 16,
        _ => usize::from(byte(0) / 4 % 20),
    };
    let height = usize::from(byte(1) % 18);
    let source_stride = width + usize::from(byte(2) % 8);
    let stride = width + usize::from(byte(3) % 40);
    let extent = |stride: usize| height.saturating_sub(1) * stride + width;
    let short = usize::from(byte(4) % 6);
    let fill =
        |seed: usize, len: usize| -> Vec<u8> { (0..len).map(|i| byte(8 + seed * 7 + i)).collect() };
    let source = fill(
        0,
        extent(source_stride).saturating_sub(usize::from(short == 5)),
    );
    let blocks: Vec<Vec<u8>> = (0..4)
        .map(|k| {
            fill(
                k + 1,
                extent(stride).saturating_sub(usize::from(short == k)),
            )
        })
        .collect();
    let candidates = [
        &blocks[0][..],
        &blocks[1][..],
        &blocks[2][..],
        &blocks[3][..],
    ];
    let admitted = matches!(width, 4 | 8 | 16) && (1..=16).contains(&height) && short == 4;
    let want: Result<[u64; 4]> = if admitted {
        Ok(candidates.map(|block| {
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (y, x)))
                .map(|(y, x)| {
                    u64::from(source[y * source_stride + x].abs_diff(block[y * stride + x]))
                })
                .sum()
        }))
    } else {
        Err(Error::Internal)
    };
    assert_eq!(
        kernels::sad_x4(&source, source_stride, candidates, stride, (width, height)),
        want
    );
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = simd::Avx2::detect() {
        assert_eq!(
            simd.sad_x4(&source, source_stride, candidates, stride, (width, height)),
            want.ok()
        );
    }
}

fn averaged(data: &[u8]) {
    let byte = |i| data.get(i).copied().unwrap_or(0);
    let width = match byte(0) % 4 {
        0 => 4,
        1 => 8,
        2 => 16,
        _ => usize::from(byte(0) / 4 % 20),
    };
    let height = usize::from(byte(1) % 18);
    let source_stride = width + usize::from(byte(2) % 8);
    let stride = width + usize::from(byte(3) % 40);
    let extent = |stride: usize| height.saturating_sub(1) * stride + width;
    let short = usize::from(byte(4) % 10);
    let fill =
        |seed: usize, len: usize| -> Vec<u8> { (0..len).map(|i| byte(8 + seed * 5 + i)).collect() };
    let source = fill(
        0,
        extent(source_stride).saturating_sub(usize::from(short == 9)),
    );
    let blocks: Vec<Vec<u8>> = (0..8)
        .map(|k| {
            fill(
                k + 1,
                extent(stride).saturating_sub(usize::from(short == k)),
            )
        })
        .collect();
    let pair = |k: usize| [&blocks[2 * k][..], &blocks[2 * k + 1][..]];
    let candidates = [pair(0), pair(1), pair(2), pair(3)];
    let admitted = matches!(width, 4 | 8 | 16) && (1..=16).contains(&height) && short == 8;
    average_rows(candidates, stride, (width, height));
    let want: Result<[u64; 4]> = if admitted {
        Ok(candidates.map(|[a, b]| {
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (y, x)))
                .map(|(y, x)| {
                    let at = y * stride + x;
                    let mean = (u16::from(a[at]) + u16::from(b[at]) + 1) >> 1;
                    u64::from(source[y * source_stride + x].abs_diff(mean as u8))
                })
                .sum()
        }))
    } else {
        Err(Error::Internal)
    };
    assert_eq!(
        kernels::sad_x4_avg(&source, source_stride, candidates, stride, (width, height)),
        want
    );
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = simd::Avx2::detect() {
        assert_eq!(
            simd.sad_x4_avg(&source, source_stride, candidates, stride, (width, height)),
            want.ok()
        );
    }
}

fn average_rows(candidates: [[&[u8]; 2]; 4], stride: usize, shape: (usize, usize)) {
    let (width, height) = shape;
    let out_stride = width + 5;
    let len = height.saturating_sub(1) * out_stride + width;
    for sources in candidates {
        let mut want = vec![0; len];
        let scalar = kernels::average_rows_scalar(&mut want, out_stride, sources, stride, shape);
        let mut out = vec![0; len];
        assert_eq!(
            kernels::average_rows(&mut out, out_stride, sources, stride, shape),
            scalar
        );
        assert_eq!(out, want);
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if let Some(simd) = simd::Avx2::detect() {
            let mut out = vec![0; len];
            assert_eq!(
                simd.average_rows(&mut out, out_stride, sources, stride, shape),
                scalar.ok()
            );
            assert_eq!(out, want);
        }
    }
}
