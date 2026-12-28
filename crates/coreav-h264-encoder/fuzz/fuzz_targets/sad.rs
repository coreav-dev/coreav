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
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    probes(data);
    quarter(data);
    forward8(data);
    pack(data);
});

/// The packed levels of a macroblock against their definition.
fn pack(data: &[u8]) {
    let byte = |i: usize| data.get(i).copied().unwrap_or(0);
    let level = |i: usize| {
        let at = 2 + i * 5 % data.len().max(1);
        let word = i32::from_le_bytes([byte(at), byte(at + 1), byte(at + 2), byte(at + 3)]);
        match byte(at + 4) % 4 {
            0 => 0,
            1 => word,
            2 => word >> 16,
            _ => word >> 23,
        }
    };
    let blocks: [[i32; 16]; 24] =
        std::array::from_fn(|b| std::array::from_fn(|i| level(b * 16 + i)));
    let separate_dc = byte(0) & 1 == 1;
    let want = |levels: &[i32; 16], dc: bool| {
        let magnitudes: [u8; 16] = std::array::from_fn(|i| {
            let level = levels[transform::SCAN[i]].unsigned_abs().min(255) as u8;
            if dc && i == 0 { 0 } else { level }
        });
        let coded = (0..16)
            .filter(|&i| magnitudes[i] != 0)
            .fold(0u16, |coded, i| coded | 1 << i);
        (magnitudes, coded)
    };
    for levels in &blocks {
        assert_eq!(kernels::pack(levels), want(levels, false));
        assert_eq!(kernels::pack_scalar(levels), want(levels, false));
    }
    let luma: &[[i32; 16]; 16] = blocks.first_chunk().unwrap();
    let chroma = std::array::from_fn(|c| std::array::from_fn(|b| blocks[16 + 4 * c + b]));
    for packed in [
        kernels::pack_macroblock(luma, &chroma, separate_dc),
        kernels::pack_macroblock_scalar(luma, &chroma, separate_dc),
    ] {
        for (b, levels) in blocks.iter().enumerate() {
            let (magnitudes, coded) = want(levels, separate_dc || b >= 16);
            assert_eq!(packed.block(b), Some((magnitudes, coded)));
        }
        for (b, (count, wide)) in packed.groups().into_iter().enumerate() {
            let group = &packed.magnitudes[4 * b..4 * b + 4];
            let levels = group.as_flattened();
            assert_eq!(count, levels.iter().filter(|&&level| level != 0).count());
            assert_eq!(wide, levels.iter().fold(0, |wide, &level| wide | level));
        }
    }
}

/// The search kernels against the key of each vector: the complement of its
/// score, its rate and the vector, 0 outside the range of the level.
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
fn probes(data: &[u8]) {
    let Some(simd) = simd::Avx2::detect() else {
        return;
    };
    let byte = |i: usize| data.get(i).copied().unwrap_or(0);
    let word = |i: usize| i32::from(i16::from_le_bytes([byte(i), byte(i + 1)]));
    let (width, height) = (
        [4, 8, 16, usize::from(byte(0) >> 2 & 31)][usize::from(byte(0) & 3)],
        usize::from(byte(1) % 18),
    );
    let source_stride = width + usize::from(byte(2) % 8);
    let stride = width.saturating_sub(1) + usize::from(byte(3) % 40);
    let extent = |stride: usize| height.saturating_sub(1) * stride + width;
    let last = [i32::from(byte(4) % 50), i32::from(byte(5) % 9)];
    let starts: [[std::ops::Range<usize>; 2]; 16] = std::array::from_fn(|k| {
        let a = usize::from(byte(6 + k));
        [
            a..0,
            if byte(22) >> (k & 7) & 1 == 0 {
                a
            } else {
                usize::from(byte(23 + k))
            }..0,
        ]
    });
    let len = (extent(stride) + last[1] as usize * stride + last[0] as usize + 255)
        .saturating_sub(usize::from(byte(39)) * 4);
    let fill = |seed: usize, len: usize| -> Vec<u8> {
        (0..len).map(|i| byte(100 + (seed + i) % 311)).collect()
    };
    let (source, planes) = (
        fill(
            0,
            extent(source_stride).saturating_sub(usize::from(byte(40) == 1)),
        ),
        fill(97, len),
    );
    let rates: [[u32; 10]; 2] = std::array::from_fn(|k| {
        std::array::from_fn(|i| {
            u32::from(byte(41 + 10 * k + i)) << (byte(61) % 14) | u32::from(byte(42 + 10 * k + i))
        })
    });
    let area = simd::Area {
        source: &source,
        source_stride,
        planes: &planes,
        stride,
        shape: (width, height),
        starts: &starts,
        origin: [i32::from(byte(62)), i32::from(byte(63))],
        last,
        predictor: [word(64) >> 2, word(66) >> 4],
        rates: [&rates[0], &rates[1]],
        weight: u64::from(u32::from_le_bytes([byte(68), byte(69), byte(70), byte(71)]))
            >> (byte(72) % 33),
    };
    let admitted = matches!(width, 4 | 8 | 16)
        && (1..=16).contains(&height)
        && stride >= width
        && area.weight < 1 << 30
        && source.len() >= extent(source_stride)
        && planes.len() >= extent(stride);
    let probes = simd.probes(area);
    assert_eq!(probes.is_some(), admitted);
    let Some(probes) = probes else {
        return;
    };
    let key = |[x, y]: [i32; 2]| -> Option<u64> {
        let place = |k: usize, v: i32| (area.origin[k] + (v >> 2)).clamp(0, last[k]) as usize;
        let at = place(1, y) * stride + place(0, x);
        let [a, b] = &starts[(x & 3 | (y & 3) << 2) as usize];
        let (a, b) = (a.start + at, b.start + at);
        if a.max(b) + extent(stride) > planes.len() {
            return None;
        }
        if !(-8192..8192).contains(&x) || !(-2048..2048).contains(&y) {
            return Some(0);
        }
        let sad: u64 = (0..height)
            .flat_map(|y| (0..width).map(move |x| (y, x)))
            .map(|(y, x)| {
                let at = y * stride + x;
                let mean = (u16::from(planes[a + at]) + u16::from(planes[b + at]) + 1) >> 1;
                u64::from(source[y * source_stride + x].abs_diff(mean as u8))
            })
            .sum();
        let rate: u64 = [x, y]
            .iter()
            .enumerate()
            .map(|(k, v)| {
                let magnitude = v.abs_diff(area.predictor[k]);
                let doublings = (magnitude.max(9) - 1).ilog2() - 3;
                u64::from(rates[k][magnitude.min(9) as usize]) + u64::from(doublings) * 512
            })
            .sum();
        let score = (area.weight * rate + 5792) / 11585 + sad;
        let vector = ((x + 8192) as u64) << 12 | (y + 2048) as u64;
        (score < (1 << 19) - 1 && rate < 1 << 19).then(|| !(score << 45 | rate << 26 | vector))
    };
    let shift = byte(73) % 14;
    let vector = |k: usize| {
        [
            area.predictor[0] + (word(74 + 4 * k) >> shift),
            area.predictor[1] + (word(76 + 4 * k) >> shift),
        ]
    };
    let vectors = [vector(0), vector(1), vector(2), vector(3)];
    let want: Option<Vec<u64>> = vectors.iter().map(|&v| key(v)).collect();
    assert_eq!(
        probes
            .keys([vectors.map(|[x, _]| x), vectors.map(|[_, y]| y)])
            .map(Vec::from),
        want
    );
    let (origin, step) = (vectors[0], [1, 2, 4][usize::from(byte(90) % 3)]);
    let points: [[[i32; 4]; 2]; 2] = std::array::from_fn(|k| {
        std::array::from_fn(|c| {
            std::array::from_fn(|i| i32::from(byte(91 + (k * 8 + c * 4 + i) % 9)) % 5 - 2)
        })
    });
    let want: Option<Vec<u64>> = points
        .iter()
        .flat_map(|[xs, ys]| xs.iter().zip(ys))
        .map(|(x, y)| key([origin[0] + x * step, origin[1] + y * step]))
        .collect();
    let held = match want.as_deref() {
        Some([first, ..]) if byte(99) & 1 == 1 => [*first, 0],
        _ => [u64::from(byte(99)) << 40, 0],
    };
    let mut ranked = held;
    assert_eq!(
        probes.ring(origin, step, &points, &mut ranked),
        want.as_ref()
            .map(|keys| keys.iter().copied().max().unwrap_or(0))
    );
    let mut all = want.unwrap_or_default();
    all.extend(held);
    all.sort_unstable();
    all.dedup();
    let mut best = all.into_iter().rev().chain([0]);
    assert_eq!(ranked, [best.next().unwrap(), best.next().unwrap()]);
}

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
