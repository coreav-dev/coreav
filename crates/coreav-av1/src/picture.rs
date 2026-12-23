//! The samples of a decoded frame, as the caller reads them.

use std::sync::Arc;

use crate::recon::Samples;

/// The samples of a decoded frame: its planes cropped to the frame's size.
#[derive(Debug)]
pub struct Picture {
    samples: Arc<Samples>,
    sizes: [(usize, usize); 3],
    num_planes: usize,
    bit_depth: u8,
}

/// One row of a plane's samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row<'a> {
    /// The samples of an 8-bit frame.
    Eight(&'a [u8]),
    /// The samples of a 10- or 12-bit frame.
    High(&'a [u16]),
}

impl Picture {
    /// The samples of a frame of `width` by `height` luma samples.
    pub(crate) fn new(
        samples: Arc<Samples>,
        width: usize,
        height: usize,
        subsampling: (bool, bool),
        num_planes: usize,
        bit_depth: u8,
    ) -> Picture {
        let chroma = (
            (width + usize::from(subsampling.0)) >> u8::from(subsampling.0),
            (height + usize::from(subsampling.1)) >> u8::from(subsampling.1),
        );
        Picture {
            samples,
            sizes: [(width, height), chroma, chroma],
            num_planes,
            bit_depth,
        }
    }

    pub(crate) fn samples(&self) -> &Arc<Samples> {
        &self.samples
    }

    /// `BitDepth`.
    pub fn bit_depth(&self) -> u8 {
        self.bit_depth
    }

    /// The number of planes: 1 for monochrome frames, otherwise 3 (Y, U, V).
    pub fn planes(&self) -> usize {
        self.num_planes
    }

    /// The width and height of `plane` in samples, or `None` past the last
    /// plane.
    pub fn size(&self, plane: usize) -> Option<(usize, usize)> {
        (plane < self.num_planes)
            .then(|| self.sizes.get(plane).copied())
            .flatten()
    }

    /// Row `y` of `plane`, or `None` outside the plane.
    pub fn row(&self, plane: usize, y: usize) -> Option<Row<'_>> {
        let (width, height) = self.size(plane)?;
        if y >= height {
            return None;
        }
        Some(match &*self.samples {
            Samples::Eight(p) => Row::Eight(p.row(plane, y, width)?),
            Samples::High(p) => Row::High(p.row(plane, y, width)?),
        })
    }
}
