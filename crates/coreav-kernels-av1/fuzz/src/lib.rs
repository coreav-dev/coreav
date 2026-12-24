//! What the fuzz targets share: reading parameters and samples from the
//! input, and the comparison of the kernels.

use coreav_kernels_av1::{BitDepth, Pixel, without_simd};

/// The input, read as numbers; zeros after its end.
pub struct Input<'a>(pub &'a [u8]);

impl Input<'_> {
    pub fn byte(&mut self) -> u8 {
        let Some((&first, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        first
    }

    pub fn word(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    /// A number from `low` to `high`.
    pub fn range(&mut self, low: i64, high: i64) -> i64 {
        low + i64::from(self.word()) % (high - low + 1)
    }

    pub fn size(&mut self, low: usize, high: usize) -> usize {
        self.range(low as i64, high as i64) as usize
    }

    pub fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[usize::from(self.byte()) % from.len()]
    }

    /// `n` samples of `bit_depth`, repeating what is left of the input.
    pub fn samples<P: Pixel>(&self, n: usize, bit_depth: BitDepth) -> Vec<P> {
        let largest = (1 << bit_depth.bits()) - 1;
        let bytes = if self.0.is_empty() { &[0][..] } else { self.0 };
        let mut bytes = bytes.iter().cycle();
        let mut byte = || i64::from(bytes.next().copied().unwrap_or(0));
        (0..n)
            .map(|_| {
                let v = match bit_depth {
                    BitDepth::Eight => byte(),
                    _ => byte() | byte() << 8,
                };
                P::clip(v & largest, bit_depth)
            })
            .collect()
    }
}

/// Requires `f` to give the same with and without SIMD.
pub fn same<T: PartialEq>(f: impl Fn() -> T) -> T {
    let result = f();
    assert!(result == without_simd(&f), "the kernels differ");
    result
}
