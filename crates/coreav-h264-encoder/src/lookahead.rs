#![forbid(unsafe_code)]

//! Quarter-resolution motion costs that end a run of B pictures where the
//! reference picture after it would be too far from the one before it.

use crate::{Error, Plane, Result};

/// The search radius around the best predictor, in quarter-resolution
/// samples.
const RADIUS: i32 = 2;

/// The most single-sample steps after the square search.
const STEPS: usize = 8;

/// A picture's luma at a quarter of its width and height: each sample is the
/// mean of a 4x4 block, and each 4x4 block of samples stands for one
/// macroblock.
#[derive(Clone, Debug, Default)]
pub(crate) struct Lowres {
    samples: Vec<u8>,
    width: usize,
    height: usize,
}

impl Lowres {
    pub(crate) fn fill(&mut self, luma: Plane<'_>) -> Result<()> {
        let (width, height) = (luma.width / 4, luma.height / 4);
        self.samples.clear();
        self.samples
            .try_reserve_exact(width * height)
            .map_err(|_| Error::Allocation)?;
        for y in 0..height {
            let mut sums = [0u32; 480];
            let sums = sums.get_mut(..width).ok_or(Error::Internal)?;
            for row in 0..4 {
                let start = (y * 4 + row) * luma.stride;
                let samples = luma
                    .bytes
                    .get(start..start + width * 4)
                    .ok_or(Error::Internal)?;
                for (sum, block) in sums.iter_mut().zip(samples.chunks_exact(4)) {
                    *sum += block.iter().map(|&s| u32::from(s)).sum::<u32>();
                }
            }
            self.samples
                .extend(sums.iter().map(|&sum| ((sum + 8) / 16) as u8));
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// The SAD of the macroblock at (`bx`, `by`) against `reference` moved
    /// by (`mx`, `my`), or a partial sum of at least `limit` once it reaches
    /// it; `None` when the moved block leaves `reference`.
    fn block_cost(
        &self,
        reference: &Self,
        (bx, by): (usize, usize),
        (mx, my): (i32, i32),
        limit: u32,
    ) -> Option<u32> {
        let x = i32::try_from(bx * 4).ok()? + mx;
        let y = i32::try_from(by * 4).ok()? + my;
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        if x + 4 > reference.width || y + 4 > reference.height {
            return None;
        }
        let mut sad = 0;
        for row in 0..4 {
            let at = (by * 4 + row) * self.width + bx * 4;
            let current: &[u8; 4] = self.samples.get(at..at + 4)?.try_into().ok()?;
            let at = (y + row) * reference.width + x;
            let other: &[u8; 4] = reference.samples.get(at..at + 4)?.try_into().ok()?;
            sad += current
                .iter()
                .zip(other)
                .map(|(&a, &b)| u32::from(a.abs_diff(b)))
                .sum::<u32>();
            if sad >= limit {
                break;
            }
        }
        Some(sad)
    }

    /// The sum over macroblocks of the least quarter-resolution SAD of
    /// predicting this picture from `reference`, and in `vectors` the
    /// quarter-resolution vector of each macroblock in raster order. Each
    /// macroblock starts from the best of the zero vector and the vectors
    /// chosen left, above and above right, searches the square of `RADIUS`
    /// around it, then steps to a better neighbouring position until none is.
    pub(crate) fn search(&self, reference: &Self, vectors: &mut Vec<(i32, i32)>) -> Result<u64> {
        if (self.width, self.height) != (reference.width, reference.height) {
            return Err(Error::Internal);
        }
        let (columns, rows) = (self.width / 4, self.height / 4);
        vectors.clear();
        vectors
            .try_reserve_exact(columns * rows)
            .map_err(|_| Error::Allocation)?;
        let mut total = 0u64;
        for by in 0..rows {
            for bx in 0..columns {
                let at = by * columns + bx;
                let left = if bx > 0 {
                    vectors.get(at - 1).copied()
                } else {
                    None
                };
                let above = if by > 0 {
                    vectors.get(at - columns).copied()
                } else {
                    None
                };
                let right = if by > 0 && bx + 1 < columns {
                    vectors.get(at - columns + 1).copied()
                } else {
                    None
                };
                let mut best = (u32::MAX, (0, 0));
                let consider = |best: &mut (u32, (i32, i32)), vector: (i32, i32)| {
                    if let Some(sad) = self.block_cost(reference, (bx, by), vector, best.0) {
                        if sad < best.0 {
                            *best = (sad, vector);
                        }
                    }
                };
                for vector in [Some((0, 0)), left, above, right].into_iter().flatten() {
                    consider(&mut best, vector);
                }
                let centre = best.1;
                for dy in -RADIUS..=RADIUS {
                    for dx in -RADIUS..=RADIUS {
                        consider(&mut best, (centre.0 + dx, centre.1 + dy));
                    }
                }
                for _ in 0..STEPS {
                    let centre = best.1;
                    for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                        consider(&mut best, (centre.0 + dx, centre.1 + dy));
                    }
                    if best.1 == centre {
                        break;
                    }
                }
                vectors.push(best.1);
                total += u64::from(best.0);
            }
        }
        Ok(total)
    }

    /// The quarter-resolution macroblock columns and rows.
    pub(crate) fn macroblocks(&self) -> (usize, usize) {
        (self.width / 4, self.height / 4)
    }

    pub(crate) fn allocated(&self) -> bool {
        self.samples.capacity() > 0
    }

    /// The macroblocks the cost counts.
    pub(crate) fn blocks(&self) -> u64 {
        ((self.width / 4) * (self.height / 4)) as u64
    }
}
