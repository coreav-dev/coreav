//! The symbol decoder against a literal transcription of sections 8.2.2 to
//! 8.2.6 in `i64` arithmetic, which reads every bit through a bounds check:
//! on every tile of up to one byte, a sample of two-byte tiles, random
//! tiles, many symbols past a tile's end and exits at `SymbolMaxBits` of
//! exactly -14 and -15, with the default CDFs, counts near the adaptation
//! rate's steps and extreme values.

use crate::cdf::Cdfs;
use crate::error::Error;
use crate::symbol::{SymbolDecoder, Symbols};

/// The specification's decoder, line by line.
struct Ref<'a> {
    data: &'a [u8],
    pos: i64,
    val: i64,
    range: i64,
    max_bits: i64,
    disable: bool,
}

impl<'a> Ref<'a> {
    fn bit(&self, p: i64) -> i64 {
        assert!(
            p >= 0 && (p as usize) < self.data.len() * 8,
            "spec reads outside the tile at {p}"
        );
        i64::from((self.data[p as usize / 8] >> (7 - p as usize % 8)) & 1)
    }
    fn f(&mut self, n: i64) -> i64 {
        let mut x = 0;
        for _ in 0..n {
            x = 2 * x + self.bit(self.pos);
            self.pos += 1;
        }
        x
    }
    fn init(data: &'a [u8], disable: bool) -> Self {
        let sz = data.len() as i64;
        let mut r = Ref {
            data,
            pos: 0,
            val: 0,
            range: 1 << 15,
            max_bits: 8 * sz - 15,
            disable,
        };
        let num_bits = (sz * 8).min(15);
        let buf = r.f(num_bits);
        let padded = buf << (15 - num_bits);
        r.val = ((1 << 15) - 1) ^ padded;
        r
    }
    #[expect(clippy::needless_range_loop, reason = "the loop transcribes 8.2.6")]
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() as i64 - 1;
        let mut cur = self.range;
        let mut symbol: i64 = -1;
        let mut prev;
        loop {
            symbol += 1;
            prev = cur;
            let f = (1 << 15) - i64::from(cdf[symbol as usize]);
            cur = ((self.range >> 8) * (f >> 6)) >> 1;
            cur += 4 * (n - symbol - 1);
            if self.val >= cur {
                break;
            }
        }
        self.range = prev - cur;
        self.val -= cur;
        assert!(self.range > 0 && self.range < (1 << 16) && self.val >= 0 && self.val < self.range);
        let bits = 15 - (63 - self.range.leading_zeros() as i64);
        self.range <<= bits;
        let num_bits = bits.min(self.max_bits.max(0));
        let new_data = self.f(num_bits);
        let padded = new_data << (bits - num_bits);
        self.val = padded ^ (((self.val + 1) << bits) - 1);
        self.max_bits -= bits;
        if !self.disable {
            let nn = n as usize;
            let c = i64::from(cdf[nn]);
            let rate = 3
                + i64::from(c > 15)
                + i64::from(c > 31)
                + (63 - (n as u64).leading_zeros() as i64).min(2);
            let mut tmp: i64 = 0;
            for i in 0..nn - 1 {
                if i as i64 == symbol {
                    tmp = 1 << 15;
                }
                let v = i64::from(cdf[i]);
                let nv = if tmp < v {
                    v - ((v - tmp) >> rate)
                } else {
                    v + ((tmp - v) >> rate)
                };
                cdf[i] = nv as u16;
            }
            cdf[nn] += u16::from(cdf[nn] < 32);
        }
        symbol as usize
    }
    fn read_bool(&mut self) -> bool {
        let saved = self.disable;
        self.disable = true;
        let b = self.read_symbol(&mut [1 << 14, 1 << 15, 0]) == 1;
        self.disable = saved;
        b
    }
    fn read_literal(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |x, _| 2 * x + u32::from(self.read_bool()))
    }
    fn exit(mut self) -> u8 {
        if self.max_bits < -14 {
            return 1;
        }
        let trailing = self.pos - 15.min(self.max_bits + 15);
        self.pos += self.max_bits.max(0);
        let end = self.pos;
        assert_eq!(end % 8, 0);
        assert_eq!(end as usize, self.data.len() * 8);
        if self.bit(trailing) != 1 {
            return 2;
        }
        if (trailing + 1..end).any(|x| self.bit(x) != 0) {
            return 3;
        }
        0
    }
}

fn kind(r: crate::error::Result<()>) -> u8 {
    match r {
        Ok(()) => 0,
        Err(Error::Invalid("a tile's symbols need more bits than the tile holds")) => 1,
        Err(Error::Invalid("a tile's trailing one bit is zero")) => 2,
        Err(Error::Invalid("a tile's trailing bits have a one after the first")) => 3,
        Err(e) => panic!("unexpected {e:?}"),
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

fn models() -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    for q in [0, 21, 61, 121] {
        Cdfs::new(q).for_each_mut(|c| out.push(c.to_vec()));
    }
    let base = out.clone();
    for c in base.iter().filter(|c| c.len() >= 15) {
        for count in [15u16, 16, 31, 32] {
            let mut c = c.clone();
            *c.last_mut().unwrap() = count;
            out.push(c);
        }
    }
    out.push(vec![1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 32768, 0]);
    out.push(vec![
        32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767, 32767,
        32767, 32767, 32768, 32,
    ]);
    out.push(vec![1, 32768, 0]);
    out.push(vec![32767, 32768, 31]);
    out
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Bool,
    Lit(u32),
    Sym(usize),
}

fn ops(rng: &mut Rng, nmodels: usize, len: usize) -> Vec<Op> {
    (0..len)
        .map(|_| match rng.below(5) {
            0 => Op::Bool,
            1 => Op::Lit([0, 1, 15, 16, 31, 32][rng.below(6)].min(rng.below(33) as u32 | 1)),
            _ => Op::Sym(rng.below(nmodels)),
        })
        .collect()
}

fn diff(tile: &[u8], ops: &[Op], models: &[Vec<u16>], disable: bool) -> u8 {
    let mut a = models.to_vec();
    let mut b = models.to_vec();
    let mut d = SymbolDecoder::init_symbol(tile, disable);
    let mut r = Ref::init(tile, disable);
    for (i, op) in ops.iter().enumerate() {
        match *op {
            Op::Bool => assert_eq!(d.read_bool(), r.read_bool(), "op {i} tile {tile:02x?}"),
            Op::Lit(n) => assert_eq!(d.read_literal(n), r.read_literal(n), "op {i}"),
            Op::Sym(m) => {
                let s = d.read_symbol(&mut a[m]);
                assert_eq!(s, r.read_symbol(&mut b[m]), "op {i} tile {tile:02x?}");
                assert!(s < a[m].len() - 1);
                assert_eq!(a[m], b[m]);
            }
        }
        assert_eq!(d.exhausted(), r.max_bits < -14, "op {i} tile {tile:02x?}");
    }
    let k = r.exit();
    assert_eq!(
        kind(d.exit_symbol()),
        k,
        "exit tile {tile:02x?} ops {ops:?}"
    );
    k
}

#[test]
fn short_tiles_match_the_spec() {
    let ms = models();
    let mut rng = Rng(0xdead_beef);
    let seqs: Vec<Vec<Op>> = (0..6)
        .map(|i| ops(&mut rng, ms.len(), [0, 1, 2, 5, 20, 200][i]))
        .collect();
    let mut hist = [0usize; 4];
    let mut tiles: Vec<Vec<u8>> = vec![vec![]];
    tiles.extend((0..=255u8).map(|a| vec![a]));
    let mut sample = Rng(0x5eed);
    for a in 0..=255u8 {
        tiles.push(vec![a, 0]);
        tiles.push(vec![a, 0x80]);
        tiles.push(vec![a, sample.next() as u8]);
    }
    for t in &tiles {
        for s in &seqs {
            hist[diff(t, s, &ms, false) as usize] += 1;
        }
        for n in 0..=40usize {
            let mut d = SymbolDecoder::init_symbol(t, false);
            let mut r = Ref::init(t, false);
            for _ in 0..n {
                assert_eq!(d.read_bool(), r.read_bool());
            }
            assert_eq!(kind(d.exit_symbol()), r.exit());
        }
    }
    eprintln!("short tiles exit kinds {hist:?}");
}

#[test]
fn random_tiles_match_the_spec() {
    let ms = models();
    let mut rng = Rng(0x1234_5678_9abc);
    let mut hist = [0usize; 4];
    for i in 0..3_000 {
        let len = [3, 4, 5, 8, 16, 64, 300][rng.below(7)];
        let mut tile: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if i % 2 == 0 {
            let z = rng.below(len + 1);
            for b in &mut tile[z..] {
                *b = 0;
            }
            if z > 0 && i % 4 == 0 {
                tile[z - 1] = 0x80;
            }
        }
        let n = rng.below(len * 10 + 30);
        let s = ops(&mut rng, ms.len(), n);
        hist[diff(&tile, &s, &ms, i % 7 == 0) as usize] += 1;
    }
    eprintln!("random tiles exit kinds {hist:?}");
    assert!(hist.iter().all(|&h| h > 0));
}

#[test]
fn many_symbols_past_the_end() {
    let ms = models();
    let mut rng = Rng(99);
    for tile in [&[][..], &[0x80], &[0xff, 0xff], &[0, 0]] {
        let s = ops(&mut rng, ms.len(), 10_000);
        assert_eq!(diff(tile, &s, &ms, false), 1);
        let mut d = SymbolDecoder::init_symbol(tile, false);
        for _ in 0..1_000 {
            d.read_literal(32);
        }
        assert_eq!(kind(d.exit_symbol()), 1);
    }
}

#[test]
fn exit_at_exactly_minus_14_and_minus_15() {
    let ms = models();
    let mut rng = Rng(4242);
    let mut seen = [0usize; 2];
    for _ in 0..4_000 {
        let len = 1 + rng.below(6);
        let tile: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let mut r = Ref::init(&tile, false);
        let mut d = SymbolDecoder::init_symbol(&tile, false);
        let mut a = ms.clone();
        let mut b = ms.clone();
        while r.max_bits > -14 {
            if rng.below(2) == 0 {
                assert_eq!(d.read_bool(), r.read_bool());
            } else {
                let m = rng.below(ms.len());
                assert_eq!(d.read_symbol(&mut a[m]), r.read_symbol(&mut b[m]));
            }
        }
        if r.max_bits == -14 {
            seen[0] += 1;
            assert_eq!(kind(d.exit_symbol()), r.exit());
        } else if r.max_bits == -15 {
            seen[1] += 1;
            assert_eq!(kind(d.exit_symbol()), 1);
        }
    }
    eprintln!("exact -14: {}, exact -15: {}", seen[0], seen[1]);
    assert!(seen[0] > 0 && seen[1] > 0);
}
