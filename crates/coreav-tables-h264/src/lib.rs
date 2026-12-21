//! Constant tables of Rec. ITU-T H.264 (08/2024) that the decoder and the
//! encoder share: CAVLC code tables, CABAC context initialization, state
//! transitions and the range table, scans, default scaling lists,
//! deblocking thresholds and macroblock type tables.
//!
//! Every table is read from the specification's own tables by
//! `tools/gen_tables.py`; none is typed by hand.

#[rustfmt::skip]
mod tables;

pub use tables::*;
