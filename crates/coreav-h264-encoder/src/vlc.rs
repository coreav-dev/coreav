#![forbid(unsafe_code)]

use coreav_tables_h264 as t;

pub(crate) const TOKENS: [[u32; 5]; 68] = tokens();
pub(crate) const ZEROS: [[u32; 16]; 15] = codes(&t::TOTAL_ZEROS_4X4);
pub(crate) const CHROMA_ZEROS: [[u32; 16]; 3] = codes(&t::TOTAL_ZEROS_CHROMA_DC_2X2);
pub(crate) const RUNS: [[u32; 16]; 7] = codes(&t::RUN_BEFORE);
pub(crate) const INTRA_CBP: [u8; 48] = t::CBP_INTRA;
pub(crate) const INTER_CBP: [u8; 48] = t::CBP_INTER;

const fn packed(length: u8, code: u32) -> u32 {
    code << 5 | length as u32
}

#[allow(clippy::indexing_slicing)]
const fn tokens() -> [[u32; 5]; 68] {
    let mut out = [[0; 5]; 68];
    let mut column = 0;
    while column < 5 {
        let list = t::COEFF_TOKEN[column];
        let mut i = 0;
        while i < list.len() {
            let (length, code, trailing, total) = list[i];
            out[total as usize * 4 + trailing as usize][column] = packed(length, code);
            i += 1;
        }
        column += 1;
    }
    out
}

#[allow(clippy::indexing_slicing)]
const fn codes<const N: usize>(lists: &[&[(u8, u32, u8)]; N]) -> [[u32; 16]; N] {
    let mut out = [[0; 16]; N];
    let mut row = 0;
    while row < N {
        let list = lists[row];
        let mut i = 0;
        while i < list.len() {
            let (length, code, value) = list[i];
            out[row][value as usize] = packed(length, code);
            i += 1;
        }
        row += 1;
    }
    out
}
