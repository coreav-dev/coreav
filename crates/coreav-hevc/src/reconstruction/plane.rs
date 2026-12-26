use crate::{Error, Result};
use coreav_kernels_hevc as kernels;
use std::sync::Arc;

/// One component of a picture that later pictures predict from.
///
/// Prediction reads the first `checked` samples without checking that they fit `depth`. They
/// do because each step that writes a picture keeps its samples in range: PCM values have at
/// most the picture's bit depth, and no kernel takes samples out of it. With debug assertions,
/// `check` verifies that before it extends the checked part. Writing samples ends the checked
/// part where the write starts.
///
/// A frame that the caller holds can share the samples. They are written only while nothing else
/// refers to them.
#[derive(Debug)]
pub(crate) struct ReferencePlane<S> {
    samples: Arc<Vec<S>>,
    checked: u32,
    depth: kernels::BitDepth,
}

impl<S: kernels::Sample> ReferencePlane<S> {
    /// Takes samples that have not been checked.
    pub(super) fn unchecked(samples: Vec<S>, depth: kernels::BitDepth) -> Self {
        Self {
            samples: Arc::new(samples),
            checked: 0,
            depth,
        }
    }

    /// Takes finished samples, all of them checked.
    pub(super) fn checked(samples: Vec<S>, depth: kernels::BitDepth) -> Result<Self> {
        let mut plane = Self::unchecked(samples, depth);
        plane.check(plane.samples.len())?;
        Ok(plane)
    }

    /// Extends the checked part to the first `length` samples.
    pub(super) fn check(&mut self, length: usize) -> Result<()> {
        let checked = self.checked as usize;
        if length > checked {
            let added = self
                .samples
                .get(checked..length)
                .ok_or(Error::InvalidData("reference_sample_check"))?;
            if cfg!(debug_assertions) && !kernels::samples_fit(self.depth, added) {
                return Err(Error::InvalidData("reference_sample_range"));
            }
            self.checked = u32::try_from(length).map_err(|_| Error::Limit("picture_samples"))?;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, start: usize, samples: &[S]) -> Result<()> {
        let target = start
            .checked_add(samples.len())
            .and_then(|end| Arc::get_mut(&mut self.samples)?.get_mut(start..end))
            .ok_or(Error::InvalidData("reference_sample_write"))?;
        self.checked = self.checked.min(u32::try_from(start).unwrap_or(u32::MAX));
        target.copy_from_slice(samples);
        Ok(())
    }

    /// The first `rows` rows of a component of `width` by `height` samples.
    pub(super) fn reference(
        &self,
        width: usize,
        height: usize,
        rows: usize,
    ) -> Result<kernels::RefPlane<'_, S>> {
        let length = rows.checked_mul(width).ok_or(Error::Limit("row_address"))?;
        let data = self
            .samples
            .get(..length)
            .ok_or(Error::InvalidData("inter_reference_plane"))?;
        let plane = kernels::RefPlane::prefix(data, width, width, height, rows)?;
        Ok(if length <= self.checked as usize {
            plane.checked_for(self.depth)
        } else {
            plane
        })
    }

    pub(super) fn into_samples(self) -> Vec<S> {
        Arc::unwrap_or_clone(self.samples)
    }

    /// The samples, for a frame that keeps them after the decoder drops this picture.
    pub(super) fn share(&self) -> Arc<Vec<S>> {
        Arc::clone(&self.samples)
    }

    /// Whether nothing else refers to the samples, so that another picture can use the memory.
    pub(super) fn is_unshared(&mut self) -> bool {
        Arc::get_mut(&mut self.samples).is_some()
    }

    #[cfg(test)]
    pub(super) fn checked_samples(&self) -> usize {
        self.checked as usize
    }

    #[cfg(test)]
    pub(crate) fn samples_mut(&mut self) -> &mut [S] {
        self.checked = 0;
        Arc::make_mut(&mut self.samples).as_mut_slice()
    }
}

impl<S> core::ops::Deref for ReferencePlane<S> {
    type Target = [S];

    fn deref(&self) -> &[S] {
        &self.samples
    }
}

#[cfg(test)]
impl<S: PartialEq> PartialEq for ReferencePlane<S> {
    fn eq(&self, other: &Self) -> bool {
        self.samples == other.samples
    }
}

#[cfg(test)]
impl<S: PartialEq> PartialEq<Vec<S>> for ReferencePlane<S> {
    fn eq(&self, other: &Vec<S>) -> bool {
        *self.samples == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interpolate(plane: &ReferencePlane<u16>, rows: usize) -> Result<Vec<i32>> {
        let mut output = vec![0; 64];
        kernels::interpolate_inter(
            kernels::InterPrediction {
                depth: plane.depth,
                component: kernels::Component::Luma,
                x: 8,
                y: 0,
                motion: kernels::MotionVector { x: 1, y: 0 },
            },
            plane.reference(32, 32, rows)?,
            kernels::RectMut::new(&mut output, 8, 8, 8)?,
        )?;
        Ok(output)
    }

    #[test]
    fn samples_above_the_depth_are_refused_when_checked_and_when_read_unchecked() -> Result<()> {
        for bits in [8, 10] {
            let depth = kernels::BitDepth::new(bits)?;
            let mut samples = vec![(1 << bits) - 1; 32 * 32];
            samples[3 * 32 + 9] = 1 << bits;
            assert!(ReferencePlane::checked(samples.clone(), depth).is_err());
            let mut plane = ReferencePlane::unchecked(samples, depth);
            assert!(interpolate(&plane, 32).is_err());
            plane.check(3 * 32)?;
            assert!(plane.check(4 * 32).is_err());
            assert_eq!(plane.checked, 3 * 32);
            assert!(interpolate(&plane, 32).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_write_ends_the_checked_part_and_checked_reads_match_unchecked_reads() -> Result<()> {
        let depth = kernels::BitDepth::new(8)?;
        let samples: Vec<u16> = (0..32 * 32).map(|n| (n * 37 % 256) as u16).collect();
        let mut plane = ReferencePlane::checked(samples.clone(), depth)?;
        let unchecked = ReferencePlane::unchecked(samples, depth);
        assert_eq!(interpolate(&plane, 32)?, interpolate(&unchecked, 32)?);
        plane.write(5 * 32 + 9, &[256])?;
        assert_eq!(plane.checked, 5 * 32 + 9);
        assert!(interpolate(&plane, 32).is_err());
        assert!(plane.check(32 * 32).is_err());
        plane.write(5 * 32 + 9, &[255])?;
        plane.check(32 * 32)?;
        interpolate(&plane, 32)?;
        assert!(plane.write(32 * 32, &[0]).is_err());
        assert!(plane.check(32 * 32 + 1).is_err());
        Ok(())
    }

    #[test]
    fn only_rows_inside_the_checked_part_are_read_without_a_check() -> Result<()> {
        let depth = kernels::BitDepth::new(8)?;
        let mut plane = ReferencePlane::unchecked(vec![255; 32 * 32], depth);
        plane.check(20 * 32)?;
        Arc::make_mut(&mut plane.samples)[3 * 32 + 9] = 256;
        for rows in [8, 19, 20] {
            assert!(interpolate(&plane, rows).is_ok(), "{rows}");
        }
        for rows in [21, 22, 32] {
            assert!(interpolate(&plane, rows).is_err(), "{rows}");
        }
        plane.checked -= 1;
        assert!(interpolate(&plane, 19).is_ok());
        assert!(interpolate(&plane, 20).is_err());
        Ok(())
    }
}
