use super::{Cell, Frame, Motion, ReferenceState, RetainedPicture, Storage, Stored, raster};
use crate::{Error, PictureInfo, Result, dpb::ReferenceIdentity};
use std::sync::RwLockReadGuard;

mod store;
pub(crate) use store::{RowPublisher, RowStore};

#[derive(Clone, Copy)]
pub(crate) enum ReadSupport {
    Samples { component: usize, last_row: usize },
    Motion { row: usize },
}

pub(crate) struct ReferenceRead<'a> {
    picture: ReadPicture<'a>,
    support: ReadSupport,
}

enum ReadPicture<'a> {
    Complete(&'a RetainedPicture),
    Building(RwLockReadGuard<'a, Option<RetainedPicture>>),
}

/// A reference picture that has been looked up. It holds no lock, so it can be kept while
/// other references are read.
#[derive(Clone, Copy)]
pub(crate) enum Reference<'a> {
    Complete(&'a RetainedPicture),
    Building(&'a RowStore, ReferenceIdentity),
}

impl<'a> Reference<'a> {
    pub(crate) fn info(self) -> Result<PictureInfo> {
        match self {
            Self::Complete(picture) => Ok(picture.info),
            Self::Building(rows, identity) => rows.info(identity, rows.generation()),
        }
    }

    /// Waits until the rows in `support` are ready, and keeps them readable while the result
    /// lives.
    pub(crate) fn read(self, support: ReadSupport) -> Result<ReferenceRead<'a>> {
        match self {
            Self::Complete(picture) => Ok(ReferenceRead::new(picture, support)),
            Self::Building(rows, identity) => rows.read(identity, rows.generation(), support),
        }
    }
}

pub(super) struct MotionProbe<'a> {
    pub(super) motion: Option<Motion>,
    pub(super) reference: Option<&'a ReferenceState>,
}

impl<'a> ReferenceRead<'a> {
    pub(crate) fn new(picture: &'a RetainedPicture, support: ReadSupport) -> Self {
        Self {
            picture: ReadPicture::Complete(picture),
            support,
        }
    }

    fn guarded(
        picture: RwLockReadGuard<'a, Option<RetainedPicture>>,
        support: ReadSupport,
    ) -> Self {
        Self {
            picture: ReadPicture::Building(picture),
            support,
        }
    }

    fn picture(&self) -> Result<&RetainedPicture> {
        match &self.picture {
            ReadPicture::Complete(picture) => Ok(picture),
            ReadPicture::Building(picture) => picture
                .as_ref()
                .ok_or(Error::Internal("reference_row_storage")),
        }
    }

    pub(super) fn plane<S: Stored>(&self) -> Result<coreav_kernels_hevc::RefPlane<'_, S>> {
        let ReadSupport::Samples {
            component,
            last_row,
        } = self.support
        else {
            return Err(Error::Internal("reference_read_kind"));
        };
        let scale = match component {
            0 => 1,
            1 | 2 => 2,
            _ => return Err(Error::InvalidData("inter_reference_plane")),
        };
        let picture = self.picture()?;
        let width = picture.info.width as usize / scale;
        let height = picture.info.height as usize / scale;
        let rows = last_row
            .checked_add(1)
            .filter(|rows| *rows <= height)
            .ok_or(Error::InvalidData("inter_reference_rows"))?;
        S::get(&picture.planes)?
            .get(component)
            .ok_or(Error::InvalidData("inter_reference_plane"))?
            .reference(width, height, rows)
    }

    pub(super) fn motion(&self, x: usize, y: usize) -> Result<MotionProbe<'_>> {
        let ReadSupport::Motion { row } = self.support else {
            return Err(Error::Internal("reference_read_kind"));
        };
        let picture = self.picture()?;
        if x >= picture.info.width as usize || y >= picture.info.height as usize || y > row {
            return Err(Error::InvalidData("inter_collocated_position"));
        }
        let motion = picture
            .cells
            .get((y / 4) * (picture.info.width as usize / 4) + x / 4)
            .ok_or(Error::InvalidData("inter_collocated_cell"))?
            .motion();
        Ok(MotionProbe {
            motion,
            reference: picture.reference.as_ref(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct SampleRows<'a> {
    pub(super) origin: usize,
    pub(super) above: Option<&'a Storage<raster::Lines>>,
    pub(super) above_y: usize,
}

impl<'a> SampleRows<'a> {
    pub(super) fn cell_index(self, frame: &Frame, x: usize, y: usize) -> Result<usize> {
        self.cell_at(frame.info, x, y)
    }

    pub(super) fn cell_at(self, info: crate::PictureInfo, x: usize, y: usize) -> Result<usize> {
        let width = info.width as usize;
        if x >= width || y >= info.height as usize || y < self.origin {
            return Err(Error::InvalidData("intra_cell_address"));
        }
        if self.origin % 4 != 0 {
            return Err(Error::InvalidData("row_origin"));
        }
        Ok((y - self.origin) / 4 * (width / 4) + x / 4)
    }

    pub(super) fn cell(self, frame: &Frame, x: usize, y: usize) -> Result<&Cell> {
        frame
            .cells
            .get(self.cell_index(frame, x, y)?)
            .ok_or(Error::InvalidData("intra_cell_address"))
    }

    pub(super) const fn full() -> Self {
        Self {
            origin: 0,
            above: None,
            above_y: 0,
        }
    }

    pub(super) fn offset(self, component: usize, width: usize) -> Result<usize> {
        let scale = match component {
            0 => 1,
            1 | 2 => 2,
            _ => return Err(Error::InvalidData("row_component")),
        };
        if self.origin % 4 != 0 {
            return Err(Error::InvalidData("row_origin"));
        }
        (self.origin / scale)
            .checked_mul(width)
            .ok_or(Error::Limit("row_address"))
    }

    /// Returns the samples of row `y` from column `x` on, and those of the rows below it in
    /// the same storage.
    #[inline(always)]
    pub(super) fn samples<S: Stored>(
        self,
        planes: &'a [Vec<S>; 3],
        component: usize,
        width: usize,
        x: usize,
        y: usize,
    ) -> Result<&'a [S]> {
        let offset = self.offset(component, width)?;
        let scale = if component == 0 { 1 } else { 2 };
        if let Some(above) = self.above {
            if y.checked_add(1) == Some(self.above_y / scale) {
                return S::get(above)?
                    .intra
                    .get(component)
                    .and_then(|plane| plane.get(x..))
                    .ok_or(Error::InvalidData("row_intra_border"));
            }
        }
        y.checked_mul(width)
            .and_then(|n| n.checked_add(x))
            .and_then(|n| n.checked_sub(offset))
            .and_then(|n| planes.get(component).and_then(|plane| plane.get(n..)))
            .ok_or(Error::InvalidData("intra_reference_sample"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_capabilities_separate_motion_from_filtered_component_prefixes() -> Result<()> {
        let info = crate::PictureInfo {
            width: 32,
            height: 32,
            visible_width: 32,
            visible_height: 32,
            bit_depth: 8,
            profile_idc: 1,
            ctb_log2: 4,
            tiles: false,
            wpp: false,
            conformance_window: [0; 4],
            vui: Default::default(),
        };
        let picture = RetainedPicture::for_test(0, info, None);
        let motion = ReferenceRead::new(&picture, ReadSupport::Motion { row: 15 });
        assert!(motion.motion(0, 15)?.motion.is_none());
        assert!(matches!(
            motion.motion(0, 16),
            Err(Error::InvalidData("inter_collocated_position"))
        ));
        assert!(matches!(
            motion.plane::<u8>(),
            Err(Error::Internal("reference_read_kind"))
        ));
        let samples = ReferenceRead::new(
            &picture,
            ReadSupport::Samples {
                component: 0,
                last_row: 15,
            },
        );
        assert!(matches!(
            samples.motion(0, 0),
            Err(Error::Internal("reference_read_kind"))
        ));
        let plane = samples.plane::<u8>()?;
        let mut output = [0; 16];
        let config = coreav_kernels_hevc::InterPrediction {
            depth: coreav_kernels_hevc::BitDepth::new(8)?,
            component: coreav_kernels_hevc::Component::Luma,
            x: 0,
            y: 12,
            motion: coreav_kernels_hevc::MotionVector { x: 0, y: 0 },
        };
        coreav_kernels_hevc::interpolate_inter(
            config,
            plane,
            coreav_kernels_hevc::RectMut::new(&mut output, 4, 4, 4)?,
        )?;
        assert!(
            coreav_kernels_hevc::interpolate_inter(
                coreav_kernels_hevc::InterPrediction { y: 13, ..config },
                plane,
                coreav_kernels_hevc::RectMut::new(&mut output, 4, 4, 4)?
            )
            .is_err()
        );
        assert!(
            ReferenceRead::new(
                &picture,
                ReadSupport::Samples {
                    component: 0,
                    last_row: usize::MAX
                }
            )
            .plane::<u8>()
            .is_err()
        );
        Ok(())
    }
}
