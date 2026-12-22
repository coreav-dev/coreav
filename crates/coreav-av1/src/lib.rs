//! An AV1 decoder written from the AV1 Bitstream & Decoding Process
//! Specification (version 1.0.0 with Errata 1), being built in milestones
//! (`docs/design/av1-decoder.md`).
//!
//! It reads OBUs: their headers, sequence headers, frame headers with the
//! reference state they depend on, tile group and tile list headers and
//! metadata. It entropy-decodes the tiles of intra frames, through each
//! tile's exit process, and reports for each tile group whether it did
//! ([`TileData`]). It reconstructs the samples of
//! those frames, deblocks them and applies CDEF, and gives them out
//! ([`Parser::picture`]) when nothing it does not apply yet, loop
//! restoration, superres upscaling or film grain, would change them
//! ([`FrameSamples`]). It is sans-IO: the caller
//! hands it bytes and it reads no files. Hostile input produces an
//! [`Error`], never a panic.
//!
//! ```
//! use coreav_av1::{Limits, Obu, Parser};
//!
//! // A temporal delimiter, then a sequence header for a 64x48 8-bit 4:2:0
//! // still picture.
//! let unit = [0x12, 0x00, 0x0a, 0x06, 0x18, 0x15, 0x7f, 0xbc, 0x00, 0x08];
//! let mut parser = Parser::new(Limits::default());
//! let (obu, used) = parser.read_obu(&unit)?;
//! assert_eq!((obu, used), (Obu::TemporalDelimiter, 2));
//! let (obu, _) = parser.read_obu(&unit[used..])?;
//! assert_eq!(obu, Obu::SequenceHeader);
//! let sequence = parser.sequence_header().unwrap();
//! assert_eq!(sequence.max_frame_width_minus_1 + 1, 64);
//! # Ok::<(), coreav_av1::Error>(())
//! ```

#![forbid(unsafe_code)]

mod bits;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the arrays of inter frames are read from milestone 5 on"
    )
)]
mod cdf;
mod coeffs;
mod error;
mod filter;
mod frame;
mod limits;
mod metadata;
mod mv;
mod obu;
mod palette;
mod parser;
mod picture;
mod recon;
mod refs;
mod sequence;
mod symbol;
#[cfg(test)]
mod symbol_spec;
mod tables;
mod tile;
mod trace;

pub use error::{Error, LimitKind, Result};
pub use frame::{
    Cdef, FilmGrain, FrameHeader, FrameSize, FrameType, LoopFilter, LoopRestoration, MAX_SEGMENTS,
    PRIMARY_REF_NONE, Quantization, REFS_PER_FRAME, RestorationType, SEG_LVL_MAX, Segmentation,
    TileInfo, TxMode,
};
pub use limits::Limits;
pub use metadata::Metadata;
pub use obu::{ObuHeader, ObuType};
pub use parser::{FrameSamples, Obu, Parser, Shown, TileData};
pub use picture::{Picture, Row};
pub use refs::NUM_REF_FRAMES;
pub use sequence::{ColorConfig, DecoderModelInfo, OperatingPoint, SequenceHeader, TimingInfo};
pub use trace::{Element, Index};
