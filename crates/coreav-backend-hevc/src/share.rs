//! Frames that share the decoder's samples instead of copying them.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use coreav_decode::Error;
use coreav_frame::{Chroma, Picture, PixelFormat, Plane};
use coreav_hevc::PictureInfo;

use crate::{invalid, limit};

const SHARED: PixelFormat = PixelFormat::Yuv {
    chroma: Chroma::Cs420,
    depth: 8,
};

/// The bytes that frames outside the decoder share with it.
#[derive(Default)]
pub(super) struct Shares(Arc<Totals>);

#[derive(Default)]
struct Totals {
    bytes: AtomicUsize,
    hidden: AtomicUsize,
    #[cfg(test)]
    refused: std::sync::atomic::AtomicBool,
}

/// One frame's part of [`Shares`], until its last plane is gone.
struct Share {
    totals: Arc<Totals>,
    bytes: usize,
    hidden: usize,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.totals.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
        self.totals.hidden.fetch_sub(self.hidden, Ordering::Relaxed);
    }
}

struct SharedPlane {
    samples: Arc<Vec<u8>>,
    _share: Arc<Share>,
}

impl AsRef<[u8]> for SharedPlane {
    fn as_ref(&self) -> &[u8] {
        &self.samples
    }
}

/// Allocations of a shared frame beside its plane records.
pub(super) const RECORD_BYTES: usize = core::mem::size_of::<Share>()
    + 3 * core::mem::size_of::<SharedPlane>()
    + 8 * core::mem::size_of::<usize>();

/// Sixteen references, the current picture and three that wait for reuse, each with block data of
/// two thirds of its samples, in units of one picture's samples.
const PICTURES: usize = 34;

/// The bytes of a picture's samples, and those that cropping hides from a frame.
fn sizes(info: PictureInfo) -> Option<(usize, usize)> {
    let bytes = |width: u32, height: u32| {
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(3)?
            .checked_div(2)
    };
    let coded = bytes(info.width, info.height)?;
    Some((
        coded,
        coded.checked_sub(bytes(info.visible_width, info.visible_height)?)?,
    ))
}

impl Shares {
    /// Whether a frame may share this picture.
    ///
    /// Its rows must lie in memory as a copy's would: bytes, from the first sample, without
    /// padding. The frames that the caller keeps must fit in the memory limit beside what the
    /// decoder has charged, which `fits` tells, and the rows that cropping hides in them must
    /// take less memory than one copy. A caller that keeps its frames gets copies from then on.
    ///
    /// Hidden rows stay charged while a frame is held, and a copy has none. A cropped picture is
    /// shared only while the pictures that the decoder can still allocate at this size fit too.
    /// That keeps this charge from refusing later pictures, except near the limit when the size
    /// grows or the decoder's other memory does.
    pub(super) fn admits(&self, info: PictureInfo, fits: impl FnOnce(usize) -> bool) -> bool {
        let [left, right, top, _] = info.conformance_window;
        if info.bit_depth != 8 || [left, right, top] != [0; 3] {
            return false;
        }
        #[cfg(test)]
        if self.0.refused.load(Ordering::Relaxed) {
            return false;
        }
        sizes(info).is_some_and(|(bytes, hidden)| {
            let held = self.hidden();
            held.saturating_add(hidden) <= bytes - hidden
                && self
                    .0
                    .bytes
                    .load(Ordering::Relaxed)
                    .saturating_sub(held)
                    .checked_add(bytes)
                    .and_then(|total| total.checked_add(RECORD_BYTES))
                    .and_then(|total| {
                        let more = if hidden == 0 { 0 } else { PICTURES };
                        total.checked_add(bytes.checked_mul(more)?)
                    })
                    .is_some_and(fits)
        })
    }

    /// The bytes that cropping hides in all shared frames. A copy would not hold them, so they
    /// stay charged to the decoder until the frames are gone.
    pub(super) fn hidden(&self) -> usize {
        self.0.hidden.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.0.bytes.load(Ordering::Relaxed)
    }

    /// Whether every later frame is a copy.
    #[cfg(test)]
    pub(super) fn refuse(&self, refused: bool) {
        self.0.refused.store(refused, Ordering::Relaxed);
    }

    /// What a queued shared frame takes beside its visible samples.
    pub(super) fn extra(info: PictureInfo) -> Option<usize> {
        sizes(info)?.1.checked_add(RECORD_BYTES)
    }

    /// Stands in for a shared picture until it is reconstructed, and counts as it would.
    pub(super) fn placeholder(&self, info: PictureInfo) -> Result<Picture, Error> {
        let share = self.share(info)?;
        let samples = Arc::new(vec![0]);
        frame(1, 1, [(); 3].map(|()| Arc::clone(&samples)), &share)
    }

    /// No HEVC picture is this small.
    pub(super) fn is_placeholder(picture: &Picture) -> bool {
        (picture.width(), picture.height()) == (1, 1)
    }

    /// The visible part of whole planes, as a picture that keeps them.
    pub(super) fn picture(
        &self,
        info: PictureInfo,
        planes: [Arc<Vec<u8>>; 3],
    ) -> Result<Picture, Error> {
        frame(
            info.visible_width,
            info.visible_height,
            planes,
            &self.share(info)?,
        )
    }

    fn share(&self, info: PictureInfo) -> Result<Arc<Share>, Error> {
        let (bytes, hidden) = sizes(info).ok_or(limit("HEVC output size overflow"))?;
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.0.hidden.fetch_add(hidden, Ordering::Relaxed);
        Ok(Arc::new(Share {
            totals: Arc::clone(&self.0),
            bytes,
            hidden,
        }))
    }
}

fn frame(
    width: u32,
    height: u32,
    planes: [Arc<Vec<u8>>; 3],
    share: &Arc<Share>,
) -> Result<Picture, Error> {
    let mut shared = Vec::new();
    shared
        .try_reserve_exact(planes.len())
        .map_err(|_| limit("HEVC plane allocation"))?;
    for (samples, scale) in planes.into_iter().zip([1, 2, 2]) {
        let stride = (width as usize).div_ceil(scale);
        let length = stride
            .checked_mul((height as usize).div_ceil(scale))
            .filter(|length| *length <= samples.len())
            .ok_or(invalid("HEVC plane is short"))?;
        let owner = Arc::new(SharedPlane {
            samples,
            _share: Arc::clone(share),
        });
        shared.push(Plane::shared(owner, 0..length, stride));
    }
    Ok(Picture::new(width, height, SHARED, shared)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(width: u32, height: u32, bit_depth: u32, window: [u32; 4]) -> PictureInfo {
        let [left, right, top, bottom] = window;
        PictureInfo {
            width,
            height,
            visible_width: width - 2 * (left + right),
            visible_height: height - 2 * (top + bottom),
            bit_depth,
            profile_idc: 1,
            ctb_log2: 4,
            tiles: false,
            wpp: false,
            conformance_window: window,
            vui: Default::default(),
        }
    }

    fn planes(info: PictureInfo) -> [Arc<Vec<u8>>; 3] {
        let luma = info.width as usize * info.height as usize;
        [luma, luma / 4, luma / 4].map(|length| Arc::new((0..length).map(|n| n as u8).collect()))
    }

    #[test]
    fn only_pictures_laid_out_like_a_copy_are_shared() {
        let shares = Shares::default();
        for (window, depth, shared) in [
            ([0; 4], 8, true),
            ([0, 0, 0, 4], 8, true),
            ([0; 4], 10, false),
            ([1, 0, 0, 0], 8, false),
            ([0, 1, 0, 0], 8, false),
            ([0, 0, 1, 0], 8, false),
        ] {
            let info = info(64, 32, depth, window);
            assert_eq!(shares.admits(info, |_| true), shared, "{window:?} {depth}");
        }
    }

    #[test]
    fn a_shared_picture_counts_until_its_last_plane_is_gone() -> Result<(), Error> {
        let info = info(64, 32, 8, [0, 0, 0, 4]);
        let shares = Shares::default();
        let samples = planes(info);
        let picture = shares.picture(info, samples.clone())?;
        assert_eq!(picture.packed_len(), 64 * 24 * 3 / 2);
        let lengths: Vec<usize> = picture.planes().iter().map(|p| p.data().len()).collect();
        assert_eq!(lengths, [64 * 24, 32 * 12, 32 * 12]);
        assert!((0..3).all(|plane| {
            let packed: Vec<u8> = picture.rows(plane).flatten().copied().collect();
            samples
                .get(plane)
                .is_some_and(|samples| samples.starts_with(&packed))
        }));
        assert_eq!(shares.bytes(), 3072);
        let plane = picture.planes().last().cloned();
        let clone = picture.clone();
        drop(picture);
        assert_eq!(shares.bytes(), 3072);
        drop(clone);
        assert_eq!(shares.bytes(), 3072);
        drop(plane);
        assert_eq!(shares.bytes(), 0);
        assert!(
            samples
                .iter()
                .all(|samples| Arc::strong_count(samples) == 1)
        );
        Ok(())
    }

    #[test]
    fn frames_beyond_the_memory_limit_are_not_shared() -> Result<(), Error> {
        let info = info(64, 32, 8, [0; 4]);
        let shares = Shares::default();
        let two = 2 * 3072 + RECORD_BYTES;
        for (free, admitted) in [(two - 1, false), (two, true)] {
            let held = shares.picture(info, planes(info))?;
            assert_eq!(shares.admits(info, |bytes| bytes <= free), admitted);
            drop(held);
            assert!(shares.admits(info, |bytes| bytes <= free));
        }
        Ok(())
    }

    #[test]
    fn rows_hidden_in_held_frames_stay_below_one_copy() -> Result<(), Error> {
        let info = info(64, 32, 8, [0, 0, 0, 4]);
        let shares = Shares::default();
        let mut held = Vec::new();
        for _ in 0..3 {
            assert!(shares.admits(info, |_| true));
            held.push(shares.placeholder(info)?);
        }
        assert!(!shares.admits(info, |_| true));
        held.pop();
        assert!(shares.admits(info, |_| true));
        Ok(())
    }
}
