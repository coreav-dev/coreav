#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! Tiles written by an encoder that chooses every symbol the tile decoder
//! asks for, on frame headers read by the frame header reader: the decoder
//! must read back the same symbols and the same block arrays and pass the
//! exit process, and a tile whose trailing bits are broken must fail.

use super::{FrameBlocks, decode_tile};
use crate::bits::BitReader;
use crate::error::{Error, Result};
use crate::frame::{Context, FrameHeader};
use crate::limits::Limits;
use crate::recon::Samples;
use crate::refs::{RefSlot, RefSlots};
use crate::sequence::SequenceHeader;
use crate::symbol::tests::Encoder;
use crate::symbol::{SymbolDecoder, Symbols};

mod adversarial;
mod random_streams;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

/// Chooses each symbol among those the encoder can code, half of the time
/// the first when there are more than two, and encodes it.
struct Scripted {
    encoder: Encoder,
    rng: Rng,
    adapting: bool,
}

impl Symbols for Scripted {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        let codable: Vec<usize> = (0..n).filter(|&s| self.encoder.codable(cdf, s)).collect();
        assert!(!codable.is_empty(), "no symbol of {cdf:?} can be coded");
        let symbol = if n > 2 && codable[0] == 0 && self.rng.chance(2) {
            0
        } else {
            codable[self.rng.below(codable.len() as u64) as usize]
        };
        self.encoder.symbol(cdf, symbol, self.adapting);
        symbol
    }

    fn exhausted(&self) -> bool {
        false
    }
}

/// Records every symbol read through it.
struct Recorder<S> {
    inner: S,
    log: Vec<usize>,
}

impl<S: Symbols> Symbols for Recorder<S> {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let symbol = self.inner.read_symbol(cdf);
        self.log.push(symbol);
        symbol
    }

    fn exhausted(&self) -> bool {
        self.inner.exhausted()
    }
}

/// An intra frame's coding choices, written as a reduced still picture's
/// sequence and frame header.
#[derive(Clone, Debug, Default)]
pub(crate) struct Config {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) sb128: bool,
    pub(crate) filter_intra: bool,
    pub(crate) superres_code: Option<u32>,
    pub(crate) cdef_bits: Option<u32>,
    pub(crate) restoration: Option<[u32; 3]>,
    pub(crate) mono: bool,
    pub(crate) subsampling: (bool, bool),
    pub(crate) disable_cdf_update: bool,
    pub(crate) tile_increments: (u32, u32),
    pub(crate) base_q_idx: u32,
    pub(crate) segments: Vec<(usize, usize, i32)>,
    pub(crate) delta_q: Option<(u32, Option<(u32, bool)>)>,
    pub(crate) tx_mode_select: bool,
    pub(crate) reduced_tx_set: bool,
}

/// Fixed-width fields, most significant bit first, padded to a byte.
fn bits(fields: &[(u32, u32)]) -> Vec<u8> {
    let bits: Vec<bool> = fields
        .iter()
        .flat_map(|&(value, width)| (0..width).rev().map(move |i| value >> i & 1 == 1))
        .collect();
    bits.chunks(8)
        .map(|byte| {
            byte.iter()
                .enumerate()
                .fold(0u8, |v, (i, &b)| v | (u8::from(b) << (7 - i)))
        })
        .collect()
}

/// The sequence and frame header of `c`, read by the header readers.
pub(crate) fn headers(c: &Config) -> Result<(SequenceHeader, FrameHeader)> {
    let seq_bytes = bits(&[
        (0, 3),
        (1, 1),
        (1, 1),
        (0, 5),
        (15, 4),
        (15, 4),
        (c.width - 1, 16),
        (c.height - 1, 16),
        (u32::from(c.sb128), 1),
        (u32::from(c.filter_intra), 1),
        (1, 1),
        (u32::from(c.superres_code.is_some()), 1),
        (u32::from(c.cdef_bits.is_some()), 1),
        (u32::from(c.restoration.is_some()), 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 2),
        (0, 1),
    ]);
    let mut seq = SequenceHeader::parse(&mut BitReader::new(&seq_bytes, None))?;
    seq.color.mono_chrome = c.mono;
    (seq.color.subsampling_x, seq.color.subsampling_y) =
        if c.mono { (true, true) } else { c.subsampling };
    let planes = if c.mono { 1 } else { 3 };
    let mut f = vec![(u32::from(c.disable_cdf_update), 1), (0, 1)];
    if let Some(code) = c.superres_code {
        f.extend([(1, 1), (code, 3)]);
    }
    f.push((0, 1));
    f.push((1, 1));
    f.extend(std::iter::repeat_n((1, 1), c.tile_increments.0 as usize));
    f.push((0, 1));
    f.extend(std::iter::repeat_n((1, 1), c.tile_increments.1 as usize));
    f.push((0, 1));
    let tiled = c.tile_increments != (0, 0);
    if tiled {
        f.extend([(0, c.tile_increments.0 + c.tile_increments.1), (1, 2)]);
    }
    f.extend([(c.base_q_idx, 8), (0, 1)]);
    if planes > 1 {
        f.extend([(0, 1), (0, 1)]);
    }
    f.push((0, 1));
    f.push((u32::from(!c.segments.is_empty()), 1));
    if !c.segments.is_empty() {
        const FEATURE_BITS: [(u32, bool); 8] = [
            (8, true),
            (6, true),
            (6, true),
            (6, true),
            (6, true),
            (3, false),
            (0, false),
            (0, false),
        ];
        for i in 0..8 {
            for (j, (width, signed)) in FEATURE_BITS.iter().enumerate() {
                match c
                    .segments
                    .iter()
                    .find(|&&(s, feature, _)| s == i && feature == j)
                {
                    Some(&(_, _, value)) => {
                        f.push((1, 1));
                        if *signed {
                            f.push(((value as u32) & ((1 << (width + 1)) - 1), width + 1));
                        } else {
                            f.push((value as u32, *width));
                        }
                    }
                    None => f.push((0, 1)),
                }
            }
        }
    }
    if c.base_q_idx > 0 {
        f.push((u32::from(c.delta_q.is_some()), 1));
        if let Some((res, lf)) = c.delta_q {
            f.push((res, 2));
            f.push((u32::from(lf.is_some()), 1));
            if let Some((lf_res, multi)) = lf {
                f.extend([(lf_res, 2), (u32::from(multi), 1)]);
            }
        }
    }
    let mut header = parse_frame(&seq, &f)?;
    if !header.coded_lossless {
        f.extend([(0, 6), (0, 6), (0, 3), (0, 1)]);
        if let Some(cdef_bits) = c.cdef_bits {
            f.extend([(0, 2), (cdef_bits, 2)]);
            for _ in 0..1 << cdef_bits {
                f.extend([(5, 4), (1, 2)]);
                if planes > 1 {
                    f.extend([(3, 4), (0, 2)]);
                }
            }
        }
    }
    if !header.all_lossless {
        if let Some(types) = c.restoration {
            for &t in types.iter().take(planes) {
                f.push((t, 2));
            }
            if types.iter().take(planes).any(|&t| t != 0) {
                f.push((1, 1));
                if !c.sb128 {
                    f.push((0, 1));
                }
                let chroma = types.iter().take(planes).skip(1).any(|&t| t != 0);
                if seq.color.subsampling_x && seq.color.subsampling_y && chroma {
                    f.push((1, 1));
                }
            }
        }
    }
    if !header.coded_lossless {
        f.push((u32::from(c.tx_mode_select), 1));
    }
    f.push((u32::from(c.reduced_tx_set), 1));
    header = parse_frame(&seq, &f)?;
    Ok((seq, header))
}

fn parse_frame(seq: &SequenceHeader, fields: &[(u32, u32)]) -> Result<FrameHeader> {
    let mut bytes = bits(fields);
    bytes.extend([0; 64]);
    let limits = Limits::default();
    let cx = Context {
        sequence: seq,
        limits: &limits,
        temporal_id: 0,
        spatial_id: 0,
        prev_frame_id: None,
    };
    let mut refs: RefSlots = [RefSlot::EMPTY; 8];
    FrameHeader::parse(&mut BitReader::new(&bytes, None), &cx, &mut refs)
}

/// A random configuration.
fn random_config(rng: &mut Rng) -> Config {
    let (max_width, max_height) = if rng.chance(4) {
        (600, 400)
    } else {
        (140, 140)
    };
    let mut c = Config {
        width: 1 + rng.below(max_width) as u32,
        height: 1 + rng.below(max_height) as u32,
        sb128: rng.chance(3),
        filter_intra: rng.chance(2),
        superres_code: rng.chance(5).then(|| rng.below(8) as u32),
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
        disable_cdf_update: rng.chance(5),
        tile_increments: (rng.below(3) as u32, rng.below(3) as u32),
        base_q_idx: if rng.chance(6) {
            0
        } else {
            rng.below(256) as u32
        },
        segments: Vec::new(),
        delta_q: rng.chance(3).then(|| {
            (
                rng.below(4) as u32,
                rng.chance(2).then(|| (rng.below(4) as u32, rng.chance(2))),
            )
        }),
        tx_mode_select: rng.chance(3) || !rng.chance(3),
        reduced_tx_set: rng.chance(4),
    };
    if rng.chance(3) {
        for _ in 0..1 + rng.below(6) {
            let segment = rng.below(8) as usize;
            let (feature, value) = match rng.below(3) {
                0 => (0, rng.below(511) as i32 - 255),
                1 => (6, 0),
                _ => (1 + rng.below(4) as usize, rng.below(127) as i32 - 63),
            };
            c.segments.push((segment, feature, value));
        }
    }
    c
}

/// Encodes every tile of the frame with symbols the decoder asks for, then
/// decodes the bytes: the symbols, block arrays and results must agree.
/// Returns the tiles and the decoder's results.
fn round_trip(seq: &SequenceHeader, hdr: &FrameHeader, seed: u64) -> Vec<(Vec<u8>, Result<()>)> {
    let (mi_rows, mi_cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
    let mut written = FrameBlocks::new(mi_rows, mi_cols).unwrap();
    let mut read = FrameBlocks::new(mi_rows, mi_cols).unwrap();
    let mut written_samples = Samples::new(seq, hdr).unwrap();
    let mut read_samples = Samples::new(seq, hdr).unwrap();
    let mut out = Vec::new();
    for tile_num in 0..hdr.tile_info.num_tiles() {
        let scripted = Recorder {
            inner: Scripted {
                encoder: Encoder::new(),
                rng: Rng(seed ^ (u64::from(tile_num) << 32) | 1),
                adapting: !hdr.disable_cdf_update,
            },
            log: Vec::new(),
        };
        let (want, scripted) = match decode_tile(
            scripted,
            seq,
            hdr,
            &mut written,
            &mut written_samples,
            tile_num,
        ) {
            Ok(s) => (Ok(()), s),
            Err(e) => {
                out.push((Vec::new(), Err(e)));
                return out;
            }
        };
        let tile = scripted.inner.encoder.finish(0);
        let decoder = Recorder {
            inner: SymbolDecoder::init_symbol(&tile, hdr.disable_cdf_update),
            log: Vec::new(),
        };
        let got =
            decode_tile(decoder, seq, hdr, &mut read, &mut read_samples, tile_num).and_then(|d| {
                assert_eq!(d.log, scripted.log, "tile {tile_num}");
                d.inner.exit_symbol()
            });
        assert_eq!(got, want, "tile {tile_num}");
        out.push((tile, got));
    }
    assert!(written == read);
    assert!(written_samples == read_samples);
    out
}

#[test]
fn random_intra_frames_round_trip() {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut decoded = 0;
    let mut tiles = 0;
    let mut configs = 0;
    while decoded < 120 {
        configs += 1;
        assert!(configs < 2000, "too few configurations are valid");
        let config = random_config(&mut rng);
        let Ok((seq, hdr)) = headers(&config) else {
            continue;
        };
        if hdr.allow_screen_content_tools {
            continue;
        }
        let results = round_trip(&seq, &hdr, rng.next());
        if results.iter().all(|(_, r)| r.is_ok()) {
            decoded += 1;
            tiles += results.len();
        }
    }
    assert!(tiles > decoded);
}

fn small_frame() -> (SequenceHeader, FrameHeader) {
    headers(&Config {
        width: 64,
        height: 48,
        subsampling: (true, true),
        base_q_idx: 120,
        tx_mode_select: true,
        cdef_bits: Some(1),
        ..Config::default()
    })
    .unwrap()
}

fn decode(seq: &SequenceHeader, hdr: &FrameHeader, tile: &[u8]) -> Result<()> {
    let mut blocks =
        FrameBlocks::new(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize).unwrap();
    let sd = SymbolDecoder::init_symbol(tile, hdr.disable_cdf_update);
    let mut samples = Samples::new(seq, hdr)?;
    decode_tile(sd, seq, hdr, &mut blocks, &mut samples, 0)?.exit_symbol()
}

#[test]
fn a_tile_with_broken_trailing_bits_fails() {
    let (seq, hdr) = small_frame();
    for seed in 1..40 {
        let tiles = round_trip(&seq, &hdr, seed);
        let (tile, result) = &tiles[0];
        result.as_ref().unwrap();
        decode(&seq, &hdr, tile).unwrap();
        let mut padded = tile.clone();
        padded.extend([0, 0, 0]);
        decode(&seq, &hdr, &padded).unwrap();
        let mut one_after = tile.clone();
        one_after.extend([0, 0, 1]);
        assert!(decode(&seq, &hdr, &one_after).is_err(), "seed {seed}");
        let last = tile.len() - 1;
        let one_bit = 7 - tile[last].trailing_zeros();
        let mut no_trailing_one = tile.clone();
        no_trailing_one[last] ^= 1 << (7 - one_bit);
        assert!(decode(&seq, &hdr, &no_trailing_one).is_err(), "seed {seed}");
        assert!(decode(&seq, &hdr, &tile[..last]).is_err(), "seed {seed}");
    }
}

#[test]
fn a_tile_too_short_for_its_frame_stops_early() {
    let (seq, hdr) = headers(&Config {
        width: 4096,
        height: 2304,
        subsampling: (true, true),
        base_q_idx: 120,
        ..Config::default()
    })
    .unwrap();
    let mut blocks =
        FrameBlocks::new(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize).unwrap();
    let counter = Recorder {
        inner: SymbolDecoder::init_symbol(&[0x80], false),
        log: Vec::new(),
    };
    let mut samples = Samples::new(&seq, &hdr).unwrap();
    let result =
        decode_tile(counter, &seq, &hdr, &mut blocks, &mut samples, 0).map(|d| d.log.len());
    assert_eq!(
        result,
        Err(Error::Invalid(
            "a tile's symbols need more bits than the tile holds"
        ))
    );
    let decoded = blocks
        .mi
        .iter()
        .filter(|mi| **mi != Default::default())
        .count();
    assert!(decoded > 0 && decoded * 1000 < blocks.mi.len(), "{decoded}");
}
