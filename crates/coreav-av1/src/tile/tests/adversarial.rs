//! Tiles written to reach extremes: every symbol the largest, the
//! smallest or random among those the encoder can code, booleans mostly
//! zero (long Golomb codes), with segment features and lossless mixes; then
//! the same tiles truncated, bit-flipped, overwritten and extended, and
//! random bytes as tiles. Encoded tiles must decode, and nothing may panic.
//! A frame stops at a tile whose symbols break a requirement the decoder
//! checks, such as a partition with chroma blocks of no size.

use super::{Config, Rng, headers};
use crate::error::{Error, LimitKind, Result};
use crate::frame::FrameHeader;
use crate::recon::Samples;
use crate::sequence::SequenceHeader;
use crate::symbol::tests::Encoder;
use crate::symbol::{SymbolDecoder, Symbols};
use crate::tile::{FrameBlocks, decode_tile};

#[derive(Clone, Copy, Debug)]
enum Policy {
    Random,
    Largest,
    Smallest,
    ZeroBools,
}

const POLICIES: [Policy; 4] = [
    Policy::Random,
    Policy::Largest,
    Policy::Smallest,
    Policy::ZeroBools,
];

/// Chooses each symbol by `policy`, and stops the tile after `budget`
/// symbols.
struct Biased {
    encoder: Encoder,
    rng: Rng,
    adapting: bool,
    policy: Policy,
    budget: usize,
}

impl Symbols for Biased {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        self.budget = self.budget.saturating_sub(1);
        let n = cdf.len() - 1;
        let codable: Vec<usize> = (0..n).filter(|&s| self.encoder.codable(cdf, s)).collect();
        let last = codable[codable.len() - 1];
        let symbol = match self.policy {
            Policy::Random => codable[self.rng.below(codable.len() as u64) as usize],
            Policy::Largest => last,
            Policy::Smallest => codable[0],
            Policy::ZeroBools if n == 2 && cdf[0] == 1 << 14 && !self.rng.chance(40) => codable[0],
            Policy::ZeroBools => last,
        };
        self.encoder.symbol(cdf, symbol, self.adapting);
        symbol
    }

    fn exhausted(&self) -> bool {
        self.budget == 0
    }
}

fn decode(seq: &SequenceHeader, hdr: &FrameHeader, tile: &[u8], tile_num: u32) -> Result<()> {
    let mut blocks = FrameBlocks::new(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize)?;
    let sd = SymbolDecoder::init_symbol(tile, hdr.disable_cdf_update);
    let mut samples = Samples::new(seq, hdr)?;
    decode_tile(sd, seq, hdr, &mut blocks, &mut samples, tile_num)?.exit_symbol()
}

fn random_config(rng: &mut Rng, big: bool) -> Config {
    let (max_width, max_height) = if big { (16384, 4096) } else { (300, 300) };
    let mut c = Config {
        width: 1 + rng.below(max_width) as u32,
        height: 1 + rng.below(max_height) as u32,
        sb128: rng.chance(2),
        filter_intra: rng.chance(2),
        superres_code: rng.chance(4).then(|| rng.below(8) as u32),
        cdef_bits: rng.chance(2).then(|| rng.below(4) as u32),
        restoration: rng.chance(2).then(|| {
            [
                rng.below(4) as u32,
                rng.below(4) as u32,
                rng.below(4) as u32,
            ]
        }),
        mono: rng.chance(6),
        subsampling: [(true, true), (true, false), (false, false)][rng.below(3) as usize],
        disable_cdf_update: rng.chance(4),
        tile_increments: (rng.below(7) as u32, rng.below(7) as u32),
        base_q_idx: [0, 1, 255, rng.below(256) as u32][rng.below(4) as usize],
        segments: Vec::new(),
        delta_q: rng.chance(2).then(|| {
            (
                rng.below(4) as u32,
                rng.chance(2).then(|| (rng.below(4) as u32, rng.chance(2))),
            )
        }),
        tx_mode_select: rng.chance(2),
        reduced_tx_set: rng.chance(3),
    };
    if rng.chance(2) {
        for _ in 0..1 + rng.below(10) {
            let segment = rng.below(8) as usize;
            let (feature, value) = match rng.below(4) {
                0 => (
                    0,
                    [-255, 255, 0, -(c.base_q_idx as i32)][rng.below(4) as usize],
                ),
                1 => (6, 0),
                2 => (5, rng.below(8) as i32),
                _ => (1 + rng.below(4) as usize, [-63, 63][rng.below(2) as usize]),
            };
            c.segments.push((segment, feature, value));
        }
    }
    c
}

fn mutate(rng: &mut Rng, tile: &[u8], kind: usize) -> Vec<u8> {
    let mut t = tile.to_vec();
    let at = |rng: &mut Rng, t: &[u8]| rng.below(t.len() as u64) as usize;
    match kind % 5 {
        0 => t.truncate(at(rng, tile)),
        1 => {
            for _ in 0..1 + rng.below(3) {
                let i = at(rng, &t);
                t[i] ^= 1 << rng.below(8);
            }
        }
        2 => {
            let i = at(rng, &t);
            t[i] = rng.next() as u8;
        }
        3 => t.iter_mut().for_each(|b| *b = rng.next() as u8),
        _ => {
            let n = rng.below(64);
            t.extend((0..n).map(|_| rng.next() as u8));
        }
    }
    t
}

#[test]
fn extreme_and_damaged_tiles_never_panic() {
    let mut rng = Rng(0xadd5_eed5_0000_0001);
    let mut tiles = 0;
    for i in 0..240 {
        let c = random_config(&mut rng, false);
        let Ok((seq, hdr)) = headers(&c) else {
            continue;
        };
        if hdr.allow_screen_content_tools {
            continue;
        }
        let policy = POLICIES[i % 4];
        let seed = rng.next();
        let (rows, cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
        let mut written = FrameBlocks::new(rows, cols).unwrap();
        let mut samples = Samples::new(&seq, &hdr).unwrap();
        for tile_num in 0..hdr.tile_info.num_tiles() {
            let encoder = Biased {
                encoder: Encoder::new(),
                rng: Rng(seed ^ (u64::from(tile_num) << 32) | 1),
                adapting: !hdr.disable_cdf_update,
                policy,
                budget: 200_000,
            };
            let Ok(encoded) =
                decode_tile(encoder, &seq, &hdr, &mut written, &mut samples, tile_num)
            else {
                break;
            };
            if encoded.budget == 0 {
                break;
            }
            let tile = encoded.encoder.finish(0);
            assert_eq!(
                decode(&seq, &hdr, &tile, tile_num),
                Ok(()),
                "{c:?} {policy:?}"
            );
            tiles += 1;
            for kind in 0..10 {
                let _ = decode(&seq, &hdr, &mutate(&mut rng, &tile, kind), tile_num);
            }
        }
    }
    assert!(tiles > 300, "{tiles}");
}

#[test]
fn random_bytes_as_tiles_never_panic() {
    let mut rng = Rng(0x7a7a_0000_0000_0005);
    let mut frames = 0;
    for i in 0..360 {
        let c = random_config(&mut rng, i % 30 == 0);
        let Ok((seq, hdr)) = headers(&c) else {
            continue;
        };
        if hdr.allow_screen_content_tools {
            continue;
        }
        frames += 1;
        for tile_num in 0..hdr.tile_info.num_tiles().min(16) {
            let max = if rng.chance(2) { 16 } else { 1024 };
            let len = 1 + rng.below(max) as usize;
            let low = rng.chance(3);
            let bytes: Vec<u8> = (0..len)
                .map(|_| rng.next() as u8 & if low { 0x0f } else { 0xff })
                .collect();
            let _ = decode(&seq, &hdr, &bytes, tile_num);
        }
    }
    assert!(frames > 180, "{frames}");
}

#[test]
fn arrays_that_cannot_be_allocated_are_a_limit_error() {
    let memory = Err(Error::Limit(LimitKind::Memory));
    assert_eq!(FrameBlocks::new(usize::MAX, 2).map(|_| ()), memory);
    assert_eq!(FrameBlocks::new(1 << 31, 1 << 31).map(|_| ()), memory);
    assert!(FrameBlocks::new(4, 4).is_ok());
}
