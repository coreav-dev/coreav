//! Opt-in HEVC headers and scalar picture reconstruction from ITU-T H.265 (V11).
//!
//! HEVC may require a patent licence. This unpublished, separately packaged
//! crate is never part of default artifacts. Enable `native-hevc` explicitly.
//! `HeaderParser` inspects headers without reconstructing samples.
//! `IntraPictureDecoder` reconstructs one selected Main/Main10 intra picture.
//! `PictureDecoder` reconstructs complete streams with scalar inter prediction
//! and presentation-order output. Production backend wiring is absent.

#![cfg(feature = "native-hevc")]

macro_rules! thread_diagnostic {
    (picture $index:expr) => {{
        #[cfg(hevc_thread_diagnostics)]
        $crate::thread_diagnostics::picture($index);
    }};
    (barrier $reason:ident) => {{
        #[cfg(hevc_thread_diagnostics)]
        $crate::thread_diagnostics::barrier($crate::thread_diagnostics::Barrier::$reason);
    }};
    (event $reason:ident) => {{
        #[cfg(hevc_thread_diagnostics)]
        $crate::thread_diagnostics::event($crate::thread_diagnostics::Event::$reason);
    }};
}
pub(crate) use thread_diagnostic;

#[cfg(hevc_thread_diagnostics)]
#[forbid(unsafe_code)]
pub mod thread_diagnostics;

#[forbid(unsafe_code)]
mod bits;
#[forbid(unsafe_code)]
mod cabac;
#[forbid(unsafe_code)]
mod ctu;
#[forbid(unsafe_code)]
mod decoder;
#[forbid(unsafe_code)]
mod dpb;
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
mod fast;
#[forbid(unsafe_code)]
mod intra;
#[forbid(unsafe_code)]
mod nal;
#[cfg(feature = "native-hevc-rows-private")]
#[doc(hidden)]
#[forbid(unsafe_code)]
pub mod native_rows;
#[forbid(unsafe_code)]
mod params;
#[forbid(unsafe_code)]
mod parser;
#[forbid(unsafe_code)]
mod picture_hash;
#[forbid(unsafe_code)]
mod reconstruction;
#[forbid(unsafe_code)]
mod residual;
#[forbid(unsafe_code)]
mod rps;
#[forbid(unsafe_code)]
mod scaling;
#[forbid(unsafe_code)]
mod sei;
#[forbid(unsafe_code)]
mod slice;
#[forbid(unsafe_code)]
mod substream;
#[forbid(unsafe_code)]
mod vui;

pub use decoder::{DecodeLimits, DecodeSummary, DecodedPicture, OutputMemory, PictureDecoder};
pub use dpb::{OutputEvent, PictureOrder};
pub use intra::{IntraLimits, IntraPicture, IntraPictureDecoder, IntraPlane, IntraStats, Samples};
pub use nal::{AnnexB, LengthPrefixed, NalHeader, is_sei, packet_nal};
pub use parser::{HeaderParser, NalInfo, PictureInfo, Summary};
pub use reconstruction::InterStats;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use residual::{coefficient_levels_match_reference, residual_blocks_match_reference};
pub use rps::Rps;
pub use sei::{PictureHash, SeiInfo};
pub use slice::{LongTermRef, SliceHeader};
pub use vui::{Timing, Vui};

#[cfg(test)]
#[forbid(unsafe_code)]
mod tests;

/// Parser failures contain static labels, never untrusted input bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Syntax, including a truncated header, violates H.265.
    InvalidData(&'static str),
    /// Valid syntax signals a coding tool outside Main/Main10 scope.
    Unsupported(&'static str),
    /// A caller budget or a fallible allocation was exhausted.
    Limit(&'static str),
    /// A decoder invariant or caught reconstruction panic, not a stream failure.
    Internal(&'static str),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidData(reason) => write!(f, "invalid data: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported: {reason}"),
            Self::Limit(reason) => write!(f, "limit: {reason}"),
            Self::Internal(reason) => write!(f, "internal decoder error: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Result of parsing untrusted HEVC syntax.
pub type Result<T> = core::result::Result<T, Error>;

/// Tolerated declarations that do not change full-layer sample reconstruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Warnings {
    /// A Main10 sequence also claimed compatibility with an eight-bit-only profile.
    pub profile_bit_depth: bool,
    /// A non-coprime Extended_SAR was interpreted as an unspecified aspect ratio.
    pub invalid_sample_aspect_ratio: bool,
    /// A higher temporal layer used a NAL type inconsistent with temporal nesting.
    pub temporal_nesting_nal_type: bool,
}

/// Operational budgets, separate from syntax and profile constraints.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum complete NAL size; also bounds RBSP scratch bytes.
    pub max_nal_bytes: usize,
    /// Maximum coded width in luma samples.
    pub max_width: u32,
    /// Maximum coded height in luma samples.
    pub max_height: u32,
    /// Maximum coded luma width times height, before conformance cropping.
    pub max_pixels: u64,
    /// Maximum admitted DPB capacity, including the current reference picture.
    pub max_reference_frames: u32,
    /// Maximum CTUs in one coded picture and entry points in a header.
    ///
    /// Whatever this allows, a slice that starts after the first 2,097,151 CTUs
    /// of a picture is refused with [`Error::Limit`].
    pub max_ctus: u32,
    /// Maximum coded pictures over the entire parser session, including CVS changes.
    pub max_pictures: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_nal_bytes: 16 * 1024 * 1024,
            max_width: 16384,
            max_height: 16384,
            max_pixels: 1 << 28,
            max_reference_frames: 16,
            max_ctus: 1_048_576,
            max_pictures: 1_000_000,
        }
    }
}
