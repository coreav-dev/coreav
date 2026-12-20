#![forbid(unsafe_code)]

use super::*;
use coreav_kernels_h264::Block;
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

const G: u8 = 0;
const B: u8 = 1;
const H: u8 = 2;
const J: u8 = 3;

/// For each `xFracL + 4 * yFracL`, the two planes whose rounded average is the
/// prediction (Equations 8-250 to 8-261), each with its column and row step:
/// integer samples G and the half samples b, h and j. A position the plane
/// holds itself names it twice.
const QUARTER: [[(u8, usize, usize); 2]; 16] = [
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
        let x = x.clamp(-b, (self.width + self.border - n) as i32) + b;
        let y = y.clamp(-b, (self.height + self.border - n) as i32) + b;
        self.at(x as usize, y as usize)
    }
}

/// The luma samples predicting a block, starting at its first sample, one
/// stride apart: one plane, or two whose rounded average is the prediction.
pub(super) enum Samples<'a> {
    One(&'a [u8]),
    Two([&'a [u8]; 2]),
}

/// A reference picture: every plane padded by replicating its edges, and the
/// luma half-sample planes b, h and j computed once with the six-tap filter.
pub(crate) struct Reference {
    luma: Geometry,
    chroma: Geometry,
    planes: [Vec<u8>; 4],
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
                planes: [
                    zeros(luma.len())?,
                    zeros(luma.len())?,
                    zeros(luma.len())?,
                    zeros(luma.len())?,
                ],
                chroma_planes: [zeros(chroma.len())?, zeros(chroma.len())?],
            },
        };
        let [g, b, h, j] = &mut store.planes;
        copy(g, luma, y)?;
        half_planes(g, luma, [b, h, j], threads)?;
        for (plane, source) in store.chroma_planes.iter_mut().zip([cb, cr]) {
            copy(plane, chroma, source)?;
        }
        Ok(store)
    }

    pub(super) fn luma_stride(&self) -> usize {
        self.luma.stride()
    }

    /// The samples predicting the luma block whose first sample is at (`x`,
    /// `y`) with the vector `mv`, for blocks up to 16 samples each way.
    #[inline]
    pub(super) fn luma(&self, x: usize, y: usize, mv: Mv) -> Result<Samples<'_>> {
        let at = self.luma.window(
            x as i32 + mv.x.div_euclid(4),
            y as i32 + mv.y.div_euclid(4),
            LUMA_WINDOW,
        );
        let stride = self.luma.stride();
        let [first, second] = *QUARTER
            .get((mv.x.rem_euclid(4) + 4 * mv.y.rem_euclid(4)) as usize)
            .ok_or(Error::Internal)?;
        let samples = |(plane, dx, dy): (u8, usize, usize)| {
            self.planes
                .get(usize::from(plane))
                .and_then(|plane| plane.get(at + dx + dy * stride..))
                .ok_or(Error::Internal)
        };
        Ok(if first == second {
            Samples::One(samples(first)?)
        } else {
            Samples::Two([samples(first)?, samples(second)?])
        })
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
            plane(&self.planes[0], self.luma),
            plane(&self.chroma_planes[0], self.chroma),
            plane(&self.chroma_planes[1], self.chroma),
        ]
    }
}

fn half_planes(g: &[u8], luma: Geometry, planes: [&mut Vec<u8>; 3], threads: usize) -> Result<()> {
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
    let [b, h, j] = planes;
    let [sb, sh, sj] = [&mut **b, &mut **h, &mut **j].map(|plane| {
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
