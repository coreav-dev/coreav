#![allow(unsafe_code)]

use std::arch::x86_64::*;

#[path = "simd/pack.rs"]
mod pack;
#[path = "simd/probe.rs"]
mod probe;
#[path = "simd/transform.rs"]
mod transform;

pub(crate) use probe::{Area, Probes};

#[derive(Clone, Copy)]
pub(crate) struct Avx2(());

impl Avx2 {
    pub(crate) fn detect() -> Option<Self> {
        std::is_x86_feature_detected!("avx2").then_some(Self(()))
    }

    pub(crate) fn sad(self, a: &[u8], b: &[u8]) -> u64 {
        match (a.len(), b.len()) {
            (16, 16) => {
                if let (Some(a), Some(b)) = (a.first_chunk::<16>(), b.first_chunk::<16>()) {
                    return unsafe { sad16(a, b) };
                }
            }
            (8, 8) => {
                if let (Some(a), Some(b)) = (a.first_chunk::<8>(), b.first_chunk::<8>()) {
                    return unsafe { sad8(*a, *b) };
                }
            }
            (4, 4) => {
                if let (Some(a), Some(b)) = (a.first_chunk::<4>(), b.first_chunk::<4>()) {
                    return unsafe { sad4(*a, *b) };
                }
            }
            _ => {}
        }
        a.iter()
            .zip(b)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum()
    }

    pub(crate) fn sad_x4(
        self,
        source: &[u8],
        source_stride: usize,
        candidates: [&[u8]; 4],
        stride: usize,
        (width, height): (usize, usize),
    ) -> Option<[u64; 4]> {
        if !matches!(width, 4 | 8 | 16)
            || !(1..=16).contains(&height)
            || source_stride < width
            || stride < width
        {
            return None;
        }
        let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
        let source = source.get(..extent(source_stride)?)?;
        let extent = extent(stride)?;
        let [a, b, c, d] = candidates;
        let candidates = [
            a.get(..extent)?,
            b.get(..extent)?,
            c.get(..extent)?,
            d.get(..extent)?,
        ];
        Some(match width {
            4 => unsafe { sad_x4::<4>(source, source_stride, candidates, stride, height) },
            8 => unsafe { sad_x4::<8>(source, source_stride, candidates, stride, height) },
            _ => unsafe { sad_x4::<16>(source, source_stride, candidates, stride, height) },
        })
    }

    pub(crate) fn sad_x4_avg(
        self,
        source: &[u8],
        source_stride: usize,
        candidates: [[&[u8]; 2]; 4],
        stride: usize,
        (width, height): (usize, usize),
    ) -> Option<[u64; 4]> {
        if !matches!(width, 4 | 8 | 16)
            || !(1..=16).contains(&height)
            || source_stride < width
            || stride < width
        {
            return None;
        }
        let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
        let source = source.get(..extent(source_stride)?)?;
        let extent = extent(stride)?;
        let [[a, e], [b, f], [c, g], [d, h]] = candidates;
        let candidates = [
            [a.get(..extent)?, e.get(..extent)?],
            [b.get(..extent)?, f.get(..extent)?],
            [c.get(..extent)?, g.get(..extent)?],
            [d.get(..extent)?, h.get(..extent)?],
        ];
        Some(match width {
            4 => unsafe { sad_x4_avg::<4>(source, source_stride, candidates, stride, height) },
            8 => unsafe { sad_x4_avg::<8>(source, source_stride, candidates, stride, height) },
            _ => unsafe { sad_x4_avg::<16>(source, source_stride, candidates, stride, height) },
        })
    }

    pub(crate) fn satd(self, a: &[u8], b: &[u8], stride: usize, width: usize) -> Option<u64> {
        if !matches!(width, 4 | 8 | 16) || stride < width {
            return None;
        }
        let extent = (width - 1).checked_mul(stride)?.checked_add(width)?;
        let a = a.get(..extent)?;
        let b = b.get(..extent)?;
        Some(unsafe { satd_square(a, b, stride, width) })
    }

    pub(crate) fn average_rows(
        self,
        out: &mut [u8],
        out_stride: usize,
        [a, b]: [&[u8]; 2],
        stride: usize,
        (width, height): (usize, usize),
    ) -> Option<()> {
        if !matches!(width, 4 | 8 | 16)
            || !(1..=16).contains(&height)
            || out_stride < width
            || stride < width
        {
            return None;
        }
        let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
        let out = out.get_mut(..extent(out_stride)?)?;
        let extent = extent(stride)?;
        let sources = [a.get(..extent)?, b.get(..extent)?];
        match width {
            4 => unsafe { average_rows::<4>(out, out_stride, sources, stride, height) },
            8 => unsafe { average_rows::<8>(out, out_stride, sources, stride, height) },
            _ => unsafe { average_rows::<16>(out, out_stride, sources, stride, height) },
        }
        Some(())
    }

    pub(crate) fn quarter_row(self, rows: [&[u8]; 4], columns: &mut [u32]) -> Option<()> {
        let samples = columns.len().checked_mul(4)?;
        if rows.iter().any(|row| row.len() != samples) {
            return None;
        }
        let whole = columns.len() / 8 * 8;
        let (columns, rest) = columns.split_at_mut_checked(whole)?;
        let [a, b, c, d] = rows.map(|row| row.split_at_checked(whole * 4));
        let ((a, e), (b, f), (c, g), (d, h)) = (a?, b?, c?, d?);
        unsafe { quarter_row([a, b, c, d], columns) };
        crate::kernels::quarter_row_scalar([e, f, g, h], rest).ok()
    }

    pub(crate) fn forward8(self, a: &[u8], b: &[u8], stride: usize) -> Option<[i32; 64]> {
        let extent = stride.checked_mul(7)?.checked_add(8)?;
        let a = a.get(..extent)?;
        let b = b.get(..extent)?;
        Some(unsafe { forward8(a, b, stride) })
    }

    pub(crate) fn satd4(self, a: &[u8; 16], b: &[u8; 16]) -> u64 {
        unsafe { satd4(a, b) }
    }

    pub(crate) fn ssd(self, a: &[u8], b: &[u8], stride: usize, width: usize) -> Option<u64> {
        if !matches!(width, 4 | 8 | 16) || stride < width {
            return None;
        }
        let extent = (width - 1).checked_mul(stride)?.checked_add(width)?;
        let a = a.get(..extent)?;
        let b = b.get(..extent)?;
        Some(unsafe { ssd_square(a, b, stride, width) })
    }
}

#[target_feature(enable = "avx2")]
unsafe fn average_rows<const W: usize>(
    out: &mut [u8],
    out_stride: usize,
    [a, b]: [&[u8]; 2],
    stride: usize,
    height: usize,
) {
    let (out, a, b) = (out.as_mut_ptr(), a.as_ptr(), b.as_ptr());
    for y in 0..height {
        unsafe {
            let mean = _mm_avg_epu8(
                rows(a.add(y * stride), 0, W, false),
                rows(b.add(y * stride), 0, W, false),
            );
            let out = out.add(y * out_stride);
            match W {
                4 => out.cast::<i32>().write_unaligned(_mm_cvtsi128_si32(mean)),
                8 => _mm_storel_epi64(out.cast(), mean),
                _ => _mm_storeu_si128(out.cast(), mean),
            }
        }
    }
}

/// Handles eight 4x4 blocks at a time: `columns` holds a multiple of eight
/// words, and each row four samples for each of them.
#[target_feature(enable = "avx2")]
unsafe fn quarter_row(rows: [&[u8]; 4], columns: &mut [u32]) {
    let ones = _mm256_set1_epi8(1);
    for (i, words) in columns.chunks_exact_mut(8).enumerate() {
        let pairs = |row: &[u8]| {
            let samples = unsafe { _mm256_loadu_si256(row.as_ptr().add(i * 32).cast()) };
            _mm256_maddubs_epi16(samples, ones)
        };
        let [a, b, c, d] = rows.map(pairs);
        let sums = _mm256_add_epi16(_mm256_add_epi16(a, b), _mm256_add_epi16(c, d));
        let sums = _mm256_madd_epi16(sums, _mm256_set1_epi16(1));
        let means = _mm256_srli_epi32::<4>(_mm256_add_epi32(sums, _mm256_set1_epi32(8)));
        let words = words.as_mut_ptr().cast();
        unsafe {
            let old = _mm256_srli_epi32::<8>(_mm256_loadu_si256(words));
            _mm256_storeu_si256(words, _mm256_or_si256(old, _mm256_slli_epi32::<24>(means)));
        }
    }
}

/// The transform of `transform8::forward_scalar`, eight 32-bit lanes at a
/// time.
#[target_feature(enable = "avx2")]
unsafe fn forward8(a: &[u8], b: &[u8], stride: usize) -> [i32; 64] {
    let row = |y: usize| {
        let (a, b) = unsafe {
            (
                _mm_loadl_epi64(a.as_ptr().add(y * stride).cast()),
                _mm_loadl_epi64(b.as_ptr().add(y * stride).cast()),
            )
        };
        _mm256_sub_epi32(_mm256_cvtepu8_epi32(a), _mm256_cvtepu8_epi32(b))
    };
    let rows = [
        row(0),
        row(1),
        row(2),
        row(3),
        row(4),
        row(5),
        row(6),
        row(7),
    ];
    let rows = forward8_pass(transpose8(forward8_pass(rows)));
    let mut out = [0i32; 64];
    for (out, row) in out.chunks_exact_mut(8).zip(rows) {
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), row) };
    }
    out
}

/// One pass of [`forward8`] over eight columns.
#[target_feature(enable = "avx2")]
fn forward8_pass(rows: [__m256i; 8]) -> [__m256i; 8] {
    let [x0, x1, x2, x3, x4, x5, x6, x7] = rows;
    let add = |a, b| _mm256_add_epi32(a, b);
    let sub = |a, b| _mm256_sub_epi32(a, b);
    let twice = |a| _mm256_slli_epi32::<1>(a);
    let four = |a| _mm256_slli_epi32::<2>(a);
    let eight = |a| _mm256_slli_epi32::<3>(a);
    let (s0, s1, s2, s3) = (add(x0, x7), add(x1, x6), add(x2, x5), add(x3, x4));
    let (d0, d1, d2, d3) = (sub(x0, x7), sub(x1, x6), sub(x2, x5), sub(x3, x4));
    let (a0, a1, a2, a3) = (add(s0, s3), add(s1, s2), sub(s0, s3), sub(s1, s2));
    let three = |a| add(a, twice(a));
    let ten = |a| add(eight(a), twice(a));
    let (t0, t1, t2, t3) = (three(d0), three(d1), three(d2), three(d3));
    [
        eight(add(a0, a1)),
        add(add(four(t0), ten(d1)), add(twice(t2), t3)),
        add(eight(a2), four(a3)),
        sub(ten(d0), add(add(t1, four(t2)), twice(t3))),
        eight(sub(a0, a1)),
        add(sub(twice(t0), four(t1)), add(t2, ten(d3))),
        sub(four(a2), eight(a3)),
        add(sub(t0, twice(t1)), sub(ten(d2), four(t3))),
    ]
}

#[target_feature(enable = "avx2")]
fn transpose8(rows: [__m256i; 8]) -> [__m256i; 8] {
    let [a, b, c, d, e, f, g, h] = rows;
    let pairs = |a, b| (_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b));
    let ((a, b), (c, d), (e, f), (g, h)) = (pairs(a, b), pairs(c, d), pairs(e, f), pairs(g, h));
    let quads = |a, b| (_mm256_unpacklo_epi64(a, b), _mm256_unpackhi_epi64(a, b));
    let ((a, b), (c, d), (e, f), (g, h)) = (quads(a, c), quads(b, d), quads(e, g), quads(f, h));
    let low = |a, b| _mm256_permute2x128_si256::<0x20>(a, b);
    let high = |a, b| _mm256_permute2x128_si256::<0x31>(a, b);
    [
        low(a, e),
        low(b, f),
        low(c, g),
        low(d, h),
        high(a, e),
        high(b, f),
        high(c, g),
        high(d, h),
    ]
}

/// The SATD of one 4x4 block with its 16 residuals in raster order, so
/// rows lie in the 64-bit groups of the register.
#[target_feature(enable = "avx2")]
unsafe fn satd4(a: &[u8; 16], b: &[u8; 16]) -> u64 {
    let (a, b) = unsafe {
        (
            _mm_loadu_si128(a.as_ptr().cast()),
            _mm_loadu_si128(b.as_ptr().cast()),
        )
    };
    let residual = _mm256_sub_epi16(_mm256_cvtepu8_epi16(a), _mm256_cvtepu8_epi16(b));
    let swapped = _mm256_shufflehi_epi16::<0xb1>(_mm256_shufflelo_epi16::<0xb1>(residual));
    let pairs = _mm256_blend_epi16::<0xaa>(
        _mm256_add_epi16(residual, swapped),
        _mm256_sub_epi16(residual, swapped),
    );
    let swapped = _mm256_shuffle_epi32::<0xb1>(pairs);
    let rows = _mm256_blend_epi16::<0xcc>(
        _mm256_add_epi16(pairs, swapped),
        _mm256_sub_epi16(pairs, swapped),
    );
    let swapped = _mm256_shuffle_epi32::<0x4e>(rows);
    let rows = _mm256_blend_epi32::<0xcc>(
        _mm256_add_epi16(rows, swapped),
        _mm256_sub_epi16(rows, swapped),
    );
    let swapped = _mm256_permute2x128_si256::<0x01>(rows, rows);
    let coefficients = _mm256_blend_epi32::<0xf0>(
        _mm256_add_epi16(rows, swapped),
        _mm256_sub_epi16(rows, swapped),
    );
    let sums = _mm256_madd_epi16(_mm256_abs_epi16(coefficients), _mm256_set1_epi16(1));
    let sums = _mm_add_epi32(
        _mm256_castsi256_si128(sums),
        _mm256_extracti128_si256::<1>(sums),
    );
    let sums = _mm_add_epi32(sums, _mm_shuffle_epi32::<0x4e>(sums));
    let sums = _mm_add_epi32(sums, _mm_shuffle_epi32::<0xb1>(sums));
    (_mm_cvtsi128_si32(sums) as u32 / 2).into()
}

#[target_feature(enable = "avx2")]
unsafe fn ssd_square(a: &[u8], b: &[u8], stride: usize, width: usize) -> u64 {
    let mut total = _mm256_setzero_si256();
    for y in 0..width {
        let offset = y * stride;
        let a = unsafe { load_row(a.as_ptr().add(offset), width) };
        let b = unsafe { load_row(b.as_ptr().add(offset), width) };
        let difference = _mm256_sub_epi16(a, b);
        total = _mm256_add_epi32(total, _mm256_madd_epi16(difference, difference));
    }
    let mut lanes = [0i32; 8];
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), total) };
    lanes.into_iter().map(|v| v as u64).sum()
}

#[target_feature(enable = "avx2")]
unsafe fn satd_square(a: &[u8], b: &[u8], stride: usize, width: usize) -> u64 {
    let mut total = _mm256_setzero_si256();
    for y in (0..width).step_by(4) {
        let mut rows = [_mm256_setzero_si256(); 4];
        for (j, row) in rows.iter_mut().enumerate() {
            let offset = (y + j) * stride;
            let a = unsafe { load_row(a.as_ptr().add(offset), width) };
            let b = unsafe { load_row(b.as_ptr().add(offset), width) };
            let residual = _mm256_sub_epi16(a, b);
            let swapped = _mm256_shufflelo_epi16::<0xb1>(residual);
            let swapped = _mm256_shufflehi_epi16::<0xb1>(swapped);
            let pairs = _mm256_blend_epi16::<0xaa>(
                _mm256_add_epi16(residual, swapped),
                _mm256_sub_epi16(residual, swapped),
            );
            let swapped = _mm256_shuffle_epi32::<0xb1>(pairs);
            *row = _mm256_blend_epi16::<0xcc>(
                _mm256_add_epi16(pairs, swapped),
                _mm256_sub_epi16(pairs, swapped),
            );
        }
        let [a, b, c, d] = rows;
        let p = _mm256_add_epi16(a, b);
        let q = _mm256_add_epi16(c, d);
        let r = _mm256_sub_epi16(a, b);
        let s = _mm256_sub_epi16(c, d);
        for coefficients in [
            _mm256_add_epi16(p, q),
            _mm256_sub_epi16(p, q),
            _mm256_sub_epi16(r, s),
            _mm256_add_epi16(r, s),
        ] {
            total = _mm256_add_epi32(
                total,
                _mm256_madd_epi16(_mm256_abs_epi16(coefficients), _mm256_set1_epi16(1)),
            );
        }
    }
    let mut lanes = [0i32; 8];
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), total) };
    lanes.into_iter().map(|v| v as u64).sum::<u64>() / 2
}

#[target_feature(enable = "avx2")]
unsafe fn load_row(ptr: *const u8, width: usize) -> __m256i {
    let bytes = match width {
        4 => _mm_cvtsi32_si128(unsafe { ptr.cast::<i32>().read_unaligned() }),
        8 => _mm_cvtsi64_si128(unsafe { ptr.cast::<i64>().read_unaligned() }),
        _ => unsafe { _mm_loadu_si128(ptr.cast()) },
    };
    _mm256_cvtepu8_epi16(bytes)
}

#[target_feature(enable = "avx2")]
unsafe fn sad16(a: &[u8; 16], b: &[u8; 16]) -> u64 {
    let a = unsafe { _mm_loadu_si128(a.as_ptr().cast()) };
    let b = unsafe { _mm_loadu_si128(b.as_ptr().cast()) };
    let sum = _mm_sad_epu8(a, b);
    _mm_cvtsi128_si64(sum) as u64 + _mm_extract_epi64::<1>(sum) as u64
}

#[target_feature(enable = "avx2")]
unsafe fn sad8(a: [u8; 8], b: [u8; 8]) -> u64 {
    let a = _mm_cvtsi64_si128(i64::from_le_bytes(a));
    let b = _mm_cvtsi64_si128(i64::from_le_bytes(b));
    _mm_cvtsi128_si64(_mm_sad_epu8(a, b)) as u64
}

#[target_feature(enable = "avx2")]
unsafe fn sad4(a: [u8; 4], b: [u8; 4]) -> u64 {
    let a = _mm_cvtsi32_si128(i32::from_le_bytes(a));
    let b = _mm_cvtsi32_si128(i32::from_le_bytes(b));
    _mm_cvtsi128_si64(_mm_sad_epu8(a, b)) as u64
}

#[target_feature(enable = "avx2")]
unsafe fn sad_x4<const W: usize>(
    source: &[u8],
    source_stride: usize,
    candidates: [&[u8]; 4],
    stride: usize,
    height: usize,
) -> [u64; 4] {
    let [a, b, c, d] = candidates.map(<[u8]>::as_ptr);
    let source = source.as_ptr();
    let [mut sa, mut sb, mut sc, mut sd] = [_mm_setzero_si128(); 4];
    let mut sum = |y: usize, paired: bool| {
        let s = unsafe { rows(source.add(y * source_stride), source_stride, W, paired) };
        let at = y * stride;
        let sad = |p: *const u8| _mm_sad_epu8(s, unsafe { rows(p.add(at), stride, W, paired) });
        sa = _mm_add_epi64(sa, sad(a));
        sb = _mm_add_epi64(sb, sad(b));
        sc = _mm_add_epi64(sc, sad(c));
        sd = _mm_add_epi64(sd, sad(d));
    };
    let mut y = 0;
    if W < 16 {
        while y + 1 < height {
            sum(y, true);
            y += 2;
        }
    }
    while y < height {
        sum(y, false);
        y += 1;
    }
    [sa, sb, sc, sd].map(|sum| _mm_cvtsi128_si64(sum) as u64 + _mm_extract_epi64::<1>(sum) as u64)
}

#[target_feature(enable = "avx2")]
unsafe fn sad_x4_avg<const W: usize>(
    source: &[u8],
    source_stride: usize,
    candidates: [[&[u8]; 2]; 4],
    stride: usize,
    height: usize,
) -> [u64; 4] {
    let [[a, e], [b, f], [c, g], [d, h]] = candidates.map(|pair| pair.map(<[u8]>::as_ptr));
    let source = source.as_ptr();
    let [mut sa, mut sb, mut sc, mut sd] = [_mm_setzero_si128(); 4];
    let mut sum = |y: usize, paired: bool| {
        let s = unsafe { rows(source.add(y * source_stride), source_stride, W, paired) };
        let at = y * stride;
        let mean = |p: *const u8, q: *const u8| {
            let p = unsafe { rows(p.add(at), stride, W, paired) };
            let q = unsafe { rows(q.add(at), stride, W, paired) };
            _mm_sad_epu8(s, _mm_avg_epu8(p, q))
        };
        sa = _mm_add_epi64(sa, mean(a, e));
        sb = _mm_add_epi64(sb, mean(b, f));
        sc = _mm_add_epi64(sc, mean(c, g));
        sd = _mm_add_epi64(sd, mean(d, h));
    };
    let mut y = 0;
    if W < 16 {
        while y + 1 < height {
            sum(y, true);
            y += 2;
        }
    }
    while y < height {
        sum(y, false);
        y += 1;
    }
    [sa, sb, sc, sd].map(|sum| _mm_cvtsi128_si64(sum) as u64 + _mm_extract_epi64::<1>(sum) as u64)
}

#[target_feature(enable = "avx2")]
unsafe fn rows(ptr: *const u8, stride: usize, width: usize, paired: bool) -> __m128i {
    let row = |ptr: *const u8| match width {
        4 => _mm_cvtsi32_si128(unsafe { ptr.cast::<i32>().read_unaligned() }),
        8 => unsafe { _mm_loadl_epi64(ptr.cast()) },
        _ => unsafe { _mm_loadu_si128(ptr.cast()) },
    };
    let first = row(ptr);
    if paired {
        _mm_unpacklo_epi64(first, row(unsafe { ptr.add(stride) }))
    } else {
        first
    }
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::{Area, Avx2};
    use std::ffi::c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    const READ_WRITE: i32 = 3;
    const PRIVATE_ANONYMOUS: i32 = 0x22;
    const GUARD: usize = 1 << 16;
    const DATA: usize = 2 * GUARD;

    struct Fence(*mut u8);

    impl Fence {
        fn new() -> Self {
            unsafe {
                let base = mmap(
                    std::ptr::null_mut(),
                    DATA + 2 * GUARD,
                    READ_WRITE,
                    PRIVATE_ANONYMOUS,
                    -1,
                    0,
                );
                assert!(base as isize != -1);
                let base = base.cast::<u8>();
                assert_eq!(mprotect(base.cast(), GUARD, 0), 0);
                assert_eq!(mprotect(base.add(GUARD + DATA).cast(), GUARD, 0), 0);
                Fence(base.add(GUARD))
            }
        }

        fn fill(&mut self, mut sample: impl FnMut() -> u8) {
            for v in unsafe { std::slice::from_raw_parts_mut(self.0, DATA) } {
                *v = sample();
            }
        }

        fn tail(&self, len: usize) -> &[u8] {
            assert!(len <= DATA);
            unsafe { std::slice::from_raw_parts(self.0.add(DATA - len), len) }
        }

        fn tail_mut(&mut self, len: usize) -> &mut [u8] {
            assert!(len <= DATA);
            unsafe { std::slice::from_raw_parts_mut(self.0.add(DATA - len), len) }
        }

        fn head_mut(&mut self, len: usize) -> &mut [u8] {
            assert!(len <= DATA);
            unsafe { std::slice::from_raw_parts_mut(self.0, len) }
        }

        fn head(&self, len: usize) -> &[u8] {
            assert!(len <= DATA);
            unsafe { std::slice::from_raw_parts(self.0, len) }
        }

        fn words(&mut self, tail: bool) -> &mut [i32; 16] {
            let at = if tail {
                DATA - size_of::<[i32; 16]>()
            } else {
                0
            };
            unsafe { &mut *self.0.add(at).cast() }
        }
    }

    impl Drop for Fence {
        fn drop(&mut self) {
            unsafe { munmap(self.0.sub(GUARD).cast(), DATA + 2 * GUARD) };
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            (self.next() >> 16) % n
        }
    }

    /// `rows` with the residual of `levels` added, from the scalar inverse
    /// transform.
    fn reconstructed(
        levels: &[i32; 16],
        scale: &[i32; 16],
        dc: Option<i32>,
        rows: [u32; 4],
    ) -> Option<[u32; 4]> {
        let mut scaled: [i32; 16] = std::array::from_fn(|i| levels[i].wrapping_mul(scale[i]));
        if scaled.iter().any(|&c| i16::try_from(c).is_err()) {
            return None;
        }
        if let Some(dc) = dc {
            scaled[0] = dc;
        }
        if scaled == [0; 16] {
            return Some(rows);
        }
        let residual = crate::transform::inverse_scalar(scaled)?;
        let mut samples = rows.map(u32::to_ne_bytes);
        for (sample, r) in samples.as_flattened_mut().iter_mut().zip(residual) {
            *sample = (i32::from(*sample) + ((r + 32) >> 6)).clamp(0, 255) as u8;
        }
        Some(samples.map(u32::from_ne_bytes))
    }

    fn naive(s: &[u8], ss: usize, c: &[u8], cs: usize, w: usize, h: usize) -> u64 {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (y, x)))
            .map(|(y, x)| u64::from(s[y * ss + x].abs_diff(c[y * cs + x])))
            .sum()
    }

    fn averaged(s: &[u8], ss: usize, [a, b]: [&[u8]; 2], cs: usize, w: usize, h: usize) -> u64 {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (y, x)))
            .map(|(y, x)| {
                let mean = (u16::from(a[y * cs + x]) + u16::from(b[y * cs + x]) + 1) >> 1;
                u64::from(s[y * ss + x].abs_diff(mean as u8))
            })
            .sum()
    }

    fn extent(h: usize, stride: usize, w: usize) -> Option<usize> {
        h.checked_sub(1)?.checked_mul(stride)?.checked_add(w)
    }

    fn avx2() -> Option<Avx2> {
        let simd = Avx2::detect();
        assert!(
            simd.is_some() || std::env::var_os("CI").is_none(),
            "CI hosts must run the AVX2 four-candidate SAD tests"
        );
        simd
    }

    /// The key of one vector as the search defines it, 0 outside the range of
    /// the level, or none when its block leaves the planes or its score or
    /// rate the key.
    fn probed(area: &Area<'_>, vector: [i32; 2]) -> Option<u64> {
        let (w, h) = area.shape;
        let [column, row] = [0, 1].map(|k| {
            (i64::from(area.origin[k]) + i64::from(vector[k] >> 2)).clamp(0, area.last[k].into())
                as usize
        });
        let [x, y] = vector;
        let at = row.checked_mul(area.stride)?.checked_add(column)?;
        let [a, b] = &area.starts[(x & 3 | (y & 3) << 2) as usize];
        let block = |start: usize| {
            let block = area.planes.get(start.checked_add(at)?..)?;
            (block.len() >= extent(h, area.stride, w)?).then_some(block)
        };
        let blocks = [block(a.start)?, block(b.start)?];
        if !(-8192..8192).contains(&x) || !(-2048..2048).contains(&y) {
            return Some(0);
        }
        let mut rate = 0;
        for k in 0..2 {
            let magnitude = vector[k].abs_diff(area.predictor[k]) as usize;
            rate += u64::from(area.rates[k][magnitude.min(9)]);
            let (mut rest, mut order) = (magnitude.saturating_sub(9), 3);
            while rest >= 1 << order {
                rest -= 1 << order;
                order += 1;
                rate += 2 * 256;
            }
        }
        let cost = (area.weight * rate + 11585 / 2) / 11585;
        let score = cost + averaged(area.source, area.source_stride, blocks, area.stride, w, h);
        let vector = ((x + 8192) as u64) << 12 | (y + 2048) as u64;
        (score < (1 << 19) - 1 && rate < 1 << 19).then_some(!(score << 45 | rate << 26 | vector))
    }

    /// Compares both kernels with [`probed`] for these vectors, and gives
    /// whether they were admitted.
    fn compare_probes(simd: Avx2, area: Area<'_>, vectors: [[i32; 2]; 4], held: [u64; 2]) -> bool {
        let want: Option<Vec<u64>> = vectors.iter().map(|&v| probed(&area, v)).collect();
        let probes = simd.probes(area).unwrap();
        let columns = vectors.map(|[x, _]| x);
        let rows = vectors.map(|[_, y]| y);
        assert_eq!(probes.keys([columns, rows]).map(Vec::from), want);
        let [ox, oy] = vectors[0];
        for step in [1, 2, 4] {
            let points = [
                [[2, -2, 1, -1], [0, 0, 2, 2]],
                [[1, -1, 0, 0], [0, 0, 1, -1]],
                [[0; 4], [1, 0, -1, -2]],
            ];
            for points in [&points[..], &points[..1], &[]] {
                let want: Option<Vec<u64>> = points
                    .iter()
                    .flat_map(|[xs, ys]| {
                        (0..4).map(move |k| [ox + xs[k] * step, oy + ys[k] * step])
                    })
                    .map(|v| probed(&area, v))
                    .collect();
                let mut ranked = held;
                let most = probes.ring([ox, oy], step, points, &mut ranked);
                assert_eq!(
                    most,
                    want.as_ref()
                        .map(|keys| keys.iter().copied().max().unwrap_or(0))
                );
                let mut all = want.unwrap_or_default();
                all.extend(held);
                all.sort_unstable();
                all.dedup();
                let mut best = all.into_iter().rev().chain([0, 0]);
                assert_eq!(ranked, [best.next().unwrap(), best.next().unwrap()]);
            }
        }
        want.is_some()
    }

    #[test]
    fn search_probes_read_only_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let (mut source, mut planes) = (Fence::new(), Fence::new());
        source.fill(|| rng.next() as u8);
        planes.fill(|| rng.next() as u8);
        let rates: [[u32; 10]; 2] =
            std::array::from_fn(|_| std::array::from_fn(|_| rng.below(4000) as u32));
        let (mut admitted, mut refused) = (0, 0);
        for w in [4, 8, 16] {
            for h in 1..=16 {
                for stride in [w, w + 1, w + 13, 128, 1024] {
                    for (tail, short) in [(true, 0), (false, 0), (true, 1), (false, 1)] {
                        let last = [rng.below(40) as i32, rng.below(5) as i32];
                        let most = rng.below(600) as usize;
                        let mut starts: [[std::ops::Range<usize>; 2]; 16] =
                            std::array::from_fn(|_| {
                                [0, 1].map(|_| rng.below(most as u64 + 1) as usize..usize::MAX)
                            });
                        // Positions with one plane, and the furthest start in
                        // either plane.
                        for k in [0, 2, 8] {
                            starts[k][1] = starts[k][0].clone();
                        }
                        starts[5][(rng.next() >> 40) as usize & 1].start = most;
                        let furthest = most + last[1] as usize * stride + last[0] as usize;
                        let len = furthest + extent(h, stride, w).unwrap() - short;
                        let source_stride = w + rng.below(9) as usize;
                        let source_len = extent(h, source_stride, w).unwrap();
                        let area = Area {
                            source: if tail {
                                source.tail(source_len)
                            } else {
                                source.head(source_len)
                            },
                            source_stride,
                            planes: if tail {
                                planes.tail(len)
                            } else {
                                planes.head(len)
                            },
                            stride,
                            shape: (w, h),
                            starts: &starts,
                            origin: [rng.below(60) as i32, rng.below(9) as i32],
                            last,
                            predictor: [rng.below(90) as i32 - 45, rng.below(90) as i32 - 45],
                            rates: [&rates[0], &rates[1]],
                            weight: rng.below(3000),
                        };
                        let past = |k: usize| 4 * (area.last[k] - area.origin[k]) + 5;
                        assert_eq!(
                            compare_probes(simd, area, [[past(0), past(1)]; 4], [0; 2]),
                            short == 0
                        );
                        for _ in 0..12 {
                            let vectors = std::array::from_fn(|_| {
                                [rng.below(500) as i32 - 250, rng.below(120) as i32 - 60]
                            });
                            if compare_probes(simd, area, vectors, [0; 2]) {
                                admitted += 1;
                            } else {
                                refused += 1;
                            }
                        }
                        let source = &area.source[1..];
                        assert!(simd.probes(Area { source, ..area }).is_none());
                    }
                }
            }
        }
        assert!(admitted > 5_000 && refused > 50, "{admitted} {refused}");
    }

    #[test]
    fn search_probes_match_the_scalar_keys_over_every_rate_and_weight() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x0fed_cba9_8765_4321);
        let source: Vec<u8> = (0..256).map(|_| rng.next() as u8).collect();
        let planes: Vec<u8> = (0..4096).map(|_| rng.next() as u8).collect();
        let starts: [[std::ops::Range<usize>; 2]; 16] =
            std::array::from_fn(|k| [k * 64..4096, (k & 3) * 64..4096]);
        let row = |rng: &mut Rng, most: u64| -> [u32; 10] {
            std::array::from_fn(|_| rng.below(most) as u32)
        };
        let mut area = Area {
            source: &source,
            source_stride: 16,
            planes: &planes,
            stride: 64,
            shape: (16, 16),
            starts: &starts,
            origin: [16, 4],
            last: [40, 12],
            predictor: [0; 2],
            rates: [&[0; 10]; 2],
            weight: 0,
        };
        let rates = [row(&mut rng, 5000), row(&mut rng, 5000)];
        area.rates = [&rates[0], &rates[1]];
        area.weight = 700;
        for predictor in [[-8192, -2048], [8191, 2047], [0, 0], [-37, 90]] {
            area.predictor = predictor;
            for x in (-8200..8200).step_by(4) {
                let y = x / 4;
                assert!(compare_probes(
                    simd,
                    area,
                    [[x, y], [x + 1, y + 1], [x + 2, -y], [x + 3, 0]],
                    [0; 2],
                ));
            }
        }
        // Costs on both sides of a rounding step, of the greatest score and
        // of 32 bits.
        let (mut admitted, mut refused, mut steps) = (0, 0, 0);
        for _ in 0..60_000 {
            let bits = rng.below(33);
            let rates = [row(&mut rng, 1 << bits), row(&mut rng, 1 << bits)];
            let predictor = [
                rng.below(16384) as i32 - 8192,
                rng.below(4096) as i32 - 2048,
            ];
            let mut vectors: [[i32; 2]; 4] =
                std::array::from_fn(|_| predictor.map(|v| v + rng.below(24) as i32 - 12));
            vectors[0] = predictor;
            let rate = u64::from(rates[0][0]) + u64::from(rates[1][0]);
            let size = 1 + rng.below(20);
            let edge = 11584 * rng.below(2);
            let weight = match rng.below(16) {
                0 => (0..11585)
                    .find(|weight| (weight * rate + 11585 / 2) % 11585 == edge)
                    .unwrap_or(1),
                1..4 => rng.below(1 << 30),
                4..8 => (11585 << 19) / rate.max(1) + rng.below(5),
                _ => rng.below(1 << size),
            };
            let area = Area {
                predictor,
                rates: [&rates[0], &rates[1]],
                weight: weight.min((1 << 30) - 1),
                ..area
            };
            steps += u64::from((area.weight * rate + 11585 / 2) % 11585 % 11584 == 0);
            let mut held = [rng.next() | 1 << 60, rng.next() & ((1 << 60) - 1)];
            if let Some(key) = probed(&area, vectors[0]).filter(|&key| key > 0) {
                held = [[key, 0], [key, key - 1], [u64::MAX, key], held][rng.below(4) as usize];
            }
            if compare_probes(simd, area, vectors, held) {
                admitted += 1;
            } else {
                refused += 1;
            }
        }
        assert!(
            admitted > 10_000 && refused > 10_000,
            "{admitted} {refused}"
        );
        assert!(steps > 1_000, "{steps}");
    }

    #[test]
    fn search_probes_admit_only_sizes_that_fit_their_lanes() {
        let Some(simd) = avx2() else {
            return;
        };
        let fence = Fence::new();
        let samples = fence.tail(4096);
        let starts: [[std::ops::Range<usize>; 2]; 16] = std::array::from_fn(|_| [0..1, 0..1]);
        let rates = [100; 10];
        let area = Area {
            source: samples,
            source_stride: 16,
            planes: samples,
            stride: 32,
            shape: (16, 1),
            starts: &starts,
            origin: [0; 2],
            last: [16, 100],
            predictor: [0; 2],
            rates: [&rates; 2],
            weight: 5,
        };
        for w in 0..=20 {
            for h in 0..=18 {
                let admitted = matches!(w, 4 | 8 | 16) && (1..=16).contains(&h);
                let area = Area {
                    shape: (w, h),
                    ..area
                };
                assert_eq!(simd.probes(area).is_some(), admitted, "{w}x{h}");
            }
        }
        let widest = i32::MAX as usize;
        for (area, admitted) in [
            (area, true),
            (
                Area {
                    source_stride: 15,
                    ..area
                },
                false,
            ),
            (Area { stride: 15, ..area }, false),
            (
                Area {
                    source_stride: usize::MAX,
                    ..area
                },
                true,
            ),
            (
                Area {
                    source_stride: usize::MAX,
                    shape: (16, 2),
                    ..area
                },
                false,
            ),
            (
                Area {
                    source_stride: usize::MAX,
                    shape: (16, 16),
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: usize::MAX,
                    last: [0, 1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: usize::MAX,
                    last: [0, 2],
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: usize::MAX,
                    last: [0, 0],
                    ..area
                },
                true,
            ),
            (
                Area {
                    stride: usize::MAX,
                    last: [0, 0],
                    shape: (16, 3),
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: widest,
                    last: [0, 1],
                    ..area
                },
                true,
            ),
            (
                Area {
                    stride: widest,
                    last: [1, 1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: widest + 1,
                    last: [0, 1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    stride: (1 << 32) + 32,
                    last: [0, 1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    planes: &samples[..16],
                    ..area
                },
                true,
            ),
            (
                Area {
                    planes: &samples[..15],
                    ..area
                },
                false,
            ),
            (
                Area {
                    source: &samples[..16],
                    ..area
                },
                true,
            ),
            (
                Area {
                    source: &samples[..15],
                    ..area
                },
                false,
            ),
            (
                Area {
                    last: [-1, 0],
                    ..area
                },
                false,
            ),
            (
                Area {
                    last: [0, -1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    origin: [-1, 0],
                    ..area
                },
                false,
            ),
            (
                Area {
                    origin: [0, -1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    origin: [1 << 24; 2],
                    ..area
                },
                true,
            ),
            (
                Area {
                    origin: [(1 << 24) + 1, 0],
                    ..area
                },
                false,
            ),
            (
                Area {
                    origin: [0, (1 << 24) + 1],
                    ..area
                },
                false,
            ),
            (
                Area {
                    predictor: [-8192, -2048],
                    ..area
                },
                true,
            ),
            (
                Area {
                    predictor: [8191, 2047],
                    ..area
                },
                true,
            ),
            (
                Area {
                    predictor: [-8193, 0],
                    ..area
                },
                false,
            ),
            (
                Area {
                    predictor: [8192, 0],
                    ..area
                },
                false,
            ),
            (
                Area {
                    predictor: [0, -2049],
                    ..area
                },
                false,
            ),
            (
                Area {
                    predictor: [0, 2048],
                    ..area
                },
                false,
            ),
            (
                Area {
                    weight: (1 << 30) - 1,
                    ..area
                },
                true,
            ),
            (
                Area {
                    weight: 1 << 30,
                    ..area
                },
                false,
            ),
        ] {
            assert_eq!(simd.probes(area).is_some(), admitted, "{:?}", area.shape);
            if admitted {
                for v in [[0, 0], [0, 4], [64, 0], [-9000, 7], [i32::MAX, i32::MIN]] {
                    let probes = simd.probes(area).unwrap();
                    let want = probed(&area, v).map(|key| [key; 4]);
                    assert_eq!(probes.keys(v.map(|v| [v; 4])), want);
                }
            }
        }
        for far in 0..2 {
            let starts: [[std::ops::Range<usize>; 2]; 16] = std::array::from_fn(|k| {
                let mut starts = [0; 2].map(|_| usize::from(k > 7) * 9..99);
                starts[far] = usize::MAX - 8..usize::MAX;
                starts
            });
            let area = Area {
                starts: &starts,
                ..area
            };
            let probes = simd.probes(area).unwrap();
            for v in [[0, 0], [64, 4], [3, 3], [40, 2]] {
                assert_eq!(probes.keys(v.map(|v| [v; 4])), None);
            }
        }
    }

    #[test]
    fn search_probes_refuse_only_values_past_their_fields() {
        let Some(simd) = avx2() else {
            return;
        };
        let (source, planes) = ([255; 256], [0; 1024]);
        let starts: [[std::ops::Range<usize>; 2]; 16] = std::array::from_fn(|_| [0..1, 0..1]);
        let sad = 255 * 256;
        let field = (1 << 19) - 1;
        // A weight of one unit makes the cost the rate.
        for (rates, weight, admitted) in [
            ([field - 1 - sad, 0], 11585, true),
            ([field - sad, 0], 11585, false),
            ([0, field - 1 - sad], 11585, true),
            ([0, field - sad], 11585, false),
            ([field - 100, 100], 0, true),
            ([field - 100, 101], 0, false),
            ([u32::MAX, 1], 0, false),
            ([1, u32::MAX], 0, false),
            ([u32::MAX - 99, 300], 5, false),
            ([300, u32::MAX - 99], 5, false),
            ([1 << 31, 1 << 31], 5, false),
        ] {
            let rows = rates.map(|rate| [rate; 10]);
            let area = Area {
                source: &source,
                source_stride: 16,
                planes: &planes,
                stride: 32,
                shape: (16, 16),
                starts: &starts,
                origin: [0; 2],
                last: [0; 2],
                predictor: [0; 2],
                rates: [&rows[0], &rows[1]],
                weight,
            };
            assert_eq!(
                compare_probes(simd, area, [[0; 2]; 4], [0; 2]),
                admitted,
                "{rates:?}"
            );
        }
    }

    #[test]
    fn four_candidate_sad_reads_only_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut fences: Vec<Fence> = (0..5).map(|_| Fence::new()).collect();
        let mut admitted_calls = 0;
        for round in 0..3 {
            for (k, fence) in fences.iter_mut().enumerate() {
                match round {
                    0 => fence.fill(|| 0),
                    1 => fence.fill(|| if k == 0 { 255 } else { 0 }),
                    _ => fence.fill(|| rng.next() as u8),
                }
            }
            for w in 0..=20 {
                for h in 0..=18 {
                    for sd in [0, 1, 7, 64, 2048] {
                        for cd in [0, 1, 7, 64, 2048] {
                            let (ss, cs) = (w + sd, w + cd);
                            let (Some(se), Some(ce)) = (extent(h, ss, w), extent(h, cs, w)) else {
                                continue;
                            };
                            for delta in [-1isize, 0, 1] {
                                for tail in [true, false] {
                                    for short in 0..5 {
                                        if delta == 0 && short > 0 {
                                            break;
                                        }
                                        let lens: Option<Vec<usize>> = (0..5)
                                            .map(|i| {
                                                let e = if i == 0 { se } else { ce };
                                                if i == short {
                                                    e.checked_add_signed(delta)
                                                } else {
                                                    Some(e)
                                                }
                                            })
                                            .collect();
                                        let Some(lens) = lens else { continue };
                                        if lens.iter().any(|&l| l > DATA) {
                                            continue;
                                        }
                                        let pick = |i: usize| {
                                            if tail {
                                                fences[i].tail(lens[i])
                                            } else {
                                                fences[i].head(lens[i])
                                            }
                                        };
                                        let source = pick(0);
                                        let candidates = [pick(1), pick(2), pick(3), pick(4)];
                                        let ok = matches!(w, 4 | 8 | 16)
                                            && (1..=16).contains(&h)
                                            && source.len() >= se
                                            && candidates.iter().all(|c| c.len() >= ce);
                                        let want = ok.then(|| {
                                            candidates.map(|c| naive(source, ss, c, cs, w, h))
                                        });
                                        assert_eq!(
                                            simd.sad_x4(source, ss, candidates, cs, (w, h)),
                                            want,
                                            "{w}x{h} strides {ss} {cs} lengths {lens:?}"
                                        );
                                        admitted_calls += usize::from(ok);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(admitted_calls > 10_000);
    }

    #[test]
    fn four_candidate_sad_rejects_overflowing_and_oversized_strides() {
        let Some(simd) = avx2() else {
            return;
        };
        let fence = Fence::new();
        let s = fence.tail(16 * 16);
        for h in 1..=16 {
            for stride in [
                usize::MAX,
                usize::MAX / 2 + 1,
                usize::MAX / 15 + 1,
                usize::MAX / (h.max(2) - 1),
                1 << 40,
                s.len(),
            ] {
                for w in [4, 8, 16] {
                    let fits = extent(h, stride, w).is_some_and(|e| e <= s.len());
                    let want = fits.then(|| [s; 4].map(|c| naive(s, stride, c, stride, w, h)));
                    assert_eq!(simd.sad_x4(s, stride, [s; 4], stride, (w, h)), want);
                    assert_eq!(simd.sad_x4(s, w, [s; 4], stride, (w, h)), want);
                    assert_eq!(simd.sad_x4(s, stride, [s; 4], w, (w, h)), want);
                }
            }
        }
    }

    #[test]
    fn four_candidate_sad_handles_plane_tails_alignments_and_maximum_sums() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut planes: Vec<Fence> = (0..5).map(|_| Fence::new()).collect();
        for plane in &mut planes {
            plane.fill(|| rng.next() as u8);
        }
        for stride in [80, 21, 1984, 4095] {
            for (w, h) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
                let ext = extent(h, stride, w).unwrap();
                for align in 0..64 {
                    let source = &planes[0].tail(ext + align)[..ext];
                    let candidates =
                        [1, 2, 3, 4].map(|i| &planes[i].tail(ext + align * i % 64)[..ext]);
                    let want = candidates.map(|c| naive(source, stride, c, stride, w, h));
                    assert_eq!(
                        simd.sad_x4(source, stride, candidates, stride, (w, h)),
                        Some(want)
                    );
                }
            }
        }
        let high = [255u8; 16 * 16];
        let low = [0u8; 16 * 16];
        for (w, h) in [
            (16, 16),
            (8, 16),
            (4, 16),
            (16, 1),
            (4, 1),
            (8, 15),
            (4, 15),
        ] {
            let most = (w * h * 255) as u64;
            assert_eq!(
                simd.sad_x4(&high, 16, [&low, &high, &low, &high], 16, (w, h)),
                Some([most, 0, most, 0])
            );
            assert_eq!(
                simd.sad_x4(&low, 16, [&high; 4], 16, (w, h)),
                Some([most; 4])
            );
        }
    }

    #[test]
    fn four_candidate_sad_equals_row_sad_sums() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(7);
        let mut buffer = vec![0u8; 16 * 4096];
        for _ in 0..5_000 {
            for v in buffer.iter_mut() {
                *v = rng.next() as u8;
            }
            let w = [4, 8, 16][(rng.next() % 3) as usize];
            let h = 1 + (rng.next() % 16) as usize;
            let ss = w + (rng.next() % 40) as usize;
            let cs = w + (rng.next() % 40) as usize;
            let se = extent(h, ss, w).unwrap();
            let ce = extent(h, cs, w).unwrap();
            let offsets = [0, 1, 2, 3].map(|_| (rng.next() % 2048) as usize);
            let source = &buffer[(rng.next() % 512) as usize..][..se];
            let candidates = offsets.map(|o| &buffer[o..o + ce]);
            let rows = candidates.map(|c| {
                (0..h)
                    .map(|y| simd.sad(&source[y * ss..y * ss + w], &c[y * cs..y * cs + w]))
                    .sum::<u64>()
            });
            assert_eq!(simd.sad_x4(source, ss, candidates, cs, (w, h)), Some(rows));
        }
    }

    #[test]
    fn averaged_four_candidate_sad_reads_only_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x6a09_e667_f3bc_c908);
        let mut fences: Vec<Fence> = (0..9).map(|_| Fence::new()).collect();
        let mut admitted_calls = 0;
        for round in 0..3 {
            for (k, fence) in fences.iter_mut().enumerate() {
                match round {
                    0 => fence.fill(|| 0),
                    1 => fence.fill(|| if k % 2 == 0 { 255 } else { 0 }),
                    _ => fence.fill(|| rng.next() as u8),
                }
            }
            for w in 0..=20 {
                for h in 0..=18 {
                    for sd in [0, 1, 64] {
                        for cd in [0, 7, 2048] {
                            let (ss, cs) = (w + sd, w + cd);
                            let (Some(se), Some(ce)) = (extent(h, ss, w), extent(h, cs, w)) else {
                                continue;
                            };
                            for tail in [true, false] {
                                for short in 0..10 {
                                    let lens: Vec<usize> = (0..9)
                                        .map(|i| {
                                            let e = if i == 0 { se } else { ce };
                                            e - usize::from(i == short && e > 0)
                                        })
                                        .collect();
                                    if lens.iter().any(|&l| l > DATA) {
                                        continue;
                                    }
                                    let pick = |i: usize| {
                                        if tail {
                                            fences[i].tail(lens[i])
                                        } else {
                                            fences[i].head(lens[i])
                                        }
                                    };
                                    let source = pick(0);
                                    let candidates = [1, 3, 5, 7].map(|i| [pick(i), pick(i + 1)]);
                                    let ok = matches!(w, 4 | 8 | 16)
                                        && (1..=16).contains(&h)
                                        && source.len() >= se
                                        && candidates.iter().flatten().all(|c| c.len() >= ce);
                                    let want = ok.then(|| {
                                        candidates.map(|pair| averaged(source, ss, pair, cs, w, h))
                                    });
                                    assert_eq!(
                                        simd.sad_x4_avg(source, ss, candidates, cs, (w, h)),
                                        want,
                                        "{w}x{h} strides {ss} {cs} lengths {lens:?}"
                                    );
                                    admitted_calls += usize::from(ok);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(admitted_calls > 1_000);
    }

    #[test]
    fn averaged_four_candidate_sad_rejects_overflowing_strides_and_rounds_up() {
        let Some(simd) = avx2() else {
            return;
        };
        let fence = Fence::new();
        let s = fence.tail(16 * 16);
        for h in 1..=16 {
            for stride in [
                usize::MAX,
                usize::MAX / 2 + 1,
                usize::MAX / (h.max(2) - 1),
                1 << 40,
            ] {
                for w in [4, 8, 16] {
                    let fits = extent(h, stride, w).is_some_and(|e| e <= s.len());
                    let want =
                        fits.then(|| [[s, s]; 4].map(|p| averaged(s, stride, p, stride, w, h)));
                    assert_eq!(
                        simd.sad_x4_avg(s, stride, [[s, s]; 4], stride, (w, h)),
                        want
                    );
                    assert_eq!(simd.sad_x4_avg(s, w, [[s, s]; 4], stride, (w, h)), want);
                }
            }
        }
        let high = [255u8; 16 * 16];
        let low = [0u8; 16 * 16];
        let odd = [1u8; 16 * 16];
        for (w, h) in [
            (16, 16),
            (8, 16),
            (4, 16),
            (16, 1),
            (4, 1),
            (8, 15),
            (4, 15),
        ] {
            let most = (w * h * 255) as u64;
            let half = (w * h * 128) as u64;
            let pairs = [
                [&high[..], &high[..]],
                [&low, &low],
                [&high, &low],
                [&low, &odd],
            ];
            assert_eq!(
                simd.sad_x4_avg(&low, 16, pairs, 16, (w, h)),
                Some([most, 0, half, (w * h) as u64])
            );
            assert_eq!(
                simd.sad_x4_avg(&high, 16, pairs, 16, (w, h)),
                Some([0, most, most - half, most - (w * h) as u64])
            );
        }
    }

    #[test]
    fn averaged_four_candidate_sad_equals_plain_sad_of_the_averaged_rows() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(11);
        let mut buffer = vec![0u8; 16 * 4096];
        for _ in 0..5_000 {
            for v in buffer.iter_mut() {
                *v = rng.next() as u8;
            }
            let w = [4, 8, 16][(rng.next() % 3) as usize];
            let h = 1 + (rng.next() % 16) as usize;
            let ss = w + (rng.next() % 40) as usize;
            let cs = w + (rng.next() % 40) as usize;
            let se = extent(h, ss, w).unwrap();
            let ce = extent(h, cs, w).unwrap();
            let source = &buffer[(rng.next() % 512) as usize..][..se];
            let pairs = [0, 1, 2, 3].map(|_| {
                [0, 1].map(|_| {
                    let o = (rng.next() % 2048) as usize;
                    &buffer[o..o + ce]
                })
            });
            let means = pairs.map(|[a, b]| {
                a.iter()
                    .zip(b)
                    .map(|(&a, &b)| ((u16::from(a) + u16::from(b) + 1) >> 1) as u8)
                    .collect::<Vec<u8>>()
            });
            let plain = simd.sad_x4(
                source,
                ss,
                [&means[0][..], &means[1], &means[2], &means[3]],
                cs,
                (w, h),
            );
            assert_eq!(simd.sad_x4_avg(source, ss, pairs, cs, (w, h)), plain);
        }
    }

    #[test]
    fn block_forwards_read_only_checked_extents_next_to_guard_pages() {
        use crate::transform::{Forward, forward_four_scalar};
        type Check = fn(Avx2, &[u8], &[u8], usize, usize);
        let Some(simd) = avx2() else {
            return;
        };
        fn check<const W: usize>(simd: Avx2, a: &[u8], b: &[u8], at: usize, stride: usize) {
            let mut want = [Forward::ZERO; 4];
            let mut out = [Forward::ZERO; 4];
            let scalar = forward_four_scalar::<W>(a, b, at, stride, &mut want).ok();
            assert_eq!(simd.forward_four::<W>(a, b, at, stride, &mut out), scalar);
            if scalar.is_some() {
                assert_eq!(
                    out.map(|f| *f.coefficients()),
                    want.map(|f| *f.coefficients())
                );
            }
        }
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut source = Fence::new();
        let mut predicted = Fence::new();
        for round in 0..3 {
            source.fill(|| if round == 1 { 255 } else { rng.next() as u8 });
            predicted.fill(|| if round == 1 { 0 } else { rng.next() as u8 });
            for stride in 0..=40 {
                for at in [0, 1, 7, 31] {
                    for (width, check) in [(8, check::<8> as Check), (16, check::<16>)] {
                        let len = at + (64 / width - 1) * stride + width;
                        let (a, b) = (source.tail(len), predicted.tail(len));
                        check(simd, a, b, at, stride);
                        check(simd, source.head(len), predicted.head(len), at, stride);
                        check(simd, source.tail(len - 1), b, at, stride);
                        check(simd, a, predicted.tail(len - 1), at, stride);
                    }
                }
            }
        }
        let (a, b) = (source.tail(400), predicted.tail(400));
        let mut out = [Forward::ZERO; 4];
        assert_eq!(simd.forward_four::<4>(a, b, 0, 16, &mut out), None);
        assert_eq!(
            simd.forward_four::<16>(a, b, usize::MAX, 16, &mut out),
            None
        );
        assert_eq!(
            simd.forward_four::<16>(a, b, 0, usize::MAX / 2, &mut out),
            None
        );
    }

    #[test]
    fn quarter_rows_stay_in_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x6a09_e667_f3bc_c909);
        let mut fences: Vec<Fence> = (0..5).map(|_| Fence::new()).collect();
        for extreme in [Some(0), Some(255), None] {
            for blocks in 0..=70 {
                for short in 0..5 {
                    for tail in [true, false] {
                        for fence in &mut fences {
                            fence.fill(|| extreme.unwrap_or_else(|| rng.next() as u8));
                        }
                        let (last, sources) = fences.split_last_mut().unwrap();
                        let rows: [&[u8]; 4] = std::array::from_fn(|k| {
                            let len = (blocks * 4usize).saturating_sub(usize::from(short == k));
                            if tail {
                                sources[k].tail(len)
                            } else {
                                sources[k].head(len)
                            }
                        });
                        let bytes = if tail {
                            last.tail_mut(blocks * 4)
                        } else {
                            last.head_mut(blocks * 4)
                        };
                        let (before, columns, after) = unsafe { bytes.align_to_mut::<u32>() };
                        assert!(before.is_empty() && after.is_empty());
                        let mut want = columns.to_vec();
                        let scalar = crate::kernels::quarter_row_scalar(rows, &mut want);
                        assert_eq!(simd.quarter_row(rows, columns), scalar.ok());
                        assert_eq!(columns, want, "{blocks} {short} {tail}");
                    }
                }
            }
        }
    }

    #[test]
    fn forward_transforms_stay_in_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x9b05_688c_2b3e_6c1f);
        let (mut a, mut b) = (Fence::new(), Fence::new());
        for (first, second) in [
            (Some(0), Some(255)),
            (Some(255), Some(0)),
            (None, Some(0)),
            (None, None),
        ] {
            for stride in (0..=24).chain([61, 400]) {
                a.fill(|| first.unwrap_or_else(|| rng.next() as u8));
                b.fill(|| second.unwrap_or_else(|| rng.next() as u8));
                let extent = 7 * stride + 8;
                for (a, b) in [
                    (a.tail(extent), b.tail(extent)),
                    (a.head(extent), b.head(extent)),
                ] {
                    let want = crate::transform8::forward_scalar(a, b, stride);
                    assert_eq!(simd.forward8(a, b, stride), want.ok(), "{stride}");
                    assert_eq!(simd.forward8(&a[1..], b, stride), None);
                    assert_eq!(simd.forward8(a, &b[1..], stride), None);
                }
            }
        }
        assert_eq!(simd.forward8(&[0; 64], &[0; 64], usize::MAX), None);
    }

    #[test]
    fn average_rows_stay_in_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut out = Fence::new();
        let mut first = Fence::new();
        let mut second = Fence::new();
        first.fill(|| rng.next() as u8);
        second.fill(|| rng.next() as u8);
        for width in [0, 3, 4, 8, 12, 16] {
            for height in 0..=17 {
                for (out_stride, stride) in [
                    (width, width),
                    (21, 80),
                    (32, 17),
                    (width, 3),
                    (3, width),
                    (21, usize::MAX),
                ] {
                    let extent = |stride| {
                        extent(height, stride, width)
                            .filter(|&len| len <= DATA)
                            .unwrap_or(400)
                    };
                    let (written, read) = (extent(out_stride), extent(stride));
                    for short in 0..4 {
                        let len =
                            |k: usize, len: usize| len.saturating_sub(usize::from(short == k));
                        let (written, a, b) = (len(1, written), len(2, read), len(3, read));
                        let shape = (width, height);
                        let check = |out: &mut [u8], sources: [&[u8]; 2]| {
                            out.fill(0xa5);
                            let mut want = out.to_vec();
                            let scalar = crate::kernels::average_rows_scalar(
                                &mut want, out_stride, sources, stride, shape,
                            );
                            let got = simd.average_rows(out, out_stride, sources, stride, shape);
                            assert_eq!(got, scalar.ok(), "{shape:?} {out_stride} {stride} {short}");
                            assert_eq!(out, want, "{shape:?} {out_stride} {stride} {short}");
                        };
                        check(out.tail_mut(written), [first.tail(a), second.tail(b)]);
                        check(out.head_mut(written), [first.head(a), second.head(b)]);
                    }
                }
            }
        }
    }

    #[test]
    fn reconstruction_matches_the_scalar_transform_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x0f1e_2d3c_4b5a_6978);
        let (mut coefficients, mut factors) = (Fence::new(), Fence::new());
        let mut outcomes = [0u64; 3];
        for round in 0..200_000u64 {
            let tail = round % 2 == 0;
            let (levels, scale) = (coefficients.words(tail), factors.words(tail));
            let unit = rng.below(3) == 0;
            let bound =
                [1u64, 3, 40, 255, 1023, 4095, 8191, 16383, 32768, 33000][rng.below(10) as usize];
            let dense = 1 + rng.below(16);
            for (level, factor) in levels.iter_mut().zip(scale.iter_mut()) {
                *factor = if unit {
                    1
                } else {
                    [10, 13, 16, 20, 29, 160, 928, 7424, 65536, i32::MAX][rng.below(10) as usize]
                };
                *level = if rng.below(16) >= dense {
                    0
                } else if !unit && rng.below(30) == 0 {
                    rng.next() as i32
                } else {
                    let value = rng.below(2 * bound + 1) as i32 - bound as i32;
                    value / (*factor).clamp(1, 9000)
                };
            }
            if round % 97 == 0 {
                levels[rng.below(16) as usize] = [
                    i32::MIN,
                    i32::MAX,
                    -32769,
                    -32768,
                    32735,
                    32736,
                    32767,
                    32768,
                    65536,
                ][rng.below(9) as usize];
            }
            let dc = match rng.below(5) {
                0 => Some(0),
                1 => Some(
                    [
                        i32::MIN,
                        i32::MAX,
                        -32769,
                        -32768,
                        32735,
                        32736,
                        32767,
                        32768,
                        65536,
                    ][rng.below(9) as usize],
                ),
                2 => Some(rng.below(2 * bound + 1) as i32 - bound as i32),
                _ => None,
            };
            let rows = std::array::from_fn(|_| match rng.below(4) {
                0 => 0,
                1 => u32::MAX,
                _ => rng.next() as u32,
            });
            let want = reconstructed(levels, scale, dc, rows);
            let got = simd.reconstruct(levels, scale, dc, rows);
            assert_eq!(got, want, "{levels:?} {scale:?} {dc:?} {rows:?}");
            outcomes[match want {
                None => 0,
                Some(out) if out == rows => 1,
                Some(_) => 2,
            }] += 1;
        }
        assert!(outcomes.iter().all(|&n| n > 5_000), "{outcomes:?}");
    }

    #[test]
    fn squared_differences_read_only_checked_extents_next_to_guard_pages() {
        let Some(simd) = avx2() else {
            return;
        };
        let mut rng = Rng(0x0bad_f00d_1357_9bdf);
        let mut source = Fence::new();
        let mut predicted = Fence::new();
        for round in 0..3 {
            source.fill(|| if round == 1 { 255 } else { rng.next() as u8 });
            predicted.fill(|| if round == 1 { 0 } else { rng.next() as u8 });
            for width in [4, 8, 16] {
                for stride in 0..=40 {
                    for at in [0, 1, 5, 13] {
                        let len = at + (width - 1) * stride + width;
                        for (a, b) in [
                            (source.tail(len), predicted.tail(len)),
                            (source.head(len), predicted.head(len)),
                            (source.tail(len - 1), predicted.tail(len)),
                            (source.tail(len), predicted.tail(len - 1)),
                        ] {
                            let want =
                                (stride >= width && a.len() == len && b.len() == len).then(|| {
                                    crate::kernels::ssd_scalar(&a[at..], &b[at..], stride, width)
                                        .unwrap()
                                });
                            let direct = simd.ssd(
                                &a[at.min(a.len())..],
                                &b[at.min(b.len())..],
                                stride,
                                width,
                            );
                            assert_eq!(direct, want, "width {width} stride {stride} at {at}");
                            if round == 1 && want.is_some() {
                                assert_eq!(want, Some((width * width * 255 * 255) as u64));
                            }
                        }
                    }
                }
            }
        }
        for width in [0, 1, 2, 3, 5, 12, 32] {
            assert_eq!(
                simd.ssd(source.tail(4096), predicted.tail(4096), 64, width),
                None
            );
        }
        assert_eq!(
            simd.ssd(source.tail(4096), predicted.tail(4096), usize::MAX, 16),
            None
        );
    }
}
