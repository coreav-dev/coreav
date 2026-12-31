//! Y'CbCr samples from one matrix and range to another
//! (`docs/design/frame-output.md`, "A change of matrix or range").

use crate::color::{Levels, Matrix};
use crate::{Chroma, ColorInfo, FrameError, Picture, PixelFormat};

/// The luma weights of red and blue for a `matrix_coefficients` code point,
/// BT.601 for an unspecified one. `None` where no such weights exist.
fn weights(code: Option<u8>) -> Option<(f64, f64)> {
    match code {
        Some(0 | 3 | 8 | 10..) => None,
        code => Matrix::weights(code),
    }
}

/// How the samples of one depth and range map to nominal values and back.
#[derive(Clone, Copy)]
struct Scale {
    luma: [f32; 2],
    chroma: [f32; 2],
    most: f32,
}

impl Scale {
    fn new(depth: u8, color: &ColorInfo) -> Self {
        let levels = Levels::new(depth, color.full_range == Some(true));
        Self {
            luma: [levels.luma_offset as f32, levels.luma_scale as f32],
            chroma: [levels.chroma_offset as f32, levels.chroma_scale as f32],
            most: ((1u32 << depth) - 1) as f32,
        }
    }

    /// `value` as a sample, rounded to the nearest integer, halves up.
    fn sample(&self, value: f32, [offset, scale]: [f32; 2]) -> f32 {
        (value / scale + offset + 0.5).clamp(0.0, self.most)
    }
}

/// Reads the samples of a row as nominal values.
fn read(row: &[u8], depth: u8, [offset, scale]: [f32; 2], out: &mut [f32]) {
    if depth == 8 {
        for (to, from) in out.iter_mut().zip(row) {
            *to = (f32::from(*from) - offset) * scale;
        }
    } else {
        for (to, from) in out.iter_mut().zip(row.chunks_exact(2)) {
            if let [low, high] = *from {
                *to = (f32::from(u16::from_le_bytes([low, high])) - offset) * scale;
            }
        }
    }
}

/// Writes samples that are rounded and in range.
fn write(samples: impl Iterator<Item = f32>, depth: u8, row: &mut [u8]) {
    if depth == 8 {
        for (to, from) in row.iter_mut().zip(samples) {
            *to = from as u8;
        }
    } else {
        for (to, from) in row.chunks_exact_mut(2).zip(samples) {
            to.copy_from_slice(&(from as u16).to_le_bytes());
        }
    }
}

/// What a row of chroma adds to the luma of each pixel.
struct Added {
    red: Vec<f32>,
    green: Vec<f32>,
    blue: Vec<f32>,
}

impl Picture {
    /// Whether [`Picture::recolored`] changes samples of this format between
    /// the two descriptions. It does not know matrices other than those built
    /// from luma weights, and leaves grey samples alone.
    pub fn recolors(format: PixelFormat, from: &ColorInfo, to: &ColorInfo) -> bool {
        let colours = matches!(format, PixelFormat::Yuv { chroma, .. } if chroma != Chroma::Mono);
        let range = |color: &ColorInfo| color.full_range == Some(true);
        let matrices = weights(from.matrix).zip(weights(to.matrix));
        colours && matrices.is_some_and(|(old, new)| old != new || range(from) != range(to))
    }

    /// The same colours with the matrix and range of `to` instead of
    /// `from` (ITU-T H.273, 8.3). A new range alone maps each sample. A new
    /// matrix goes through R'G'B' limited to its nominal range, where each
    /// chroma sample counts for all its pixels and the new one is their mean.
    /// Every sample is rounded to the nearest integer.
    pub fn recolored(&self, from: &ColorInfo, to: &ColorInfo) -> Result<Picture, FrameError> {
        let PixelFormat::Yuv { chroma, depth } = self.format() else {
            return Err(FrameError::Unsupported("new colours of other than Y'CbCr"));
        };
        let ((kr, kb), (new_kr, new_kb)) = (weights(from.matrix).zip(weights(to.matrix)))
            .ok_or(FrameError::Unsupported("new colours of this matrix"))?;
        let (old, new) = (Scale::new(depth, from), Scale::new(depth, to));
        let mut out = Self::zeroed(self.width(), self.height(), self.format())?;
        let fit = |_| FrameError::InvalidGeometry("size does not fit");
        let width = usize::try_from(self.width()).map_err(fit)?;
        let height = usize::try_from(self.height()).map_err(fit)?;
        let mut values = vec![0.0; width];
        if chroma == Chroma::Mono || (kr, kb) == (new_kr, new_kb) {
            for plane in 0..self.format().plane_count() {
                let (from, to) = if plane == 0 {
                    (old.luma, new.luma)
                } else {
                    (old.chroma, new.chroma)
                };
                for (y, row) in self.rows(plane).enumerate() {
                    read(row, depth, from, &mut values);
                    let row = out.row_mut(plane, y).ok_or(FrameError::OutOfMemory)?;
                    write(values.iter().map(|v| new.sample(*v, to)), depth, row);
                }
            }
            return Ok(out);
        }
        let across = if chroma == Chroma::Cs444 { 1 } else { 2 };
        let down = if chroma == Chroma::Cs420 { 2 } else { 1 };
        let kg = 1.0 - kr - kb;
        let [cr_r, cb_b] = [2.0 * (1.0 - kr), 2.0 * (1.0 - kb)].map(|x| x as f32);
        let [cr_g, cb_g] =
            [2.0 * kr * (1.0 - kr) / kg, 2.0 * kb * (1.0 - kb) / kg].map(|x| x as f32);
        let [red, green, blue] = [new_kr, 1.0 - new_kr - new_kb, new_kb].map(|x| x as f32);
        let [to_cb, to_cr] = [new_kb, new_kr].map(|k| (0.5 / (1.0 - k)) as f32);
        let mut lines = [vec![0.0; width], vec![0.0; width]];
        let mut added = Added {
            red: vec![0.0; width],
            green: vec![0.0; width],
            blue: vec![0.0; width],
        };
        let mut luma = vec![0.0; width];
        for block in 0..height.div_ceil(down) {
            for (plane, line) in (1..).zip(&mut lines) {
                let row = self.row(plane, block).ok_or(FrameError::OutOfMemory)?;
                read(row, depth, old.chroma, line);
            }
            let [cb, cr] = &lines;
            let to = (added.red.chunks_mut(across))
                .zip(added.green.chunks_mut(across))
                .zip(added.blue.chunks_mut(across));
            for (((r, g), b), (cb, cr)) in to.zip(cb.iter().zip(cr)) {
                r.fill(cr_r * cr);
                g.fill(-(cb_g * cb) - cr_g * cr);
                b.fill(cb_b * cb);
            }
            // The sums of B' - Y' and R' - Y' over the rows of the block.
            let [cb, cr] = &mut lines;
            cb.fill(0.0);
            cr.fill(0.0);
            let rows = down.min(height - block * down);
            for y in (block * down..).take(rows) {
                let row = self.row(0, y).ok_or(FrameError::OutOfMemory)?;
                read(row, depth, old.luma, &mut values);
                let adds = (added.red.iter()).zip(&added.green).zip(&added.blue);
                let sums = cb.iter_mut().zip(cr.iter_mut()).zip(&mut luma);
                for ((y, ((r, g), b)), ((cb, cr), luma)) in values.iter().zip(adds).zip(sums) {
                    let r = (y + r).clamp(0.0, 1.0);
                    let b = (y + b).clamp(0.0, 1.0);
                    let mixed = red * r + green * (y + g).clamp(0.0, 1.0) + blue * b;
                    *luma = new.sample(mixed, new.luma);
                    *cb += b - mixed;
                    *cr += r - mixed;
                }
                let row = out.row_mut(0, y).ok_or(FrameError::OutOfMemory)?;
                write(luma.iter().copied(), depth, row);
            }
            for (plane, (line, scale)) in (1..).zip([(&*cb, to_cb), (&*cr, to_cr)]) {
                let row = out.row_mut(plane, block).ok_or(FrameError::OutOfMemory)?;
                let samples = line.chunks(across).map(|sums| {
                    let pixels = (sums.len() * rows) as f32;
                    let mean = sums.iter().sum::<f32>() / pixels;
                    new.sample(mean * scale, new.chroma)
                });
                write(samples, depth, row);
            }
        }
        Ok(out)
    }
}
