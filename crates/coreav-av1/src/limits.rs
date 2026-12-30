//! Resource limits.

use crate::error::{Error, LimitKind, Result};
use crate::sequence::ColorConfig;

/// Bounds on what one parser admits.
///
/// [`Limits::default`] allows frames up to 16384 samples on a side and
/// 2^26 luma samples of any byte size, and 8 GiB of frames held at once;
/// callers that decode
/// untrusted uploads lower them. A frame over a limit is refused when its
/// header is read, before anything is allocated for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Luma samples across one frame, after superres upscaling.
    pub max_width: u32,
    /// Luma samples down one frame.
    pub max_height: u32,
    /// Luma samples of one frame, `UpscaledWidth * FrameHeight`.
    pub max_pixels: u64,
    /// Bytes of the samples of one frame packed plane by plane, one byte
    /// a sample at 8 bits and two above.
    pub max_frame_bytes: u64,
    /// Bytes of the frames the parser holds at once: those its reference
    /// slots keep, each counted once, and the frame it decodes with the
    /// copies the in-loop filters and film grain make of it and the buffers
    /// of the decoder, up to 16 threads included. A frame that
    /// would pass it is refused when its header is read.
    pub max_memory_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_width: 16_384,
            max_height: 16_384,
            max_pixels: 1 << 26,
            max_frame_bytes: u64::MAX,
            max_memory_bytes: 8 << 30,
        }
    }
}

impl Limits {
    pub(crate) fn check_size(&self, width: u32, height: u32, color: &ColorConfig) -> Result<()> {
        if width > self.max_width {
            return Err(Error::Limit(LimitKind::Width));
        }
        if height > self.max_height {
            return Err(Error::Limit(LimitKind::Height));
        }
        let luma = u64::from(width) * u64::from(height);
        if luma > self.max_pixels {
            return Err(Error::Limit(LimitKind::Pixels));
        }
        let chroma = if color.mono_chrome {
            0
        } else {
            let side = |n: u32, sub: bool| u64::from(n.div_ceil(1 << u8::from(sub)));
            2 * side(width, color.subsampling_x) * side(height, color.subsampling_y)
        };
        if (luma + chroma) * if color.bit_depth > 8 { 2 } else { 1 } > self.max_frame_bytes {
            return Err(Error::Limit(LimitKind::FrameBytes));
        }
        Ok(())
    }

    pub(crate) fn check_memory(&self, bytes: u64) -> Result<()> {
        if bytes > self.max_memory_bytes {
            return Err(Error::Limit(LimitKind::Memory));
        }
        Ok(())
    }
}
