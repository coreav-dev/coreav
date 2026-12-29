#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! Tiles written by an encoder that chooses every symbol the tile decoder
//! asks for, on frame headers read by the frame header reader: the decoder
//! must read back the same symbols and the same block arrays and pass the
//! exit process, and a tile whose trailing bits are broken must fail.

use super::TileFrame;
use crate::bits::BitReader;
use crate::blocks::TileBlocks;
use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::frame::{Context, FrameHeader};
use crate::limits::Limits;
use crate::recon::Samples;
use crate::refs::{FrameReferences, RefSlot, RefSlots};
use crate::sequence::SequenceHeader;
use crate::symbol::tests::Encoder;
use crate::symbol::{SymbolDecoder, Symbols};

mod adversarial;
mod inter_streams;
pub(crate) mod random_streams;
mod screen_content;
mod threads;

/// Decodes the tile `tile_num` of a frame that reads no reference frame,
/// from the default CDF arrays.
pub(crate) fn decode_tile<S: Symbols>(
    sd: S,
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &mut TileBlocks,
    samples: &mut Samples,
    tile_num: u32,
) -> Result<S> {
    let cdfs = Cdfs::new(hdr.quantization.base_q_idx);
    let refs = FrameReferences::default();
    let frame = TileFrame {
        blocks,
        samples,
        cdfs: &cdfs,
        refs: &refs,
    };
    super::decode_tile(sd, seq, hdr, frame, tile_num).map(|(sd, _)| sd)
}

/// What the reconstruction of the frames a test decodes used, counted on
/// the test's thread: the transform types of transform blocks with
/// coefficients, by whether their block is an inter (intra block copy)
/// block, and the palette predictions and intra block copy blocks.
pub(crate) mod coverage {
    use std::cell::RefCell;

    #[derive(Clone, Debug, Default)]
    pub(crate) struct Coverage {
        pub(crate) intra_tx_types: [u32; 16],
        pub(crate) inter_tx_types: [u32; 16],
        pub(crate) palettes: u32,
        pub(crate) intrabc_blocks: u32,
        /// Single-reference predictions from another frame, by
        /// `InterpFilters` (vertical, horizontal).
        pub(crate) inter_filters: [[u32; 4]; 4],
        /// Those of them from a reference of another size.
        pub(crate) scaled_predictions: u32,
        /// Motion field positions set by projecting a reference that
        /// follows the frame (7.9.2 with `dstSign` 1).
        pub(crate) backward_projections: u32,
        /// Inter frames predicted, filtered and upscaled (7.16).
        pub(crate) upscaled_inter_frames: u32,
        /// Inter frames and frames shown again given out with film grain
        /// (7.18.3).
        pub(crate) grain_outputs: u32,
        /// Predictions that find only the rows they ask for, and those of
        /// them that ask for fewer than the reference has.
        pub(crate) exact_reads: [u32; 2],
        /// Compound and inter-intra luma predictions by `compound_type`.
        pub(crate) blends: [u32; 5],
        /// Inter-intra luma predictions by `interintra_mode`.
        pub(crate) inter_intra_modes: [u32; 4],
        /// Luma predictions of blocks with `skip_mode`.
        pub(crate) skip_mode_blocks: u32,
        /// Luma predictions by local warp (`useWarp` 1) and global warp
        /// (2).
        pub(crate) warps: [u32; 2],
        /// Chroma predictions of a warped block by translation, the chroma
        /// block being smaller than 8x8.
        pub(crate) unwarped_chroma: u32,
        /// `LOCALWARP` blocks whose `LocalValid` is 0.
        pub(crate) invalid_local_warps: u32,
        /// Overlapped predictions (7.11.3.9) of the luma and chroma planes,
        /// from above and from the left.
        pub(crate) overlaps: [[u32; 2]; 2],
        /// Masked compound blends of a 4:2:2 chroma plane.
        pub(crate) masked_422_chroma: u32,
        /// Distance weights whose search (7.11.3.15) ends at an equal
        /// product of a later reference.
        pub(crate) distance_ties: u32,
    }

    thread_local! {
        static SEEN: RefCell<Coverage> = RefCell::default();
    }

    fn update(f: impl FnOnce(&mut Coverage)) {
        SEEN.with(|seen| f(&mut seen.borrow_mut()));
    }

    pub(crate) fn transform(is_inter: bool, tx_type: usize) {
        update(|c| {
            let types = if is_inter {
                &mut c.inter_tx_types
            } else {
                &mut c.intra_tx_types
            };
            if let Some(n) = types.get_mut(tx_type) {
                *n += 1;
            }
        });
    }

    pub(crate) fn palette() {
        update(|c| c.palettes += 1);
    }

    pub(crate) fn intrabc() {
        update(|c| c.intrabc_blocks += 1);
    }

    /// A prediction from one reference: its filters, whether the
    /// reference is of another size, at luma whether it warps locally or
    /// globally, and at chroma whether a warped block's chroma is not.
    pub(crate) fn inter_prediction(
        filter: [u8; 2],
        scaled: bool,
        luma_warp: Option<bool>,
        unwarped_chroma: bool,
    ) {
        update(|c| {
            if let Some(local) = luma_warp {
                c.warps[usize::from(!local)] += 1;
            }
            c.unwarped_chroma += u32::from(unwarped_chroma);
            if let Some(n) = c
                .inter_filters
                .get_mut(usize::from(filter[0]))
                .and_then(|row| row.get_mut(usize::from(filter[1])))
            {
                *n += 1;
            }
            c.scaled_predictions += u32::from(scaled);
        });
    }

    pub(crate) fn blend(compound_type: usize, inter_intra_mode: Option<usize>, skip_mode: bool) {
        update(|c| {
            if let Some(n) = c.blends.get_mut(compound_type) {
                *n += 1;
            }
            if let Some(n) = inter_intra_mode.and_then(|m| c.inter_intra_modes.get_mut(m)) {
                *n += 1;
            }
            c.skip_mode_blocks += u32::from(skip_mode);
        });
    }

    pub(crate) fn invalid_local_warp() {
        update(|c| c.invalid_local_warps += 1);
    }

    pub(crate) fn obmc(plane: usize, from_left: bool) {
        update(|c| c.overlaps[usize::from(plane > 0)][usize::from(from_left)] += 1);
    }

    pub(crate) fn masked_422_chroma() {
        update(|c| c.masked_422_chroma += 1);
    }

    /// Distance weights of the two distances `dist` of 7.11.3.15: a tie
    /// when `order` is 1 and some step of the search compares equal
    /// products, which only `>` and not `>=` passes.
    pub(crate) fn distance(dist0: u32, dist1: u32) {
        let (d0, d1) = (dist1.min(31), dist0.min(31));
        let tie = d0 != 0 && d1 != 0 && d0 <= d1 && [3, 5, 7].iter().any(|&c| d0 * c == d1 * 2);
        update(|c| c.distance_ties += u32::from(tie));
    }

    pub(crate) fn backward_projection() {
        update(|c| c.backward_projections += 1);
    }

    pub(crate) fn upscaled_inter_frame() {
        update(|c| c.upscaled_inter_frames += 1);
    }

    pub(crate) fn grain_output() {
        update(|c| c.grain_outputs += 1);
    }

    pub(crate) fn exact_read(fewer: bool) {
        update(|c| {
            c.exact_reads[0] += 1;
            c.exact_reads[1] += u32::from(fewer);
        });
    }

    /// The counts since the last call, which it clears.
    pub(crate) fn take() -> Coverage {
        SEEN.with(|seen| seen.take())
    }
}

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

/// Chooses each symbol among those the encoder can code, `first_percent`
/// of the time the first when there are more than two, and encodes it.
struct Scripted<'a> {
    encoder: &'a mut Encoder,
    rng: Rng,
    adapting: bool,
    first_percent: u64,
}

impl Symbols for Scripted<'_> {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        let codable: Vec<usize> = (0..n).filter(|&s| self.encoder.codable(cdf, s)).collect();
        assert!(!codable.is_empty(), "no symbol of {cdf:?} can be coded");
        let symbol = if n > 2 && codable[0] == 0 && self.rng.below(100) < self.first_percent {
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
struct Recorder<'a, S> {
    inner: S,
    log: &'a mut Vec<usize>,
}

impl<S: Symbols> Symbols for Recorder<'_, S> {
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
    pub(crate) screen_content: bool,
    pub(crate) intrabc: bool,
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
    let mut f = vec![
        (u32::from(c.disable_cdf_update), 1),
        (u32::from(c.screen_content), 1),
    ];
    if c.screen_content {
        f.push((0, 1));
    }
    if let Some(code) = c.superres_code {
        f.extend([(1, 1), (code, 3)]);
    }
    f.push((0, 1));
    let intrabc = c.screen_content && c.superres_code.is_none() && c.intrabc;
    if c.screen_content && c.superres_code.is_none() {
        f.push((u32::from(intrabc), 1));
    }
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
            let lf = lf.filter(|_| !intrabc);
            if !intrabc {
                f.push((u32::from(lf.is_some()), 1));
            }
            if let Some((lf_res, multi)) = lf {
                f.extend([(lf_res, 2), (u32::from(multi), 1)]);
            }
        }
    }
    let mut header = parse_frame(&seq, &f)?;
    if !header.coded_lossless && !intrabc {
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
    if !header.all_lossless && !intrabc {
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
    let screen_content = rng.chance(2);
    let (max_width, max_height) = if rng.chance(if screen_content { 2 } else { 4 }) {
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
        screen_content,
        intrabc: rng.chance(3) || !rng.chance(3),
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

/// Each tile's bytes and the decoder's result.
type Tiles = Vec<(Vec<u8>, Result<()>)>;

/// Encodes every tile of the frame with symbols the decoder asks for, then
/// decodes the bytes: the symbols, block arrays and results must agree,
/// including the error of a tile whose symbols break a requirement the
/// decoder checks, after which the frame stops. Returns the tiles with the
/// decoder's results, and the block arrays.
fn round_trip_blocks(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    seed: u64,
    first_percent: u64,
) -> (Tiles, TileBlocks) {
    let (mi_rows, mi_cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
    let mut written = TileBlocks::whole(mi_rows, mi_cols).unwrap();
    let mut read = TileBlocks::whole(mi_rows, mi_cols).unwrap();
    let mut written_samples = Samples::new(seq, hdr).unwrap();
    let mut read_samples = Samples::new(seq, hdr).unwrap();
    let mut out = Vec::new();
    for tile_num in 0..hdr.tile_info.num_tiles() {
        let mut encoder = Encoder::new();
        let mut written_log = Vec::new();
        let scripted = Recorder {
            inner: Scripted {
                encoder: &mut encoder,
                rng: Rng(seed ^ (u64::from(tile_num) << 32) | 1),
                adapting: !hdr.disable_cdf_update,
                first_percent,
            },
            log: &mut written_log,
        };
        let want = decode_tile(
            scripted,
            seq,
            hdr,
            &mut written,
            &mut written_samples,
            tile_num,
        )
        .map(|_| ());
        let tile = encoder.finish(0);
        let mut read_log = Vec::new();
        let decoder = Recorder {
            inner: SymbolDecoder::init_symbol(&tile, hdr.disable_cdf_update),
            log: &mut read_log,
        };
        let got = match (
            decode_tile(decoder, seq, hdr, &mut read, &mut read_samples, tile_num),
            &want,
        ) {
            (Ok(d), Ok(())) => d.inner.exit_symbol(),
            (got, _) => got.map(|_| ()),
        };
        assert_eq!(read_log, written_log, "tile {tile_num}");
        assert_eq!(got, want, "tile {tile_num}");
        let failed = got.is_err();
        out.push((tile, got));
        if failed {
            break;
        }
    }
    assert!(written == read);
    assert!(written_samples == read_samples);
    (out, read)
}

fn round_trip(seq: &SequenceHeader, hdr: &FrameHeader, seed: u64) -> Tiles {
    round_trip_blocks(seq, hdr, seed, 50).0
}

#[test]
fn random_intra_frames_round_trip() {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut decoded = 0;
    let mut screen_content = 0;
    let mut tiles = 0;
    let mut invalid_mvs = 0;
    let mut configs = 0;
    while decoded < 120 || screen_content < 40 || invalid_mvs < 5 {
        configs += 1;
        assert!(configs < 2000, "too few configurations are valid");
        let config = random_config(&mut rng);
        let Ok((seq, hdr)) = headers(&config) else {
            continue;
        };
        let (results, _) = round_trip_blocks(&seq, &hdr, rng.next(), 50);
        invalid_mvs += results
            .iter()
            .filter(
                |(_, r)| matches!(r, Err(Error::Invalid(why)) if why.contains("intra block copy")),
            )
            .count();
        if results.iter().all(|(_, r)| r.is_ok()) {
            decoded += 1;
            screen_content += usize::from(hdr.allow_screen_content_tools);
            tiles += results.len();
        }
    }
    assert!(tiles > decoded);
}

/// Frames wide enough for intra block copy to reach back past its delay,
/// with symbols mostly the first of their alphabet, so that most motion
/// vectors are the predicted ones: blocks copied from many positions,
/// through motion vector stacks of copied neighbours.
#[test]
fn intra_block_copy_frames_round_trip() {
    let mut rng = Rng(0x1b_c0b7_0000_0003);
    let mut decoded = 0;
    let mut copied = 0;
    let mut configs = 0;
    while decoded < 5 || copied < 5000 {
        configs += 1;
        assert!(
            configs < 400,
            "too few frames decode: {decoded}, {copied} blocks copied"
        );
        let mut config = random_config(&mut rng);
        config.width = 300 + rng.below(500) as u32;
        config.height = 40 + rng.below(200) as u32;
        config.screen_content = true;
        config.intrabc = true;
        config.superres_code = None;
        config.tile_increments = (0, rng.below(2) as u32);
        let Ok((seq, hdr)) = headers(&config) else {
            continue;
        };
        assert!(hdr.allow_intrabc);
        let (results, blocks) = round_trip_blocks(&seq, &hdr, rng.next(), 90);
        copied += blocks.each_mi().filter(|mi| mi.is_inter).count();
        decoded += usize::from(results.iter().all(|(_, r)| r.is_ok()));
    }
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
        TileBlocks::whole(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize).unwrap();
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
        TileBlocks::whole(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize).unwrap();
    let mut log = Vec::new();
    let counter = Recorder {
        inner: SymbolDecoder::init_symbol(&[0x80], false),
        log: &mut log,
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
        .each_mi()
        .filter(|mi| **mi != Default::default())
        .count();
    assert!(
        decoded > 0 && decoded * 1000 < blocks.each_mi().count(),
        "{decoded}"
    );
}
