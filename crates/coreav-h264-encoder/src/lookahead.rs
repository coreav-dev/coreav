#![forbid(unsafe_code)]

//! Quarter-resolution motion vectors that seed the motion search of P and B
//! pictures.

use crate::{Error, Plane, Result, kernels::quarter_row};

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
    /// For each sample at (`x`, `y`) with three rows below it, that
    /// sample and the three below it at `(y * width + x) * 4`, so that the
    /// 4x4 block at (`x`, `y`) is the 16 bytes there, column by column.
    columns: Vec<u8>,
    width: usize,
    height: usize,
}

/// How the mean luma of a picture compares with that of the blocks its
/// vectors point at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Brightness {
    /// It differs by less than half a level.
    #[default]
    Same,
    /// It differs by more, as in a fade but not where the picture only moves.
    Different,
    /// It also makes up at least half of the SAD, as in a fade without much
    /// other change.
    Shifted,
}

/// Sums over macroblocks of quarter-resolution SADs, and how the mean luma
/// compares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Costs {
    /// Of predicting each macroblock by its vector, or from its mean where
    /// that costs less.
    pub(crate) inter: u64,
    /// Of predicting each macroblock from its mean.
    pub(crate) intra: u64,
    pub(crate) brightness: Brightness,
    /// The mean luma is the higher one.
    brighter: bool,
}

impl Costs {
    /// Whether the picture became brighter or darker, if it did either.
    pub(crate) fn trend(&self) -> Option<bool> {
        (self.brightness != Brightness::Same).then_some(self.brighter)
    }
}

impl Lowres {
    pub(crate) fn fill(&mut self, luma: Plane<'_>) -> Result<()> {
        let (width, height) = (luma.width / 4, luma.height / 4);
        let tops = height.saturating_sub(3);
        self.columns.clear();
        self.columns
            .try_reserve_exact(tops * width * 4)
            .map_err(|_| Error::Allocation)?;
        self.columns.resize(tops * width * 4, 0);
        let mut columns = [0u32; 480];
        let columns = columns.get_mut(..width).ok_or(Error::Internal)?;
        for y in 0..height {
            let row = |row: usize| {
                let start = (y * 4 + row) * luma.stride;
                luma.bytes.get(start..start + width * 4)
            };
            let (Some(a), Some(b), Some(c), Some(d)) = (row(0), row(1), row(2), row(3)) else {
                return Err(Error::Internal);
            };
            quarter_row([a, b, c, d], columns)?;
            if let Some(top) = y.checked_sub(3) {
                let row = self
                    .columns
                    .get_mut(top * width * 4..(top + 1) * width * 4)
                    .ok_or(Error::Internal)?;
                for (samples, column) in row.chunks_exact_mut(4).zip(&*columns) {
                    samples.copy_from_slice(&column.to_le_bytes());
                }
            }
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// The 4x4 samples whose top-left sample is at (`x`, `y`), column by
    /// column, or `None` when they leave the picture.
    fn block(&self, x: i32, y: i32) -> Option<&[u8; 16]> {
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        if x + 4 > self.width || y + 4 > self.height {
            return None;
        }
        let at = (y * self.width + x) * 4;
        self.columns.get(at..at + 16)?.try_into().ok()
    }

    /// The sum over macroblocks of the least quarter-resolution SAD of
    /// predicting this picture from `reference`, and in `vectors` the
    /// quarter-resolution vector of each macroblock in raster order. Each
    /// macroblock starts from the best of the zero vector and the vectors
    /// chosen left, above and above right, searches the square of `RADIUS`
    /// around it, then steps to a better neighbouring position until none is.
    /// The first of equally good positions in that order wins.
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
                let best = self.best(reference, (bx, by), [left, above, right])?;
                vectors.push(best.1);
                total += u64::from(best.0);
            }
        }
        Ok(total)
    }

    /// The least SAD of the macroblock at (`bx`, `by`) and its vector,
    /// searched from the zero vector and `predictors`.
    fn best(
        &self,
        reference: &Self,
        (bx, by): (usize, usize),
        predictors: [Option<(i32, i32)>; 3],
    ) -> Result<(u32, (i32, i32))> {
        let x = i32::try_from(bx * 4).map_err(|_| Error::Internal)?;
        let y = i32::try_from(by * 4).map_err(|_| Error::Internal)?;
        let current = self.block(x, y).ok_or(Error::Internal)?;
        let mut best = (u32::MAX, (0, 0));
        let consider = |best: &mut (u32, (i32, i32)), (mx, my): (i32, i32)| {
            if let Some(other) = reference.block(x + mx, y + my) {
                let sad = sad(current, other);
                if sad < best.0 {
                    *best = (sad, (mx, my));
                }
            }
        };
        for vector in [Some((0, 0))].into_iter().chain(predictors).flatten() {
            consider(&mut best, vector);
        }
        if best.0 == 0 {
            return Ok(best);
        }
        let centre = best.1;
        for dy in -RADIUS..=RADIUS {
            for dx in -RADIUS..=RADIUS {
                if (dx, dy) != (0, 0) {
                    consider(&mut best, (centre.0 + dx, centre.1 + dy));
                }
            }
        }
        let squared = |(vx, vy): (i32, i32)| {
            (vx - centre.0).abs() <= RADIUS && (vy - centre.1).abs() <= RADIUS
        };
        let mut previous = centre;
        for _ in 0..STEPS {
            let from = best.1;
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let vector = (from.0 + dx, from.1 + dy);
                if vector != previous && !squared(vector) {
                    consider(&mut best, vector);
                }
            }
            if best.1 == from {
                break;
            }
            previous = from;
        }
        Ok(best)
    }

    /// Compares each macroblock with the block of `reference` at its vector
    /// in `vectors`.
    pub(crate) fn costs(&self, reference: &Self, vectors: &[(i32, i32)]) -> Result<Costs> {
        let (mut inter, mut intra, mut change, mut moved) = (0u64, 0u64, 0i64, 0u64);
        for (at, (mx, my)) in vectors.iter().enumerate() {
            let columns = (self.width / 4).max(1);
            let x = i32::try_from(at % columns * 4).map_err(|_| Error::Internal)?;
            let y = i32::try_from(at / columns * 4).map_err(|_| Error::Internal)?;
            let block = self.block(x, y).ok_or(Error::Internal)?;
            let other = reference.block(x + mx, y + my).ok_or(Error::Internal)?;
            let sum: u32 = block.iter().map(|&s| u32::from(s)).sum();
            let predicted: u32 = other.iter().map(|&s| u32::from(s)).sum();
            let flat = sad(block, &[((sum + 8) / 16) as u8; 16]);
            let difference = sad(block, other);
            inter += u64::from(difference.min(flat));
            moved += u64::from(difference);
            intra += u64::from(flat);
            change += i64::from(sum) - i64::from(predicted);
        }
        let brighter = change > 0;
        let change = change.unsigned_abs();
        Ok(Costs {
            inter,
            intra,
            brighter,
            brightness: if change < vectors.len() as u64 * 8 {
                Brightness::Same
            } else if change * 2 < moved {
                Brightness::Different
            } else {
                Brightness::Shifted
            },
        })
    }

    /// The quarter-resolution macroblock columns and rows.
    pub(crate) fn macroblocks(&self) -> (usize, usize) {
        (self.width / 4, self.height / 4)
    }

    pub(crate) fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            columns: crate::api::duplicate(&self.columns)?,
            width: self.width,
            height: self.height,
        })
    }

    pub(crate) fn allocated(&self) -> bool {
        self.columns.capacity() > 0
    }
}

fn sad(a: &[u8; 16], b: &[u8; 16]) -> u32 {
    a.iter()
        .zip(b)
        .map(|(&a, &b)| u32::from(a.abs_diff(b)))
        .sum()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn padding_between_rows_changes_nothing() {
        let (width, height, stride) = (50usize, 34usize, 61usize);
        let sample = |x: usize, y: usize| (x * 37 + y * 101) as u8;
        let tight: Vec<u8> = (0..width * height)
            .map(|i| sample(i % width, i / width))
            .collect();
        let padded: Vec<u8> = (0..stride * (height - 1) + width)
            .map(|i| {
                if i % stride < width {
                    sample(i % stride, i / stride)
                } else {
                    255
                }
            })
            .collect();
        let (mut a, mut b) = (Lowres::default(), Lowres::default());
        a.fill(Plane::new(&tight, width, width, height).unwrap())
            .unwrap();
        b.fill(Plane::new(&padded, stride, width, height).unwrap())
            .unwrap();
        assert_eq!(a.columns, b.columns);
    }

    /// The search as first written: every position the order names is
    /// costed, repeats included, and a cost stops counting rows once it
    /// reaches the best so far.
    fn exhaustive(current: &Means, reference: &Means) -> (u64, Vec<(i32, i32)>) {
        let cost = |(bx, by): (usize, usize), (mx, my): (i32, i32), limit: u32| {
            let x = usize::try_from(bx as i32 * 4 + mx).ok()?;
            let y = usize::try_from(by as i32 * 4 + my).ok()?;
            if x + 4 > reference.width || y + 4 > reference.height {
                return None;
            }
            let mut sad = 0;
            for row in 0..4 {
                for column in 0..4 {
                    let a = current.samples[(by * 4 + row) * current.width + bx * 4 + column];
                    let b = reference.samples[(y + row) * reference.width + x + column];
                    sad += u32::from(a.abs_diff(b));
                }
                if sad >= limit {
                    break;
                }
            }
            Some(sad)
        };
        let (columns, rows) = (current.width / 4, current.height / 4);
        let mut vectors: Vec<(i32, i32)> = Vec::new();
        let mut total = 0;
        for by in 0..rows {
            for bx in 0..columns {
                let at = by * columns + bx;
                let left = (bx > 0).then(|| vectors[at - 1]);
                let above = (by > 0).then(|| vectors[at - columns]);
                let right = (by > 0 && bx + 1 < columns).then(|| vectors[at - columns + 1]);
                let mut best = (u32::MAX, (0, 0));
                let consider = |best: &mut (u32, (i32, i32)), vector: (i32, i32)| {
                    if let Some(sad) = cost((bx, by), vector, best.0) {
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
        (total, vectors)
    }

    /// A picture's 4x4 means in raster order.
    struct Means {
        samples: Vec<u8>,
        width: usize,
        height: usize,
    }

    fn lowres(width: usize, height: usize, sample: impl Fn(usize, usize) -> u8) -> (Lowres, Means) {
        let bytes: Vec<u8> = (0..width * height)
            .map(|at| sample(at % width, at / width))
            .collect();
        let mut lowres = Lowres::default();
        lowres
            .fill(Plane::new(&bytes, width, width, height).unwrap())
            .unwrap();
        let means = Means {
            samples: (0..width / 4 * (height / 4))
                .map(|at| {
                    let (x, y) = (at % (width / 4) * 4, at / (width / 4) * 4);
                    let sum: u32 = (0..16)
                        .map(|i| u32::from(bytes[(y + i / 4) * width + x + i % 4]))
                        .sum();
                    ((sum + 8) / 16) as u8
                })
                .collect(),
            width: width / 4,
            height: height / 4,
        };
        (lowres, means)
    }

    #[test]
    fn brightness_changes_from_half_a_level_after_motion() {
        let (width, height) = (160, 64);
        let picture = |brighter: usize| {
            lowres(width, height, move |x, y| {
                100 + u8::from(y / 4 * (width / 4) + x / 4 < brighter)
            })
            .0
        };
        let half = width * height / 32;
        let still = vec![(0, 0); width * height / 256];
        for (brighter, brightness) in [
            (0, Brightness::Same),
            (half - 1, Brightness::Same),
            (half, Brightness::Shifted),
        ] {
            let (base, other) = (picture(0), picture(brighter));
            for (a, b) in [(&base, &other), (&other, &base)] {
                assert_eq!(a.costs(b, &still).unwrap().brightness, brightness);
            }
        }
        for (brighter, brightness) in [
            (half - 1, Brightness::Different),
            (half, Brightness::Shifted),
        ] {
            let mixed = lowres(width, height, move |x, y| {
                if y / 4 * (width / 4) + x / 4 < brighter {
                    103
                } else {
                    99
                }
            })
            .0;
            for (a, b) in [(&mixed, &picture(0)), (&picture(0), &mixed)] {
                assert_eq!(a.costs(b, &still).unwrap().brightness, brightness);
            }
        }
        let sides = lowres(width, height, |x, _| if x < width / 2 { 95 } else { 105 }).0;
        let costs = sides.costs(&picture(0), &still).unwrap();
        assert_eq!(costs.brightness, Brightness::Same);
        let ramp = |shift: usize| lowres(width, height, move |x, _| (40 + x + shift) as u8).0;
        let (base, moved) = (ramp(0), ramp(4));
        let mut vectors = Vec::new();
        moved.search(&base, &mut vectors).unwrap();
        let brightness = |vectors: &[_]| moved.costs(&base, vectors).unwrap().brightness;
        assert_eq!(brightness(&vectors), Brightness::Same);
        assert_eq!(brightness(&still), Brightness::Shifted);
    }

    #[test]
    fn search_matches_the_exhaustive_order_with_its_ties_and_edges() {
        for (width, height) in [(176, 144), (172, 150)] {
            matches_the_exhaustive_order(width, height);
        }
    }

    fn matches_the_exhaustive_order(width: usize, height: usize) {
        let mut seed = 0x9e37_79b9_u32;
        let noise: Vec<u8> = (0..width * height)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let texture = |x: usize, y: usize| {
            let (fx, fy) = (x as f64, y as f64);
            (128.0 + 60.0 * (fx / 9.0).sin() * (fy / 7.0).cos() + 40.0 * ((fx + fy) / 23.0).sin())
                as u8
        };
        let base = lowres(width, height, texture);
        let flat = lowres(width, height, |_, _| 90);
        let noisy = lowres(width, height, |x, y| noise[y * width + x]);
        let mut cases = vec![(&flat, &flat), (&noisy, &flat), (&flat, &noisy)];
        let moved: Vec<(Lowres, Means)> = [(5, 3), (-13, 9), (37, -21), (2, 0)]
            .into_iter()
            .map(|(dx, dy): (i64, i64)| {
                lowres(width, height, |x, y| {
                    let sx = (x as i64 + dx).clamp(0, width as i64 - 1) as usize;
                    let sy = (y as i64 + dy).clamp(0, height as i64 - 1) as usize;
                    texture(sx, sy).wrapping_add(noise[y * width + x] % 7)
                })
            })
            .collect();
        for picture in &moved {
            cases.push((picture, &base));
            cases.push((&base, picture));
        }
        cases.push((&moved[0], &moved[2]));
        cases.push((&noisy, &base));
        let dots = |dx: usize, dy: usize| {
            lowres(width, height, move |x, y| {
                let (x, y) = ((x + dx) / 4, (y + dy) / 4);
                if x % 7 == 3 && y % 5 == 2 { 41 } else { 40 }
            })
        };
        let dots = [dots(0, 0), dots(4, 0), dots(8, 4)];
        cases.push((&dots[1], &dots[0]));
        cases.push((&dots[0], &dots[2]));
        let mut vectors = Vec::new();
        for ((current, current_means), (reference, reference_means)) in cases {
            let total = current.search(reference, &mut vectors).unwrap();
            assert_eq!(
                (total, vectors.clone()),
                exhaustive(current_means, reference_means)
            );
        }
    }
}
