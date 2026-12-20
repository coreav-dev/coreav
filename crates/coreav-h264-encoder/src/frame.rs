#![forbid(unsafe_code)]

use super::*;
use coreav_kernels_h264::{Block, BlockMut};
use std::{
    ops::Range,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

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

impl Reference {
    /// The reference made of a finished picture's planes, in `spare`'s
    /// buffers when they have its geometry, on up to `threads` threads.
    pub(crate) fn build(
        spare: Option<Self>,
        planes: &[FramePlane; 3],
        threads: usize,
    ) -> Result<Self> {
        let [y, cb, cr] = planes;
        let luma = Geometry {
            width: y.width,
            height: y.height,
            border: LUMA_BORDER,
        };
        let chroma = Geometry {
            width: cb.width,
            height: cb.height,
            border: CHROMA_BORDER,
        };
        if (cr.width, cr.height) != (cb.width, cb.height)
            || luma.width % 16 != 0
            || luma.height % 16 != 0
        {
            return Err(Error::Internal);
        }
        let mut store = match spare {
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
        };
        let (g, half) = store.planes.split_at_mut(luma.len());
        copy(g, luma, y)?;
        half_planes(g, luma, half, threads)?;
        for (plane, source) in store.chroma_planes.iter_mut().zip([cb, cr]) {
            copy(plane, chroma, source)?;
        }
        Ok(store)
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
        Self::build(None, planes, 1).unwrap()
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

fn half_planes(g: &[u8], luma: Geometry, planes: &mut [u8], threads: usize) -> Result<()> {
    let stride = luma.stride();
    let start = luma.border - HALF_MARGIN;
    let columns = start..luma.border + luma.width + HALF_MARGIN;
    let rows = start..luma.border + luma.height + HALF_MARGIN;
    let count = rows.len() / 16;
    let band = 16 * stride;
    let mut bands = Vec::new();
    bands
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    let mut planes = planes.chunks_exact_mut(luma.len());
    let (Some(b), Some(h), Some(j)) = (planes.next(), planes.next(), planes.next()) else {
        return Err(Error::Internal);
    };
    let [sb, sh, sj] = [&mut *b, &mut *h, &mut *j].map(|plane| {
        plane
            .get_mut(start * stride..start * stride + count * band)
            .map(|plane| plane.chunks_exact_mut(band))
    });
    for ((b, h), j) in sb
        .ok_or(Error::Internal)?
        .zip(sh.ok_or(Error::Internal)?)
        .zip(sj.ok_or(Error::Internal)?)
    {
        bands.push(Mutex::new([b, h, j]));
    }
    let next = AtomicUsize::new(0);
    let work = || -> Result<()> {
        let pixels = crate::kernels::pixels();
        loop {
            let k = next.fetch_add(1, Ordering::Relaxed);
            let Some(band) = bands.get(k) else {
                return Ok(());
            };
            let mut band = band.lock().map_err(|_| Error::Internal)?;
            let ty = start + 16 * k;
            for (plane, (xf, yf)) in band.iter_mut().zip([(2, 0), (0, 2), (2, 2)]) {
                for tx in columns.clone().step_by(16) {
                    let src = Block::new(g, luma.at(tx - 2, ty - 2), stride, 21, 21)
                        .map_err(|_| Error::Internal)?;
                    let dst =
                        BlockMut::new(plane, tx, stride, 16, 16).map_err(|_| Error::Internal)?;
                    pixels.luma_mc(dst, src, xf, yf);
                }
            }
        }
    };
    let work = &work;
    let filtered = std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..threads.min(count))
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let mut result = work();
        for helper in helpers {
            result = result.and(helper.join().unwrap_or(Err(Error::Internal)));
        }
        result
    });
    filtered?;
    for plane in [b, h, j] {
        extend(plane, luma, columns.clone(), rows.clone())?;
    }
    Ok(())
}

fn copy(data: &mut [u8], g: Geometry, plane: &FramePlane) -> Result<()> {
    if (plane.width, plane.height) != (g.width, g.height) {
        return Err(Error::Internal);
    }
    for (y, row) in plane.data.chunks_exact(plane.width).enumerate() {
        let at = g.at(g.border, g.border + y);
        data.get_mut(at..at + g.width)
            .ok_or(Error::Internal)?
            .copy_from_slice(row);
    }
    extend(
        data,
        g,
        g.border..g.border + g.width,
        g.border..g.border + g.height,
    )
}

fn extend(data: &mut [u8], g: Geometry, columns: Range<usize>, rows: Range<usize>) -> Result<()> {
    let stride = g.stride();
    if data.len() != g.len()
        || columns.is_empty()
        || rows.is_empty()
        || columns.end > stride
        || rows.end > g.rows()
    {
        return Err(Error::Internal);
    }
    for row in data
        .chunks_exact_mut(stride)
        .take(rows.end)
        .skip(rows.start)
    {
        let left = *row.get(columns.start).ok_or(Error::Internal)?;
        let right = *row.get(columns.end - 1).ok_or(Error::Internal)?;
        row.get_mut(..columns.start)
            .ok_or(Error::Internal)?
            .fill(left);
        row.get_mut(columns.end..)
            .ok_or(Error::Internal)?
            .fill(right);
    }
    let first = rows.start * stride;
    for y in 0..rows.start {
        data.copy_within(first..first + stride, y * stride);
    }
    let last = (rows.end - 1) * stride;
    for y in rows.end..g.rows() {
        data.copy_within(last..last + stride, y * stride);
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
                for threads in [1, 3] {
                    let half = |seed| picture(width / 2, height / 2, seed, 0);
                    let planes = [picture(width, height, 7 + kind, kind), half(1), half(2)];
                    let stale = [picture(width, height, 99, 0), half(3), half(4)];
                    let fresh = Reference::build(None, &planes, threads).unwrap();
                    let spare = Reference::build(None, &stale, 2).unwrap();
                    let reused = Reference::build(Some(spare), &planes, threads).unwrap();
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
