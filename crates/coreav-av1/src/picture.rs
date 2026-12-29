//! The samples of a decoded frame, as the caller reads them.

use std::sync::{Arc, OnceLock};

use crate::error::Result;
use crate::recon::SharedFrame;
use crate::stored::{Final, Stored};
use crate::threads::Order;

/// The samples of a decoded frame: its planes cropped to the frame's size.
#[derive(Clone, Debug)]
pub struct Picture {
    stored: Arc<Stored>,
    /// With threads, the number of the first frame after those this one is
    /// given out after.
    decoded: Option<(Arc<Order>, u64)>,
    samples: OnceLock<Arc<Final>>,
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
        stored: Arc<Stored>,
        decoded: Option<(Arc<Order>, u64)>,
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
            stored,
            decoded,
            samples: OnceLock::new(),
            sizes: [(width, height), chroma, chroma],
            num_planes,
            bit_depth,
        }
    }

    pub(crate) fn stored(&self) -> &Arc<Stored> {
        &self.stored
    }

    #[cfg(test)]
    pub(crate) fn samples(&self) -> Arc<Final> {
        self.stored.samples().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Waits until the frame is decoded, with
    /// [`Parser::with_threads`](crate::Parser::with_threads), and returns
    /// the first error of the frames up to it in decoding order. The threads
    /// stop with their parser: a frame they had not finished by then is an
    /// error.
    pub fn wait(&self) -> Result<()> {
        if self.samples.get().is_some() {
            return Ok(());
        }
        if let Some((order, end)) = &self.decoded {
            order.wait(*end)?;
        }
        let samples = self.stored.samples()?;
        self.samples.get_or_init(|| samples);
        Ok(())
    }

    /// Whether [`Picture::wait`] returns without waiting.
    pub fn is_ready(&self) -> bool {
        let decoded = self.decoded.as_ref();
        self.samples.get().is_some() || decoded.is_none_or(|(order, end)| order.is_finished(*end))
    }

    /// The bytes the picture keeps allocated, once decoded, for as long as it
    /// or a reference slot holds the frame.
    pub fn held_bytes(&self) -> u64 {
        self.stored.bytes()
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

    /// Row `y` of `plane`, or `None` outside the plane. Waits for the frame,
    /// and is `None` when [`Picture::wait`] returns an error.
    pub fn row(&self, plane: usize, y: usize) -> Option<Row<'_>> {
        let (width, height) = self.size(plane)?;
        if y >= height {
            return None;
        }
        self.wait().ok()?;
        Some(match &***self.samples.get()? {
            SharedFrame::Eight(p) => Row::Eight(p.row(plane, y, width)?),
            SharedFrame::High(p) => Row::High(p.row(plane, y, width)?),
        })
    }
}
