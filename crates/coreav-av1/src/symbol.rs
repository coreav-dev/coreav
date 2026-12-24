//! The symbol decoder (section 8.2), which reads a tile's arithmetic-coded
//! data: its initialization, the symbol decoding process with its CDF
//! adaptation, booleans, literals, and the exit process that checks the
//! tile's trailing bits.

use crate::error::{Error, Result};

/// `EC_PROB_SHIFT`.
const EC_PROB_SHIFT: u32 = 6;
/// `EC_MIN_PROB`.
const EC_MIN_PROB: u32 = 4;

/// What the tile decoder reads its symbols from: the symbol decoder, or in
/// tests an encoder that chooses each symbol and writes it.
pub(crate) trait Symbols {
    /// The symbol decoding process (8.2.6): the symbol of the `N` values
    /// whose cumulative distribution is `cdf`, `N + 1` entries long. Adapts
    /// `cdf` unless `disable_cdf_update`.
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize;

    /// [`Symbols::read_symbol`] with an array whose length the compiler knows.
    fn read_symbol_of<const LEN: usize>(&mut self, cdf: &mut [u16; LEN]) -> usize {
        self.read_symbol(cdf)
    }

    /// Whether the symbols read so far already need more than the 14 bits
    /// past the tile's end that the exit process allows, so that the tile
    /// can only fail.
    fn exhausted(&self) -> bool;

    /// `read_bool( )` (8.2.3).
    fn read_bool(&mut self) -> bool {
        self.read_symbol(&mut [1 << 14, 1 << 15, 0]) == 1
    }

    /// `read_literal( n )` (8.2.5), for `n` up to 32.
    fn read_literal(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |x, _| (x << 1) | u32::from(self.read_bool()))
    }
}

/// The symbol decoder of one tile.
///
/// The process of 8.2.6 appends the bits it reads to `SymbolValue` inverted,
/// so `SymbolValue` and the bits after it are one number, read by the word.
pub(crate) struct SymbolDecoder<'a> {
    /// The tile's `sz` bytes.
    data: &'a [u8],
    /// The number of bytes in `value` so far, with the zero bytes that
    /// follow `data` there.
    next: usize,
    /// `SymbolValue`, then the `lookahead` bits after it, inverted.
    value: u64,
    /// The number of bits in `value` that the process has not read yet.
    lookahead: u32,
    /// `SymbolRange`.
    symbol_range: u32,
    /// `disable_cdf_update`.
    disable_cdf_update: bool,
}

impl<'a> SymbolDecoder<'a> {
    /// `init_symbol( sz )` (8.2.2) for a tile whose `sz` bytes are `data`.
    /// The copies of the CDF arrays the process makes are the caller's.
    pub(crate) fn init_symbol(data: &'a [u8], disable_cdf_update: bool) -> Self {
        let mut decoder = SymbolDecoder {
            data,
            next: 0,
            value: 0,
            lookahead: 0,
            symbol_range: 1 << 15,
            disable_cdf_update,
        };
        decoder.refill();
        decoder.lookahead -= 15;
        decoder
    }

    /// Appends bytes while `SymbolValue`, of 16 bits, and the bits after it
    /// fit in `value`: at least 4 when there are fewer than 16 such bits.
    #[inline(never)]
    fn refill(&mut self) {
        let count = (48 - self.lookahead) / 8;
        let rest = self.data.get(self.next..).unwrap_or_default();
        if let Some(word) = rest.first_chunk::<8>() {
            let bytes = !u64::from_be_bytes(*word) >> (64 - 8 * count);
            self.value = (self.value << (8 * count)) | bytes;
        } else {
            for i in 0..count as usize {
                let byte = rest.get(i).copied().unwrap_or(0);
                self.value = (self.value << 8) | u64::from(!byte);
            }
        }
        self.next += count as usize;
        self.lookahead += 8 * count;
    }

    /// `SymbolMaxBits`: negative once the decoder has used zero bits past
    /// the end of `data`.
    fn symbol_max_bits(&self) -> i64 {
        self.data.len() as i64 * 8 - (self.next as i64 * 8 - i64::from(self.lookahead))
    }

    /// The end of the symbol decoding process: the symbol is the one whose
    /// interval is from `cur` to `prev`.
    #[inline(always)]
    fn take(&mut self, prev: u32, cur: u32) {
        self.value -= u64::from(cur) << self.lookahead;
        let range = prev - cur;
        let bits = 15 - range.ilog2();
        self.symbol_range = range << bits;
        if self.lookahead < bits {
            self.refill();
        }
        self.lookahead -= bits;
    }

    /// `exit_symbol( )` (8.2.4): the trailing bits that end the tile must
    /// be a one then zeros to its end, and the decoder may have used at
    /// most 14 of the zero bits past that end.
    pub(crate) fn exit_symbol(self) -> Result<()> {
        let symbol_max_bits = self.symbol_max_bits();
        if symbol_max_bits < -14 {
            return Err(Error::Invalid(
                "a tile's symbols need more bits than the tile holds",
            ));
        }
        let padding_end_position = self.data.len() * 8;
        let position = padding_end_position - symbol_max_bits.max(0) as usize;
        let trailing_bit_position = position - (symbol_max_bits + 15).min(15) as usize;
        let bit = |position: usize| {
            self.data
                .get(position / 8)
                .is_some_and(|byte| (byte >> (7 - position % 8)) & 1 == 1)
        };
        if !bit(trailing_bit_position) {
            return Err(Error::Invalid("a tile's trailing one bit is zero"));
        }
        let first_padding = trailing_bit_position + 1;
        let first_whole_byte = first_padding.div_ceil(8);
        let partial = (first_padding..(first_whole_byte * 8).min(padding_end_position)).any(&bit);
        let whole = self
            .data
            .get(first_whole_byte..padding_end_position / 8)
            .is_some_and(|bytes| bytes.iter().any(|&byte| byte != 0));
        if partial || whole {
            return Err(Error::Invalid(
                "a tile's trailing bits have a one after the first",
            ));
        }
        Ok(())
    }
}

impl SymbolDecoder<'_> {
    /// The symbol decoding process (8.2.6), compiled for each array length
    /// that a caller knows.
    #[inline(always)]
    fn decode(&mut self, cdf: &mut [u16]) -> usize {
        let last = cdf.len().saturating_sub(2);
        let symbol_value = (self.value >> self.lookahead) as u32;
        let mut prev = self.symbol_range;
        // cdf[ N - 1 ] is 1 << 15, so the last symbol's `cur` is 0.
        let mut cur = 0;
        let mut symbol = last;
        let mut least = EC_MIN_PROB * last as u32;
        for (i, &value) in cdf.iter().take(last).enumerate() {
            let f = (1u32 << 15).saturating_sub(value.into());
            let bound =
                (((self.symbol_range >> 8) * (f >> EC_PROB_SHIFT)) >> (7 - EC_PROB_SHIFT)) + least;
            if symbol_value >= bound {
                cur = bound;
                symbol = i;
                break;
            }
            prev = bound;
            least -= EC_MIN_PROB;
        }
        self.take(prev, cur);
        if !self.disable_cdf_update {
            adapt(cdf, symbol);
        }
        symbol
    }
}

impl Symbols for SymbolDecoder<'_> {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        self.decode(cdf)
    }

    fn read_symbol_of<const LEN: usize>(&mut self, cdf: &mut [u16; LEN]) -> usize {
        self.decode(cdf)
    }

    #[inline]
    fn read_bool(&mut self) -> bool {
        let cur = ((self.symbol_range >> 8) << 7) + EC_MIN_PROB;
        let bit = self.value < u64::from(cur) << self.lookahead;
        if bit {
            self.take(cur, 0);
        } else {
            self.take(self.symbol_range, cur);
        }
        bit
    }

    fn exhausted(&self) -> bool {
        self.symbol_max_bits() < -14
    }
}

/// The adaptation of `cdf`, `N + 1` entries long, after decoding `symbol`
/// (8.2.6).
#[inline(always)]
fn adapt(cdf: &mut [u16], symbol: usize) {
    let Some((count, values)) = cdf.split_last_mut() else {
        return;
    };
    let n = values.len();
    if n < 2 {
        return;
    }
    let rate = 3 + u32::from(*count > 15) + u32::from(*count > 31) + n.ilog2().min(2);
    // Without a branch on the symbol, which the compiler can vectorize.
    for (i, value) in (0u16..).zip(values.iter_mut().take(n - 1)) {
        let below = value.wrapping_sub(*value >> rate);
        let above = value.wrapping_add((1u16 << 15).wrapping_sub(*value) >> rate);
        *value = if i < symbol as u16 { below } else { above };
    }
    *count += u16::from(*count < 32);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{SymbolDecoder, Symbols, adapt};
    use crate::cdf::{Cdfs, DEFAULT_INTRA_FRAME_Y_MODE_CDF};
    use crate::error::Error;
    use std::collections::HashSet;

    /// An arithmetic encoder for the decoder above, derived from its
    /// equations. With `X` the bits the decoder has read so far as one
    /// number, `SymbolValue` is `A - 1 - X`, where `A`, the top of an
    /// interval `[A - SymbolRange, A)` that holds `X`, is shifted with
    /// `SymbolRange` on each renormalization. Decoding a symbol keeps
    /// `X` in `[A - prev, A - cur)` and makes `A - cur` the new top. The
    /// encoder tracks `A` exactly and finally writes the bits `P` of
    /// the renormalizations, the one bit the exit process wants, then
    /// zeros: `X` is then `P * 2^15 + 2^14`, which the largest such `P`
    /// below `A` keeps inside the last interval, at least `2^15` wide.
    pub(crate) struct Encoder {
        /// `A`, as 32-bit limbs, least significant first.
        top: Vec<u32>,
        range: u32,
        /// The renormalization bits so far.
        bits: usize,
    }

    impl Encoder {
        pub(crate) fn new() -> Self {
            Encoder {
                top: vec![1 << 15],
                range: 1 << 15,
                bits: 0,
            }
        }

        fn bound(&self, cdf: &[u16], i: usize) -> u32 {
            let n = cdf.len() - 1;
            if i + 1 == n {
                return 0;
            }
            let f = 32768 - u32::from(cdf[i]);
            (((self.range >> 8) * (f >> 6)) >> 1) + 4 * (n - i - 1) as u32
        }

        /// Whether `symbol` has a nonempty interval inside the current one
        /// under `cdf`. A first value of 0 can push early bounds past
        /// `SymbolRange`; the default tables and adaptation never make one.
        pub(crate) fn codable(&self, cdf: &[u16], symbol: usize) -> bool {
            let prev = if symbol == 0 {
                self.range
            } else {
                self.bound(cdf, symbol - 1)
            };
            self.bound(cdf, symbol) < prev && prev <= self.range
        }

        pub(crate) fn symbol(&mut self, cdf: &mut [u16], symbol: usize, adapting: bool) {
            assert!(self.codable(cdf, symbol));
            let prev = if symbol == 0 {
                self.range
            } else {
                self.bound(cdf, symbol - 1)
            };
            let cur = self.bound(cdf, symbol);
            self.sub(cur);
            self.range = prev - cur;
            let shift = self.range.leading_zeros() - 16;
            self.shl(shift);
            self.range <<= shift;
            self.bits += shift as usize;
            if adapting {
                adapt(cdf, symbol);
            }
        }

        fn bool(&mut self, value: bool) {
            self.symbol(&mut [1 << 14, 1 << 15, 0], usize::from(value), false);
        }

        fn literal(&mut self, n: u32, value: u32) {
            for i in (0..n).rev() {
                self.bool((value >> i) & 1 == 1);
            }
        }

        fn sub(&mut self, x: u32) {
            let mut borrow = u64::from(x);
            for limb in &mut self.top {
                let v = i64::from(*limb) - borrow as i64;
                *limb = v.rem_euclid(1 << 32) as u32;
                borrow = u64::from(v < 0);
            }
            assert_eq!(borrow, 0);
        }

        fn shl(&mut self, n: u32) {
            if n == 0 {
                return;
            }
            let mut carry = 0;
            for limb in &mut self.top {
                let v = (u64::from(*limb) << n) | carry;
                *limb = v as u32;
                carry = v >> 32;
            }
            if carry != 0 {
                self.top.push(carry as u32);
            }
        }

        fn bit(&self, i: usize) -> bool {
            self.top
                .get(i / 32)
                .is_some_and(|limb| (limb >> (i % 32)) & 1 == 1)
        }

        /// The tile: `P`, a one, zeros to a byte boundary, then `pad`
        /// more zero bytes.
        pub(crate) fn finish(mut self, pad: usize) -> Vec<u8> {
            self.sub((1 << 14) + 1);
            let mut out = Vec::new();
            let mut push = |i: usize, b: bool| {
                if i % 8 == 0 {
                    out.push(0);
                }
                if b {
                    *out.last_mut().unwrap() |= 0x80 >> (i % 8);
                }
            };
            for i in 0..self.bits {
                push(i, self.bit(self.bits - 1 - i + 15));
            }
            push(self.bits, true);
            out.extend(std::iter::repeat_n(0, pad));
            out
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

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[derive(Debug, PartialEq)]
    enum Op {
        Symbol { model: usize, value: usize },
        Bool(bool),
        Literal { n: u32, value: u32 },
    }

    /// A random CDF of 2 to 16 symbols, extreme values included.
    fn random_cdf(rng: &mut Rng) -> Vec<u16> {
        let n = 2 + rng.below(15);
        let mut values: Vec<u16> = (0..n - 1)
            .map(|_| match rng.below(8) {
                0 => 0,
                1 => 32768,
                2 => 1,
                _ => rng.below(32769) as u16,
            })
            .collect();
        values.sort_unstable();
        values.extend([32768, 0]);
        values
    }

    fn default_cdfs() -> Vec<Vec<u16>> {
        let mut out = Vec::new();
        for q in [0, 21, 61, 121] {
            Cdfs::new(q).for_each_mut(|cdf| out.push(cdf.to_vec()));
        }
        out.extend(
            DEFAULT_INTRA_FRAME_Y_MODE_CDF
                .iter()
                .flatten()
                .map(|cdf| cdf.to_vec()),
        );
        out
    }

    /// Encodes random operations on `models`, decodes them and checks the
    /// values, the models after adaptation, and the exit process.
    fn round_trip(rng: &mut Rng, models: &[Vec<u16>], count: usize, adapting: bool, pad: usize) {
        let mut encoder_models = models.to_vec();
        let mut encoder = Encoder::new();
        let mut ops = Vec::new();
        for _ in 0..count {
            let op = match rng.below(4) {
                0 => Op::Bool(rng.below(2) == 1),
                1 => {
                    let n = rng.below(33) as u32;
                    let value = if n == 0 {
                        0
                    } else {
                        (rng.next() as u32) >> (32 - n)
                    };
                    Op::Literal { n, value }
                }
                _ => {
                    let model = rng.below(models.len());
                    let cdf = &encoder_models[model];
                    let codable: Vec<usize> = (0..cdf.len() - 1)
                        .filter(|&s| encoder.codable(cdf, s))
                        .collect();
                    if codable.is_empty() {
                        Op::Bool(false)
                    } else {
                        let value = codable[rng.below(codable.len())];
                        Op::Symbol { model, value }
                    }
                }
            };
            match op {
                Op::Bool(b) => encoder.bool(b),
                Op::Literal { n, value } => encoder.literal(n, value),
                Op::Symbol { model, value } => {
                    encoder.symbol(&mut encoder_models[model], value, adapting)
                }
            }
            ops.push(op);
        }
        let tile = encoder.finish(pad);
        let mut decoder_models = models.to_vec();
        let mut decoder = SymbolDecoder::init_symbol(&tile, !adapting);
        for op in &ops {
            let got = match *op {
                Op::Bool(_) => Op::Bool(decoder.read_bool()),
                Op::Literal { n, .. } => Op::Literal {
                    n,
                    value: decoder.read_literal(n),
                },
                Op::Symbol { model, .. } => Op::Symbol {
                    model,
                    value: decoder.read_symbol(&mut decoder_models[model]),
                },
            };
            assert_eq!(&got, op);
        }
        assert_eq!(decoder_models, encoder_models);
        if !adapting {
            assert_eq!(decoder_models, models);
        }
        decoder.exit_symbol().unwrap();
    }

    #[test]
    fn hand_computed_tiles() {
        let mut d = SymbolDecoder::init_symbol(&[0xc0], false);
        assert!(d.read_bool());
        d.exit_symbol().unwrap();
        let mut d = SymbolDecoder::init_symbol(&[0x20], false);
        assert!(!d.read_bool());
        d.exit_symbol().unwrap();
        SymbolDecoder::init_symbol(&[0x80], false)
            .exit_symbol()
            .unwrap();
        SymbolDecoder::init_symbol(&[0x80, 0], false)
            .exit_symbol()
            .unwrap();
        SymbolDecoder::init_symbol(&[0x80, 0, 0, 0], false)
            .exit_symbol()
            .unwrap();
    }

    #[test]
    fn the_trailing_bits_must_be_a_one_then_zeros() {
        let trailing = Err(Error::Invalid("a tile's trailing one bit is zero"));
        let padding = Err(Error::Invalid(
            "a tile's trailing bits have a one after the first",
        ));
        assert_eq!(
            SymbolDecoder::init_symbol(&[0], false).exit_symbol(),
            trailing
        );
        assert_eq!(
            SymbolDecoder::init_symbol(&[0x40], false).exit_symbol(),
            trailing
        );
        assert_eq!(
            SymbolDecoder::init_symbol(&[0xc0], false).exit_symbol(),
            padding
        );
        assert_eq!(
            SymbolDecoder::init_symbol(&[0x81], false).exit_symbol(),
            padding
        );
        assert_eq!(
            SymbolDecoder::init_symbol(&[0x80, 0, 1], false).exit_symbol(),
            padding
        );
        let mut d = SymbolDecoder::init_symbol(&[0x80], false);
        assert!(d.read_bool());
        assert_eq!(d.exit_symbol(), trailing);
    }

    #[test]
    fn a_tile_may_use_at_most_14_bits_past_its_end() {
        let too_many = Err(Error::Invalid(
            "a tile's symbols need more bits than the tile holds",
        ));
        assert_eq!(
            SymbolDecoder::init_symbol(&[], false).exit_symbol(),
            too_many
        );
        let mut d = SymbolDecoder::init_symbol(&[0x80], false);
        d.read_literal(32);
        assert_eq!(d.exit_symbol(), too_many);
        let mut rng = Rng(7);
        for count in 1..200 {
            let mut encoder = Encoder::new();
            let values: Vec<bool> = (0..count).map(|_| rng.below(2) == 1).collect();
            values.iter().for_each(|&b| encoder.bool(b));
            let tile = encoder.finish(0);
            let mut d = SymbolDecoder::init_symbol(&tile, false);
            assert!(values.iter().all(|&b| d.read_bool() == b));
            d.read_literal(15);
            assert_eq!(d.exit_symbol(), too_many);
        }
    }

    #[test]
    fn adaptation_by_hand() {
        let mut cdf = [16384, 32768, 0];
        adapt(&mut cdf, 0);
        assert_eq!(cdf, [17408, 32768, 1]);
        adapt(&mut cdf, 1);
        assert_eq!(cdf, [16320, 32768, 2]);
        let mut cdf = [16384, 32768, 16];
        adapt(&mut cdf, 0);
        assert_eq!(cdf, [16896, 32768, 17]);
        let mut cdf = [16384, 32768, 32];
        adapt(&mut cdf, 0);
        assert_eq!(cdf, [16640, 32768, 32]);
        let mut cdf = [8192, 16384, 24576, 32768, 0];
        adapt(&mut cdf, 1);
        assert_eq!(cdf, [8192 - 256, 16384 + 512, 24576 + 256, 32768, 1]);
        let mut cdf = [1000; 17];
        cdf[15] = 32768;
        cdf[16] = 0;
        adapt(&mut cdf, 15);
        assert_eq!(cdf[..15], [1000 - 31; 15]);
    }

    #[test]
    fn disabled_updates_leave_the_cdf() {
        let mut rng = Rng(3);
        let models: Vec<Vec<u16>> = (0..8).map(|_| random_cdf(&mut rng)).collect();
        for _ in 0..50 {
            round_trip(&mut rng, &models, 300, false, 0);
        }
    }

    #[test]
    fn random_models_round_trip() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for i in 0..400 {
            let models: Vec<Vec<u16>> = (0..1 + rng.below(6))
                .map(|_| random_cdf(&mut rng))
                .collect();
            let count = rng.below(600);
            round_trip(&mut rng, &models, count, true, i % 3);
        }
    }

    #[test]
    fn default_models_round_trip() {
        let models = default_cdfs();
        let mut rng = Rng(11);
        for i in 0..100 {
            round_trip(&mut rng, &models, 2000, true, i % 2);
        }
    }

    #[test]
    fn arbitrary_bytes_decode_without_overflow() {
        let mut rng = Rng(5);
        for _ in 0..2000 {
            let tile: Vec<u8> = (0..rng.below(40)).map(|_| rng.next() as u8).collect();
            let mut models: Vec<Vec<u16>> = (0..4).map(|_| random_cdf(&mut rng)).collect();
            let mut d = SymbolDecoder::init_symbol(&tile, rng.below(2) == 1);
            for _ in 0..rng.below(400) {
                match rng.below(3) {
                    0 => {
                        d.read_bool();
                    }
                    1 => {
                        d.read_literal(rng.below(33) as u32);
                    }
                    _ => {
                        let model = &mut models[rng.below(4)];
                        let n = model.len() - 1;
                        assert!(d.read_symbol(model) < n);
                    }
                }
            }
            let _ = d.exit_symbol();
        }
    }

    #[test]
    fn every_default_is_a_cdf() {
        let models = default_cdfs();
        assert!(models.len() > 1000);
        for cdf in &models {
            let (count, values) = cdf.split_last().unwrap();
            assert_eq!(*count, 0);
            assert!(values.len() >= 2);
            assert_eq!(values.last(), Some(&32768));
            assert!(values.windows(2).all(|w| w[0] <= w[1]));
        }
    }

    #[test]
    fn each_cdf_array_is_visited_once() {
        let mut cdfs = Cdfs::new(0);
        let mut seen = HashSet::new();
        let mut entries = 0;
        cdfs.for_each_mut(|cdf| {
            assert!(seen.insert(cdf.as_ptr()));
            entries += cdf.len();
        });
        assert_eq!(entries * 2, size_of::<Cdfs>());
    }

    #[test]
    fn base_q_idx_selects_the_coefficient_tables() {
        let groups = [0..=20, 21..=60, 61..=120, 121..=255];
        for (i, group) in groups.iter().enumerate() {
            let first = Cdfs::new(*group.start());
            assert_eq!(first, Cdfs::new(*group.end()));
            if let Some(next) = groups.get(i + 1) {
                let other = Cdfs::new(*next.start());
                assert_ne!(first, other);
                assert_eq!(first.y_mode, other.y_mode);
            }
        }
        assert_eq!(Cdfs::new(0).txb_skip, crate::cdf::DEFAULT_TXB_SKIP_CDF[0]);
        assert_eq!(Cdfs::new(255).coeff_br, crate::cdf::DEFAULT_COEFF_BR_CDF[3]);
    }
}
