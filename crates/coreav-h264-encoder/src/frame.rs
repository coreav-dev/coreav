#![forbid(unsafe_code)]

use super::*;
use coreav_kernels_h264::{Block, BlockMut};
use std::ops::Range;

const LUMA_BORDER: usize = 32;
const CHROMA_BORDER: usize = 16;
const LUMA_WINDOW: usize = 17;
const CHROMA_WINDOW: usize = 9;
const HALF_MARGIN: usize = 8;

const G: usize = 0;
const B: usize = 1;
const H: usize = 2;
const J: usize = 3;

/// For each `xFracL + 4 * yFracL`, the two planes whose rounded average is the
/// prediction (Equations 8-250 to 8-261), each with its column and row step:
/// integer samples G and the half samples b, h and j. A position a plane holds
/// itself names that plane twice.
const QUARTER: [[(usize, usize, usize); 2]; 16] = [
    [(G, 0, 0), (G, 0, 0)],
    [(G, 0, 0), (B, 0, 0)],
    [(B, 0, 0), (B, 0, 0)],
    [(B, 0, 0), (G, 1, 0)],
    [(G, 0, 0), (H, 0, 0)],
    [(B, 0, 0), (H, 0, 0)],
    [(B, 0, 0), (J, 0, 0)],
    [(B, 0, 0), (H, 1, 0)],
    [(H, 0, 0), (H, 0, 0)],
    [(H, 0, 0), (J, 0, 0)],
    [(J, 0, 0), (J, 0, 0)],
    [(J, 0, 0), (H, 1, 0)],
    [(H, 0, 0), (G, 0, 1)],
    [(H, 0, 0), (B, 0, 1)],
    [(J, 0, 0), (B, 0, 1)],
    [(B, 0, 1), (H, 1, 0)],
];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Geometry {
    width: usize,
    height: usize,
    border: usize,
}

impl Geometry {
    fn stride(self) -> usize {
        self.width + 2 * self.border
    }

    fn rows(self) -> usize {
        self.height + 2 * self.border
    }

    fn len(self) -> usize {
        self.stride() * self.rows()
    }

    fn at(self, x: usize, y: usize) -> usize {
        y * self.stride() + x
    }

    // Clause 8.4.2.2 reads samples outside the picture at its nearest edge, so
    // every plane repeats its outermost value from three samples past the edge
    // on. A window of `n` samples that starts further out than the border
    // reads the same values at the border, which is at least `n + 3` wide.
    #[inline]
    fn window(self, x: i32, y: i32, n: usize) -> usize {
        let b = self.border as i32;
        let x = x.max(-b).min((self.width + self.border - n) as i32) + b;
        let y = y.max(-b).min((self.height + self.border - n) as i32) + b;
        self.at(x as usize, y as usize)
    }
}

/// A reference picture: every plane padded by replicating its edges, and the
/// luma half-sample planes b, h and j computed once with the six-tap filter.
pub(crate) struct Reference {
    luma: Geometry,
    chroma: Geometry,
    planes: Vec<u8>,
    quarter: [[Range<usize>; 2]; 16],
    chroma_planes: [Vec<u8>; 2],
}

/// Where [`Reference::luma`] finds one block's samples for each vector.
pub(super) struct LumaOffsets<'a> {
    origin: [i32; 2],
    last: [i32; 2],
    stride: usize,
    quarter: &'a [[Range<usize>; 2]; 16],
}

impl LumaOffsets<'_> {
    /// The offsets in [`Reference::luma_planes`] of the two borrows that
    /// [`Reference::luma`] gives for `mv`.
    #[inline]
    pub(super) fn of(&self, mv: Mv) -> [usize; 2] {
        let ([x, y], [right, bottom]) = (self.origin, self.last);
        let x = (x + (mv.x >> 2)).max(0).min(right) as usize;
        let y = (y + (mv.y >> 2)).max(0).min(bottom) as usize;
        let at = y * self.stride + x;
        self.quarter
            .get((mv.x & 3 | (mv.y & 3) << 2) as usize)
            .map_or([0; 2], |[a, b]| [a.start + at, b.start + at])
    }
}

impl Reference {
    /// A reference for pictures of `luma` and `chroma` samples, in `spare`'s
    /// buffers when they have its geometry. Its planes are written by
    /// [`Reference::rows`].
    pub(crate) fn reuse(
        spare: Option<Self>,
        (width, height): (usize, usize),
        chroma: (usize, usize),
    ) -> Result<Self> {
        let luma = Geometry {
            width,
            height,
            border: LUMA_BORDER,
        };
        let chroma = Geometry {
            width: chroma.0,
            height: chroma.1,
            border: CHROMA_BORDER,
        };
        if width % 16 != 0 || height % 16 != 0 {
            return Err(Error::Internal);
        }
        Ok(match spare {
            Some(store) if store.luma == luma && store.chroma == chroma => store,
            _ => Self {
                luma,
                chroma,
                planes: zeros(4 * luma.len())?,
                quarter: QUARTER.map(|pair| {
                    pair.map(|(plane, dx, dy)| {
                        plane * luma.len() + dx + dy * luma.stride()..(plane + 1) * luma.len()
                    })
                }),
                chroma_planes: [zeros(chroma.len())?, zeros(chroma.len())?],
            },
        })
    }

    /// The writers of the Y, Cb and Cr planes, each starting with no rows.
    pub(crate) fn rows(&mut self) -> [Rows<'_>; 3] {
        let [cb, cr] = &mut self.chroma_planes;
        [
            Rows::new(&mut self.planes, self.luma),
            Rows::new(cb, self.chroma),
            Rows::new(cr, self.chroma),
        ]
    }

    /// The samples predicting the luma block whose first sample is at (`x`,
    /// `y`) with the vector `mv`, for blocks up to 16 samples each way: two
    /// borrows, each starting at the block's first sample with rows one
    /// [`Reference::luma_stride`] apart, whose rounded average is the
    /// prediction, each ending with its plane. Both are the same borrow when
    /// one plane holds it.
    #[inline]
    pub(super) fn luma(&self, (x, y): (usize, usize), mv: Mv) -> Result<[&[u8]; 2]> {
        let at = self
            .luma
            .window(x as i32 + (mv.x >> 2), y as i32 + (mv.y >> 2), LUMA_WINDOW);
        let [a, b] = self
            .quarter
            .get((mv.x & 3 | (mv.y & 3) << 2) as usize)
            .ok_or(Error::Internal)?;
        let samples = |plane: &Range<usize>| {
            self.planes
                .get(plane.start + at..plane.end)
                .ok_or(Error::Internal)
        };
        Ok([samples(a)?, samples(b)?])
    }

    /// The offsets of the predictions of the luma block whose first sample
    /// is at (`x`, `y`).
    pub(super) fn luma_offsets(&self, (x, y): (usize, usize)) -> LumaOffsets<'_> {
        let Geometry {
            width,
            height,
            border,
        } = self.luma;
        LumaOffsets {
            origin: [x + border, y + border].map(|v| v as i32),
            last: [width, height].map(|v| (v + 2 * border - LUMA_WINDOW) as i32),
            stride: self.luma.stride(),
            quarter: &self.quarter,
        }
    }

    /// The luma plane and its half-sample planes, one after another.
    pub(super) fn luma_planes(&self) -> &[u8] {
        &self.planes
    }

    pub(super) fn luma_stride(&self) -> usize {
        self.luma.stride()
    }

    /// The window of chroma component `c` (0 for Cb) that predicts the `w` by
    /// `h` block whose first sample is at (`x`, `y`) with the vector `mv`,
    /// and xFracC and yFracC.
    pub(super) fn chroma(
        &self,
        c: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        mv: Mv,
    ) -> Result<(Block<'_>, u8, u8)> {
        let at = self.chroma.window(
            x as i32 + mv.x.div_euclid(8),
            y as i32 + mv.y.div_euclid(8),
            CHROMA_WINDOW,
        );
        let plane = self.chroma_planes.get(c).ok_or(Error::Internal)?;
        let block = Block::new(plane, at, self.chroma.stride(), w + 1, h + 1)
            .map_err(|_| Error::Internal)?;
        Ok((block, mv.x.rem_euclid(8) as u8, mv.y.rem_euclid(8) as u8))
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(super) fn of(planes: &[FramePlane; 3]) -> Self {
        Self::build(None, planes, usize::MAX)
    }

    /// The reference of `planes` in `spare`'s buffers, taking `step` rows
    /// of each plane at a time.
    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(super) fn build(spare: Option<Self>, planes: &[FramePlane; 3], step: usize) -> Self {
        let [y, cb, _] = planes;
        let mut store = Self::reuse(spare, (y.width, y.height), (cb.width, cb.height)).unwrap();
        for (mut rows, plane) in store.rows().into_iter().zip(planes) {
            let mut end: usize = 0;
            while !rows.complete() {
                end = end.saturating_add(step).min(plane.height);
                rows.take(plane, end).unwrap();
            }
        }
        store
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    pub(super) fn planes(&self) -> [FramePlane; 3] {
        let plane = |data: &[u8], g: Geometry| {
            let mut plane = FramePlane::new(g.width, g.height).unwrap();
            for (y, row) in plane.data.chunks_exact_mut(g.width).enumerate() {
                let at = g.at(g.border, g.border + y);
                row.copy_from_slice(&data[at..at + g.width]);
            }
            plane
        };
        [
            plane(&self.planes[..self.luma.len()], self.luma),
            plane(&self.chroma_planes[0], self.chroma),
            plane(&self.chroma_planes[1], self.chroma),
        ]
    }
}

/// The writer of one plane of a [`Reference`]: it copies a picture's rows
/// in order and, for luma, filters each 16-row band of the half-sample
/// planes once the rows it reads are copied.
pub(crate) struct Rows<'a> {
    data: &'a mut [u8],
    g: Geometry,
    copied: usize,
    bands: usize,
}

impl<'a> Rows<'a> {
    fn new(data: &'a mut [u8], g: Geometry) -> Self {
        Self {
            data,
            g,
            copied: 0,
            bands: 0,
        }
    }

    fn band_count(&self) -> usize {
        if self.data.len() == self.g.len() {
            0
        } else {
            (self.g.height + 2 * HALF_MARGIN) / 16
        }
    }

    /// Whether every row is copied and every band filtered.
    pub(crate) fn complete(&self) -> bool {
        self.copied == self.g.height && self.bands == self.band_count()
    }

    /// Copies the rows of `plane` before `end`, which are final, and
    /// filters the bands they complete.
    pub(crate) fn take(&mut self, plane: &FramePlane, end: usize) -> Result<()> {
        crate::kernels::run(
            #[inline(always)]
            move || -> Result<()> {
                let g = self.g;
                if (plane.width, plane.height) != (g.width, g.height) || end > g.height {
                    return Err(Error::Internal);
                }
                let stride = g.stride();
                let count = self.band_count();
                let (store, half) = self.data.split_at_mut(g.len());
                let columns = g.border..g.border + g.width;
                for y in self.copied..end {
                    let row = store
                        .get_mut(g.at(0, g.border + y)..g.at(0, g.border + y + 1))
                        .ok_or(Error::Internal)?;
                    row.get_mut(columns.clone())
                        .ok_or(Error::Internal)?
                        .copy_from_slice(
                            plane
                                .data
                                .get(y * g.width..(y + 1) * g.width)
                                .ok_or(Error::Internal)?,
                        );
                    sides(row, columns.clone())?;
                }
                if self.copied == 0 && end > 0 {
                    ends(store, g, g.border, 0..g.border)?;
                }
                if self.copied < g.height && end == g.height {
                    ends(
                        store,
                        g,
                        g.border + g.height - 1,
                        g.border + g.height..g.rows(),
                    )?;
                }
                self.copied = self.copied.max(end);
                let start = g.border - HALF_MARGIN;
                let columns = start..g.border + g.width + HALF_MARGIN;
                let pixels = crate::kernels::pixels();
                while self.bands < count
                    && (16 * self.bands + 11 <= self.copied || self.copied == g.height)
                {
                    let ty = start + 16 * self.bands;
                    for (plane, (xf, yf)) in
                        half.chunks_exact_mut(g.len()).zip([(2, 0), (0, 2), (2, 2)])
                    {
                        for tx in columns.clone().step_by(16) {
                            let src = Block::new(store, g.at(tx - 2, ty - 2), stride, 21, 21)
                                .map_err(|_| Error::Internal)?;
                            let dst = BlockMut::new(plane, g.at(tx, ty), stride, 16, 16)
                                .map_err(|_| Error::Internal)?;
                            pixels.luma_mc(dst, src, xf, yf);
                        }
                        for row in plane
                            .get_mut(g.at(0, ty)..g.at(0, ty + 16))
                            .ok_or(Error::Internal)?
                            .chunks_exact_mut(stride)
                        {
                            sides(row, columns.clone())?;
                        }
                        if self.bands + 1 == count {
                            ends(plane, g, start, 0..start)?;
                            ends(plane, g, ty + 15, ty + 16..g.rows())?;
                        }
                    }
                    self.bands += 1;
                }
                Ok(())
            },
        )
    }
}

/// Repeats a row's first and last sample of `columns` over the rest of it.
fn sides(row: &mut [u8], columns: Range<usize>) -> Result<()> {
    let left = *row.get(columns.start).ok_or(Error::Internal)?;
    let right = *row
        .get(columns.end.wrapping_sub(1))
        .ok_or(Error::Internal)?;
    row.get_mut(..columns.start)
        .ok_or(Error::Internal)?
        .fill(left);
    row.get_mut(columns.end..)
        .ok_or(Error::Internal)?
        .fill(right);
    Ok(())
}

/// Copies row `from` of the plane over each row in `to`.
fn ends(data: &mut [u8], g: Geometry, from: usize, to: Range<usize>) -> Result<()> {
    let stride = g.stride();
    if data.len() != g.len() || from >= g.rows() || to.end > g.rows() {
        return Err(Error::Internal);
    }
    for y in to {
        data.copy_within(from * stride..(from + 1) * stride, y * stride);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn specified(g: &FramePlane) -> impl Fn(i32, i32, usize) -> u8 + '_ {
        let s = move |x: i32, y: i32| i32::from(g.sample(x, y).unwrap());
        let tap = |f: &dyn Fn(i32) -> i32, c: i32| {
            f(c - 2) - 5 * f(c - 1) + 20 * f(c) + 20 * f(c + 1) - 5 * f(c + 2) + f(c + 3)
        };
        move |x: i32, y: i32, plane: usize| {
            let v = match plane {
                G => s(x, y),
                B => (tap(&|xx| s(xx, y), x) + 16) >> 5,
                H => (tap(&|yy| s(x, yy), y) + 16) >> 5,
                _ => (tap(&|yy| tap(&|xx| s(xx, yy), x), y) + 512) >> 10,
            };
            v.clamp(0, 255) as u8
        }
    }

    fn picture(width: usize, height: usize, seed: u32, kind: u32) -> FramePlane {
        let mut plane = FramePlane::new(width, height).unwrap();
        let mut state = seed;
        for (i, v) in plane.data.iter_mut().enumerate() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *v = match kind {
                0 => (state >> 24) as u8,
                1 if (i % width + i / width) % 2 == 0 => 255,
                1 => 0,
                _ if state >> 31 == 0 => 255,
                _ => 0,
            };
        }
        plane
    }

    #[test]
    fn every_padded_half_sample_and_quarter_phase_matches_the_specification() {
        for (width, height) in [(16, 16), (32, 48)] {
            for kind in 0..3 {
                for step in [1, 5, 13, usize::MAX] {
                    let half = |seed| picture(width / 2, height / 2, seed, 0);
                    let planes = [picture(width, height, 7 + kind, kind), half(1), half(2)];
                    let stale = [picture(width, height, 99, 0), half(3), half(4)];
                    let fresh = Reference::build(None, &planes, step);
                    let spare = Reference::build(None, &stale, 7);
                    let reused = Reference::build(Some(spare), &planes, step);
                    let want = specified(&planes[0]);
                    for r in [&fresh, &reused] {
                        let g = r.luma;
                        let b = g.border as i32;
                        for plane in [G, B, H, J] {
                            for py in 0..g.rows() {
                                for px in 0..g.stride() {
                                    assert_eq!(
                                        r.planes[plane * g.len() + g.at(px, py)],
                                        want(px as i32 - b, py as i32 - b, plane),
                                        "{width}x{height} kind {kind} plane {plane} at ({px}, {py})"
                                    );
                                }
                            }
                        }
                        let stride = r.luma_stride();
                        let quarter = |x: i32, y: i32, f: usize| {
                            let at = |(plane, dx, dy): (usize, usize, usize)| {
                                want(x + dx as i32, y + dy as i32, plane)
                            };
                            let [p, q] = QUARTER[f];
                            crate::kernels::average(at(p), at(q))
                        };
                        for (ox, oy) in [(0, 0), (4, 8), (12, 12)] {
                            for ix in (-60..width as i32 + 60).step_by(5) {
                                for iy in (-60..height as i32 + 60).step_by(9) {
                                    for f in 0..16 {
                                        let mv = Mv {
                                            x: (ix - ox as i32) * 4 + (f % 4) as i32,
                                            y: (iy - oy as i32) * 4 + (f / 4) as i32,
                                        };
                                        let [p, q] = r.luma((ox, oy), mv).unwrap();
                                        for yy in 0..16 {
                                            for xx in 0..16 {
                                                assert_eq!(
                                                    crate::kernels::average(
                                                        p[yy * stride + xx],
                                                        q[yy * stride + xx]
                                                    ),
                                                    quarter(ix + xx as i32, iy + yy as i32, f),
                                                    "{width}x{height} origin ({ox}, {oy}) {mv:?} at ({xx}, {yy})"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
