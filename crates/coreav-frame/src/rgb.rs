//! Packed R'G'B' to planar Y'CbCr in whole numbers
//! (`docs/design/transcode.md`, "Raw RGB input").

use crate::{FrameError, Picture, PixelFormat};

/// The luma weights of ITU-R BT.601, in thousandths.
const LUMA: [i32; 3] = [299, 587, 114];
/// The Keys cubic with a = -0.6 stretched over two rows, at 0.25, 0.75, 1.25
/// and 1.75 rows of chroma on both sides, in 640ths.
const TAPS: usize = 8;
const NEAR: [i32; 4] = [279, 77, -27, -9];
/// A chroma sample is `128 + 7 sum / (4 BLUE_QUARTER)`, where the sum is of
/// `1000 (B' - Y')` over two pixels and the taps. The scale is 224 / 255 over
/// `2 (1 - 0.114)`, both pixels, 640 and 1000. For red it is `2 (1 - 0.299)`.
const BLUE_QUARTER: i32 = 4_518_600;
const RED_QUARTER: i32 = 3_575_100;

/// `16 + 219 weighed / 255000`, rounded to the nearest integer, halves up.
fn luma(weighed: i32) -> u8 {
    let scaled = weighed.unsigned_abs() * 146 + 85_000;
    (16 + scaled / 170_000) as u8
}

/// `128 + 7 sum / (4 quarter)`, rounded to the nearest integer, halves up, and
/// limited to a byte. Everything is divided by 4 first, as 7 sums don't fit.
fn chroma(sum: i32, quarter: i32) -> u8 {
    let scaled = sum + ((3 * sum) >> 2) + quarter / 2 + 128 * quarter;
    (scaled.max(0).unsigned_abs() / quarter.unsigned_abs()).min(255) as u8
}

/// What the chroma of one row is made of, for each pair of its pixels.
#[derive(Clone, Default)]
struct Differences {
    /// `1000 (B' - Y')`.
    blue: Vec<i32>,
    /// `1000 (R' - Y')`.
    red: Vec<i32>,
}

/// Reads a row of pixels of `N` bytes, writes its luma and keeps what its
/// chroma needs. `weighed` is only scratch space.
fn read<const N: usize>(row: &[u8], weighed: &mut [i32], out: &mut [u8], kept: &mut Differences) {
    for (sum, pixel) in weighed.iter_mut().zip(row.chunks_exact(N)) {
        if let [r, g, b, ..] = *pixel {
            let [red, green, blue] = LUMA;
            *sum = red * i32::from(r) + green * i32::from(g) + blue * i32::from(b);
        }
    }
    for (sample, sum) in out.iter_mut().zip(&*weighed) {
        *sample = luma(*sum);
    }
    let kept = kept.blue.iter_mut().zip(&mut kept.red);
    let pairs = row.chunks_exact(2 * N).zip(weighed.chunks_exact(2));
    for ((blue, red), (pair, sums)) in kept.zip(pairs) {
        let (one, two) = pair.split_at(N);
        if let ([r, _, b, ..], [s, _, c, ..], [y, z]) = (one, two, sums) {
            *blue = 1_000 * (i32::from(*b) + i32::from(*c)) - y - z;
            *red = 1_000 * (i32::from(*r) + i32::from(*s)) - y - z;
        }
    }
}

/// One row of chroma from the eight rows around it.
fn filter([a, b, c, d, e, f, g, h]: [&[i32]; TAPS], quarter: i32, out: &mut [u8]) {
    let [first, second, third, fourth] = NEAR;
    let near = d.iter().zip(e).zip(c.iter().zip(f));
    let far = b.iter().zip(g).zip(a.iter().zip(h));
    for (sample, (((d, e), (c, f)), ((b, g), (a, h)))) in out.iter_mut().zip(near.zip(far)) {
        let sum = first * (d + e) + second * (c + f) + third * (b + g) + fourth * (a + h);
        *sample = chroma(sum, quarter);
    }
}

impl Picture {
    /// Converts a [`PixelFormat::Rgb24`] or [`PixelFormat::Rgba`] picture of
    /// even width and height to limited-range BT.601
    /// [`PixelFormat::YUV420P`], without its alpha. Chroma is the mean of two
    /// pixels across and the scaler's cubic down, centred between two rows.
    /// Every sample is the exact value rounded to the nearest integer.
    pub fn to_yuv420p(&self) -> Result<Picture, FrameError> {
        let read = match self.format() {
            PixelFormat::Rgb24 => read::<3>,
            PixelFormat::Rgba => read::<4>,
            _ => return Err(FrameError::Unsupported("Y'CbCr from other than packed RGB")),
        };
        if self.width() % 2 != 0 || self.height() % 2 != 0 {
            return Err(FrameError::InvalidGeometry("4:2:0 needs an even size"));
        }
        let mut out = Self::zeroed(self.width(), self.height(), PixelFormat::YUV420P)?;
        let fit = |_| FrameError::InvalidGeometry("size does not fit");
        let rows = usize::try_from(self.height()).map_err(fit)?;
        let width = usize::try_from(self.width()).map_err(fit)?;
        let mut weighed = vec![0; width];
        let empty = Differences {
            blue: vec![0; width / 2],
            red: vec![0; width / 2],
        };
        let mut window = vec![empty; TAPS];
        let mut done = 0;
        for y in 0..rows / 2 {
            while done < rows.min(2 * y + 5) {
                let row = self.row(0, done).ok_or(FrameError::OutOfMemory)?;
                let luma = out.row_mut(0, done).ok_or(FrameError::OutOfMemory)?;
                if let Some(kept) = window.get_mut(done % TAPS) {
                    read(row, &mut weighed, luma, kept);
                }
                done += 1;
            }
            let lines: [Option<&Differences>; TAPS] = std::array::from_fn(|tap| {
                let row = (2 * y + tap).saturating_sub(3).min(rows - 1);
                window.get(row % TAPS)
            });
            let blue = lines.map(|line| line.map_or(&[][..], |line| &line.blue));
            let red = lines.map(|line| line.map_or(&[][..], |line| &line.red));
            for (plane, lines, quarter) in [(1, blue, BLUE_QUARTER), (2, red, RED_QUARTER)] {
                let samples = out.row_mut(plane, y).ok_or(FrameError::OutOfMemory)?;
                filter(lines, quarter, samples);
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

    /// The 32-bit quotients against the formulas in wide integers, for every
    /// luma and for chroma sums as far as the taps reach.
    #[test]
    fn quotients_are_exact() {
        let round = |over: i64, under: i64| (2 * over + under).div_euclid(2 * under);
        for weighed in 0..=255_000 {
            let exact = 16 + round(219 * i64::from(weighed), 255_000);
            assert_eq!(i64::from(luma(weighed)), exact, "{weighed}");
        }
        let largest = 2 * 2 * 255 * 886 * (279 + 77 + 27 + 9);
        for (quarter, scale) in [(BLUE_QUARTER, 1_772), (RED_QUARTER, 1_402)] {
            let under = 255 * 2 * 640 * scale;
            // The least sum of every value and the one before it. Between
            // them nothing changes.
            let steps = (0..=256_i64).flat_map(|value| {
                let least = -((257 - 2 * value) * under).div_euclid(2 * 224);
                [least - 1, least].map(|sum| i32::try_from(sum).unwrap())
            });
            let steps = steps.filter(|sum| sum.abs() <= largest);
            for sum in (-largest..=largest).step_by(997).chain(steps) {
                let exact = 128 + round(224 * i64::from(sum), under);
                let exact = exact.clamp(0, 255);
                assert_eq!(i64::from(chroma(sum, quarter)), exact, "{sum}");
            }
        }
    }

    #[test]
    fn alpha_is_left_out() {
        let pixel = |x: usize, y: usize| [x * 37, y * 91, x * y * 13].map(|c| (c % 256) as u8);
        let rgb = picture(18, 14, pixel);
        let rgba = |i: usize| {
            let [r, g, b] = pixel(i % 18, i / 18);
            [r, g, b, (i * 7 % 256) as u8]
        };
        let planes = vec![Plane::new((0..18 * 14).flat_map(rgba).collect(), 18 * 4)];
        let rgba = Picture::new(18, 14, PixelFormat::Rgba, planes).unwrap();
        let (rgb, rgba) = (rgb.to_yuv420p().unwrap(), rgba.to_yuv420p().unwrap());
        for plane in 0..3 {
            assert!(rgb.rows(plane).eq(rgba.rows(plane)), "{plane}");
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
