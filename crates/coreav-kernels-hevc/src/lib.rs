//! Allocation-free kernels for Main and Main10 HEVC reconstruction and filters.
//!
//! Enable `native-hevc` explicitly. The caller owns bitstream syntax, effective
//! QP/scaling-list derivation, neighbour availability and picture storage.
//! Algorithms and integer tables follow ITU-T H.265 V11 (01/2026), clauses
//! 8.4.4, 8.5.3.3.3–8.5.3.3.4, 8.6.2–8.6.7 and 8.7.
//! Range-extension tools are not implemented.

#![no_std]
#![cfg_attr(feature = "scalar", forbid(unsafe_code))]

#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod domain;
#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod filter;
#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod inter;
#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod intra;
#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod inverse;
#[cfg(feature = "native-hevc")]
#[forbid(unsafe_code)]
mod tables;

#[cfg(all(
    feature = "native-hevc",
    not(feature = "scalar"),
    target_arch = "x86_64"
))]
extern crate std;
#[cfg(all(
    feature = "native-hevc",
    not(feature = "scalar"),
    target_arch = "x86_64"
))]
#[allow(unsafe_code)]
mod simd;

#[cfg(feature = "native-hevc")]
#[doc(hidden)]
pub use domain::samples_fit;
#[cfg(feature = "native-hevc")]
pub use domain::{
    BitDepth, Block, BlockMut, BlockSize, Component, Error, IntraMode, Rect, RectMut, Sample,
    chroma_qp_index,
};
#[cfg(feature = "native-hevc")]
pub use filter::{
    BoundaryStrength, EdgeAxis, EdgeSegment, SaoBand, SaoClass, SaoEdge, deblock_chroma,
    deblock_chroma_run, deblock_luma, deblock_luma_run, deblock_luma_with_strength, sao_sample,
};
#[cfg(all(feature = "native-hevc", feature = "test-support"))]
#[doc(hidden)]
pub use filter::{
    deblock_chroma_run_scalar, deblock_chroma_scalar, deblock_luma_run_scalar, deblock_luma_scalar,
};
#[cfg(feature = "native-hevc")]
#[doc(hidden)]
pub use inter::InterSupport;
#[cfg(feature = "native-hevc")]
pub use inter::{
    FirstPredictor, InterPrediction, MotionVector, PredictionWeight, RefPlane, interpolate_inter,
    interpolate_inter_with_rows, predict_bi, predict_inter_first, predict_inter_second,
    predict_inter_uni, predict_uni, prefetch_inter, weight_bi, weight_uni,
};
#[cfg(all(feature = "native-hevc", feature = "test-support"))]
#[doc(hidden)]
pub use inter::{combine_reference, interpolate_inter_scalar};
#[cfg(all(feature = "native-hevc", feature = "test-support"))]
#[doc(hidden)]
pub use intra::predict_intra_reference;
#[cfg(feature = "native-hevc")]
pub use intra::{IntraPrediction, IntraReferences, IntraSides, predict_intra};
#[cfg(all(feature = "native-hevc", feature = "test-support"))]
#[doc(hidden)]
pub use inverse::reconstruct_residual_scalar;
#[cfg(feature = "native-hevc")]
pub use inverse::{
    InverseTransform, Reconstruction, add_residual, inverse_residual, reconstruct_residual,
};

#[cfg(feature = "native-hevc")]
const REFERENCE_SAMPLES: usize = 129;

/// Upper bound on fixed numerical arrays inside one kernel call, excluding inputs and outputs.
#[cfg(feature = "native-hevc")]
pub const SCRATCH_BYTES: usize = {
    let inverse = core::mem::size_of::<inverse::Scratch<32>>()
        + 2 * core::mem::size_of::<[i32; REFERENCE_SAMPLES]>();
    let inter = core::mem::size_of::<inter::InterScratch<u16>>();
    if inverse > inter { inverse } else { inter }
};

#[cfg(all(
    test,
    feature = "native-hevc",
    any(feature = "scalar", not(target_arch = "x86_64"))
))]
extern crate std;
#[cfg(all(test, feature = "native-hevc"))]
mod inter_adversarial_tests;
#[cfg(all(test, feature = "native-hevc"))]
mod inter_tests;
#[cfg(all(test, feature = "native-hevc"))]
mod sample_tests;
#[cfg(all(test, feature = "native-hevc"))]
mod tests;
