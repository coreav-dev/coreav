//! Packed R'G'B' to planar Y'CbCr in whole numbers
//! (`docs/design/transcode.md`, "Raw RGB input").

use crate::{FrameError, Picture, PixelFormat};

/// The luma weights of ITU-R BT.601, in thousandths.
const LUMA: [i64; 3] = [299, 587, 114];
/// `1000 (B' - Y')` and `1000 (R' - Y')` as weights of R', G' and B'.
const BLUE: [i64; 3] = [-299, -587, 886];
const RED: [i64; 3] = [701, -587, -114];
/// The scale that takes each difference to the range -0.5 to 0.5, in
/// thousandths: `2 (1 - 0.114)` and `2 (1 - 0.299)`.
const BLUE_SCALE: i64 = 1_772;
const RED_SCALE: i64 = 1_402;
/// The Keys cubic with a = -0.6 stretched over two rows, at 0.25, 0.75, 1.25
/// and 1.75 rows of chroma on both sides, in 640ths.
const TAPS: [i64; 8] = [-9, -27, 77, 279, 279, 77, -27, -9];
const TAPS_SUM: i64 = 640;

/// `numerator / denominator` rounded to the nearest integer, halves up.
fn round(numerator: i64, denominator: i64) -> i64 {
    (2 * numerator + denominator).div_euclid(2 * denominator)
}

fn byte(value: i64) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or_default()
}

fn weigh(pixel: &[u8], weights: [i64; 3]) -> i64 {
    pixel
        .iter()
        .zip(weights)
        .map(|(sample, weight)| i64::from(*sample) * weight)
        .sum()
}

/// The differences of one row, each summed over a pair of pixels.
#[derive(Clone, Default)]
struct Differences {
    blue: Vec<i64>,
    red: Vec<i64>,
}

impl Differences {
    fn read(&mut self, row: &[u8]) {
        let pairs = |weights| {
            row.chunks_exact(6)
                .map(move |pair| weigh_pair(pair, weights))
        };
        self.blue.clear();
        self.blue.extend(pairs(BLUE));
        self.red.clear();
        self.red.extend(pairs(RED));
    }
}

fn weigh_pair(pair: &[u8], weights: [i64; 3]) -> i64 {
    pair.chunks_exact(3)
        .map(|pixel| weigh(pixel, weights))
        .sum()
}

impl Picture {
    /// Converts a [`PixelFormat::Rgb24`] picture of even width and height to
    /// limited-range BT.601 [`PixelFormat::YUV420P`]. Chroma is the mean of two
    /// pixels across and the scaler's cubic down, centred between two rows.
    /// Every sample is the exact value rounded to the nearest integer.
    pub fn to_yuv420p(&self) -> Result<Picture, FrameError> {
        if self.format() != PixelFormat::Rgb24 {
            return Err(FrameError::Unsupported("Y'CbCr from other than packed RGB"));
        }
        if self.width() % 2 != 0 || self.height() % 2 != 0 {
            return Err(FrameError::InvalidGeometry("4:2:0 needs an even size"));
        }
        let mut out = Self::zeroed(self.width(), self.height(), PixelFormat::YUV420P)?;
        let rows = usize::try_from(self.height())
            .map_err(|_| FrameError::InvalidGeometry("size does not fit"))?;
        for (y, row) in self.rows(0).enumerate() {
            let luma = out.row_mut(0, y).ok_or(FrameError::OutOfMemory)?;
            for (sample, pixel) in luma.iter_mut().zip(row.chunks_exact(3)) {
                *sample = byte(16 + round(219 * weigh(pixel, LUMA), 255 * 1_000));
            }
        }
        let mut window = vec![Differences::default(); TAPS.len()];
        let mut read = 0;
        for y in 0..rows / 2 {
            while read < rows.min(2 * y + 5) {
                let row = self.row(0, read).ok_or(FrameError::OutOfMemory)?;
                if let Some(slot) = window.get_mut(read % TAPS.len()) {
                    slot.read(row);
                }
                read += 1;
            }
            let lines: Vec<&Differences> = (0..TAPS.len())
                .filter_map(|tap| {
                    let row = (2 * y + tap).saturating_sub(3).min(rows - 1);
                    window.get(row % TAPS.len())
                })
                .collect();
            for (plane, scale) in [(1, BLUE_SCALE), (2, RED_SCALE)] {
                let chroma = out.row_mut(plane, y).ok_or(FrameError::OutOfMemory)?;
                for (x, sample) in chroma.iter_mut().enumerate() {
                    let sum: i64 = lines
                        .iter()
                        .zip(TAPS)
                        .map(|(line, tap)| {
                            let values = if plane == 1 { &line.blue } else { &line.red };
                            values.get(x).copied().unwrap_or_default() * tap
                        })
                        .sum();
                    *sample = byte(128 + round(224 * sum, 255 * 2 * TAPS_SUM * scale));
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::Plane;

    fn picture(width: u32, height: u32, pixel: impl Fn(usize, usize) -> [u8; 3]) -> Picture {
        let (w, h) = (width as usize, height as usize);
        let data = (0..w * h).flat_map(|i| pixel(i % w, i / w)).collect();
        let planes = vec![Plane::new(data, w * 3)];
        Picture::new(width, height, PixelFormat::Rgb24, planes).unwrap()
    }

    #[test]
    fn flat_colours_have_their_bt601_values() {
        for (rgb, yuv) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([255, 0, 0], [81, 90, 240]),
            ([0, 255, 0], [145, 54, 34]),
            ([0, 0, 255], [41, 240, 110]),
            ([128, 128, 128], [126, 128, 128]),
            // The luma is 125.5.
            ([0, 204, 68], [126, 99, 48]),
        ] {
            for (width, height) in [(2, 2), (4, 6), (16, 16)] {
                let out = picture(width, height, |_, _| rgb).to_yuv420p().unwrap();
                for (plane, value) in yuv.into_iter().enumerate() {
                    assert!(out.rows(plane).flatten().all(|s| *s == value), "{rgb:?}");
                }
            }
        }
    }

    #[test]
    fn every_sample_is_the_rounded_exact_value() {
        let key = |x: f64| {
            let (a, x) = (-0.6, x.abs());
            match x {
                x if x < 1.0 => ((a + 2.0) * x - (a + 3.0)) * x * x + 1.0,
                x if x < 2.0 => ((a * x - 5.0 * a) * x + 8.0 * a) * x - 4.0 * a,
                _ => 0.0,
            }
        };
        for (width, height) in [(2u32, 2u32), (6, 4), (16, 8), (34, 22), (64, 48)] {
            let hash = |x: usize, y: usize, c: usize| {
                let mixed = (x * 7_919 + y * 104_729 + c * 1_299_709).wrapping_mul(2_654_435_761);
                match mixed >> 20 & 3 {
                    0 => 0,
                    1 => 255,
                    _ => (mixed >> 9 & 255) as u8,
                }
            };
            let pixel = |x, y| [hash(x, y, 0), hash(x, y, 1), hash(x, y, 2)];
            let out = picture(width, height, pixel).to_yuv420p().unwrap();
            let luma = |x, y| {
                let [r, g, b] = pixel(x, y).map(f64::from);
                (0.299 * r + 0.587 * g + 0.114 * b, r, b)
            };
            let near = |got: u8, exact: f64| {
                let exact = exact.clamp(0.0, 255.0);
                assert!(
                    (f64::from(got) - exact).abs() <= 0.5 + 1e-9,
                    "{got} {exact}"
                );
            };
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let got = out.row(0, y).unwrap().get(x).copied().unwrap();
                    near(got, 16.0 + luma(x, y).0 * 219.0 / 255.0);
                }
            }
            for y in 0..height as usize / 2 {
                for x in 0..width as usize / 2 {
                    let (mut blue, mut red, mut sum) = (0.0, 0.0, 0.0);
                    for row in 2 * y as i64 - 6..2 * y as i64 + 8 {
                        let weight = key((row as f64 - 2.0 * y as f64 - 0.5) / 2.0);
                        let from = row.clamp(0, i64::from(height) - 1) as usize;
                        for column in [2 * x, 2 * x + 1] {
                            let (l, r, b) = luma(column, from);
                            blue += weight * (b - l) / 1.772;
                            red += weight * (r - l) / 1.402;
                            sum += weight;
                        }
                    }
                    let got = |plane| out.row(plane, y).unwrap().get(x).copied().unwrap();
                    near(got(1), 128.0 + blue / sum * 224.0 / 255.0);
                    near(got(2), 128.0 + red / sum * 224.0 / 255.0);
                }
            }
        }
    }

    #[test]
    fn other_formats_and_odd_sizes_are_refused() {
        for (width, height) in [(3, 2), (2, 3), (1, 1)] {
            assert!(picture(width, height, |_, _| [0; 3]).to_yuv420p().is_err());
        }
        let planar = Picture::zeroed(2, 2, PixelFormat::YUV420P).unwrap();
        assert!(planar.to_yuv420p().is_err());
    }
}
