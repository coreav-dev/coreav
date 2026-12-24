//! Dequantized coefficients to samples: the 2D inverse transform process
//! (section 7.13.3) with its 1D transforms (section 7.13.2), and the add of
//! its output to the prediction (step 3 of the reconstruct process,
//! section 7.12.3).

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::{
    COS128_LOOKUP, SINPI_1_9, SINPI_2_9, SINPI_3_9, SINPI_4_9, TRANSFORM_ROW_SHIFT,
};
use crate::{BitDepth, Pixel, PlaneMut, round2};

/// `TxSize`: the size of a transform block, numbered as the specification
/// numbers `TX_4X4` to `TX_64X16`, width first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TxSize {
    Tx4x4,
    Tx8x8,
    Tx16x16,
    Tx32x32,
    Tx64x64,
    Tx4x8,
    Tx8x4,
    Tx8x16,
    Tx16x8,
    Tx16x32,
    Tx32x16,
    Tx32x64,
    Tx64x32,
    Tx4x16,
    Tx16x4,
    Tx8x32,
    Tx32x8,
    Tx16x64,
    Tx64x16,
}

impl TxSize {
    const ALL: [TxSize; 19] = [
        TxSize::Tx4x4,
        TxSize::Tx8x8,
        TxSize::Tx16x16,
        TxSize::Tx32x32,
        TxSize::Tx64x64,
        TxSize::Tx4x8,
        TxSize::Tx8x4,
        TxSize::Tx8x16,
        TxSize::Tx16x8,
        TxSize::Tx16x32,
        TxSize::Tx32x16,
        TxSize::Tx32x64,
        TxSize::Tx64x32,
        TxSize::Tx4x16,
        TxSize::Tx16x4,
        TxSize::Tx8x32,
        TxSize::Tx32x8,
        TxSize::Tx16x64,
        TxSize::Tx64x16,
    ];

    /// The size numbered `value` (`TX_4X4` is 0), or `None` past
    /// `TX_64X16`.
    pub fn from_value(value: usize) -> Option<Self> {
        Self::ALL.get(value).copied()
    }

    /// `Tx_Width_Log2[ txSz ]` and `Tx_Height_Log2[ txSz ]`.
    pub fn log2(self) -> (u32, u32) {
        match self {
            TxSize::Tx4x4 => (2, 2),
            TxSize::Tx8x8 => (3, 3),
            TxSize::Tx16x16 => (4, 4),
            TxSize::Tx32x32 => (5, 5),
            TxSize::Tx64x64 => (6, 6),
            TxSize::Tx4x8 => (2, 3),
            TxSize::Tx8x4 => (3, 2),
            TxSize::Tx8x16 => (3, 4),
            TxSize::Tx16x8 => (4, 3),
            TxSize::Tx16x32 => (4, 5),
            TxSize::Tx32x16 => (5, 4),
            TxSize::Tx32x64 => (5, 6),
            TxSize::Tx64x32 => (6, 5),
            TxSize::Tx4x16 => (2, 4),
            TxSize::Tx16x4 => (4, 2),
            TxSize::Tx8x32 => (3, 5),
            TxSize::Tx32x8 => (5, 3),
            TxSize::Tx16x64 => (4, 6),
            TxSize::Tx64x16 => (6, 4),
        }
    }
}

/// A 1D inverse transform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Dct,
    Adst,
    Identity,
}

/// `TxType`: the 1D transforms of a transform block's columns and rows
/// (section 6.10.19), numbered as the specification numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxType {
    /// `DCT_DCT` (0).
    DctDct,
    /// `ADST_DCT` (1): columns ADST, rows DCT.
    AdstDct,
    /// `DCT_ADST` (2): columns DCT, rows ADST.
    DctAdst,
    /// `ADST_ADST` (3).
    AdstAdst,
    /// `FLIPADST_DCT` (4).
    FlipadstDct,
    /// `DCT_FLIPADST` (5).
    DctFlipadst,
    /// `FLIPADST_FLIPADST` (6).
    FlipadstFlipadst,
    /// `ADST_FLIPADST` (7).
    AdstFlipadst,
    /// `FLIPADST_ADST` (8).
    FlipadstAdst,
    /// `IDTX` (9).
    Idtx,
    /// `V_DCT` (10): columns DCT, rows identity.
    VDct,
    /// `H_DCT` (11): columns identity, rows DCT.
    HDct,
    /// `V_ADST` (12).
    VAdst,
    /// `H_ADST` (13).
    HAdst,
    /// `V_FLIPADST` (14).
    VFlipadst,
    /// `H_FLIPADST` (15).
    HFlipadst,
}

impl TxType {
    const ALL: [TxType; 16] = [
        TxType::DctDct,
        TxType::AdstDct,
        TxType::DctAdst,
        TxType::AdstAdst,
        TxType::FlipadstDct,
        TxType::DctFlipadst,
        TxType::FlipadstFlipadst,
        TxType::AdstFlipadst,
        TxType::FlipadstAdst,
        TxType::Idtx,
        TxType::VDct,
        TxType::HDct,
        TxType::VAdst,
        TxType::HAdst,
        TxType::VFlipadst,
        TxType::HFlipadst,
    ];

    /// The type numbered `value` (`DCT_DCT` is 0), or `None` past
    /// `H_FLIPADST`.
    pub fn from_value(value: usize) -> Option<Self> {
        Self::ALL.get(value).copied()
    }

    /// The transform of the columns and whether it is flipped (`flipUD`),
    /// then the transform of the rows and whether it is flipped (`flipLR`).
    fn parts(self) -> (Kind, bool, Kind, bool) {
        use Kind::{Adst, Dct, Identity};
        match self {
            TxType::DctDct => (Dct, false, Dct, false),
            TxType::AdstDct => (Adst, false, Dct, false),
            TxType::DctAdst => (Dct, false, Adst, false),
            TxType::AdstAdst => (Adst, false, Adst, false),
            TxType::FlipadstDct => (Adst, true, Dct, false),
            TxType::DctFlipadst => (Dct, false, Adst, true),
            TxType::FlipadstFlipadst => (Adst, true, Adst, true),
            TxType::AdstFlipadst => (Adst, false, Adst, true),
            TxType::FlipadstAdst => (Adst, true, Adst, false),
            TxType::Idtx => (Identity, false, Identity, false),
            TxType::VDct => (Dct, false, Identity, false),
            TxType::HDct => (Identity, false, Dct, false),
            TxType::VAdst => (Adst, false, Identity, false),
            TxType::HAdst => (Identity, false, Adst, false),
            TxType::VFlipadst => (Adst, true, Identity, false),
            TxType::HFlipadst => (Identity, false, Adst, true),
        }
    }
}

/// Whether `kind` is defined for 2 to the `n` points: the DCT for 4 to 64,
/// the ADST for 4 to 16, the identity for 4 to 32 (section 7.13.2).
fn defined(kind: Kind, n: u32) -> bool {
    match kind {
        Kind::Dct => (2..=6).contains(&n),
        Kind::Adst => (2..=4).contains(&n),
        Kind::Identity => (2..=5).contains(&n),
    }
}

/// The array `T` of the 1D transforms (section 7.13.2.1), with the range
/// `r` of the transform in progress.
struct Butterfly {
    t: [i64; 64],
    r: u32,
}

#[cfg(feature = "conformance")]
thread_local! {
    static BROKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a transform on this thread stored a value outside a range that
/// section 7.13.2 requires of a conforming stream since the last call,
/// which clears it. The specification does not define the output of such a
/// stream.
#[cfg(feature = "conformance")]
pub fn conformance_broken() -> bool {
    BROKEN.replace(false)
}

/// Notes a value that is not a signed integer of `bits` bits.
#[cfg(feature = "conformance")]
fn require(value: i64, bits: u32) {
    if !(-(1i64 << (bits - 1))..1i64 << (bits - 1)).contains(&value) {
        BROKEN.set(true);
    }
}

#[cfg(not(feature = "conformance"))]
fn require(_: i64, _: u32) {}

/// `brev( numBits, x )`.
pub(crate) fn brev(num_bits: u32, x: usize) -> usize {
    (0..num_bits).fold(0, |t, i| t | (((x >> i) & 1) << (num_bits - 1 - i)))
}

/// `cos128( angle )`.
pub(crate) fn cos128(angle: i32) -> i64 {
    let angle2 = (angle & 255) as usize;
    let at = |i: usize| i64::from(COS128_LOOKUP.get(i).copied().unwrap_or(0));
    match angle2 {
        0..=64 => at(angle2),
        65..=128 => -at(128 - angle2),
        129..=192 => -at(angle2 - 128),
        _ => at(256 - angle2),
    }
}

/// `sin128( angle )`.
pub(crate) fn sin128(angle: i32) -> i64 {
    cos128(angle - 64)
}

/// The inverse DCT array permutation process (section 7.13.2.2).
#[inline(always)]
pub(crate) fn dct_permutation<T: Copy, const N: usize>(t: &mut [T; N], n: u32) {
    let copy = *t;
    for (i, to) in t.iter_mut().enumerate().take(1 << n) {
        *to = copy.get(brev(n, i)).copied().unwrap_or(*to);
    }
}

/// The inverse ADST input array permutation process (section 7.13.2.4).
#[inline(always)]
pub(crate) fn adst_input_permutation<T: Copy, const N: usize>(t: &mut [T; N], n: u32) {
    let n0 = 1usize << n;
    let copy = *t;
    for (i, to) in t.iter_mut().enumerate().take(n0) {
        let idx = if i & 1 == 1 { i - 1 } else { n0 - i - 1 };
        *to = copy.get(idx).copied().unwrap_or(*to);
    }
}

/// The inverse ADST output array permutation process (section 7.13.2.5),
/// but for the negation of the odd elements.
#[inline(always)]
pub(crate) fn adst_output_permutation<T: Copy, const N: usize>(t: &mut [T; N], n: u32) {
    let copy = *t;
    for (i, to) in t.iter_mut().enumerate().take(1 << n) {
        let a = (i >> 3) & 1;
        let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
        let c = ((i >> 1) & 1) ^ ((i >> 2) & 1);
        let d = (i & 1) ^ ((i >> 1) & 1);
        let idx = ((d << 3) | (c << 2) | (b << 1) | a) >> (4 - n);
        *to = copy.get(idx).copied().unwrap_or(*to);
    }
}

/// The body of a DCT, or an ADST of 8 or 16 points, for a type whose `t` is
/// the array `T`, over its `get`, `set`, `b`, `h` and `minus`: one sequence
/// of butterflies for the scalar kernels and for the vector ones, whose
/// elements are the `T` of several rows or columns.
macro_rules! butterflies {
    // The inverse DCT process (section 7.13.2.3).
    (dct $t:ident, $n:expr, $r:expr) => {{
        dct_permutation(&mut $t.t, $n);
        let (n, r) = ($n as usize, $r);
        let b = |i: usize| brev(2, i) as i32;
        if n == 6 {
            for i in 0..16 {
                $t.b(32 + i, 63 - i, 63 - 4 * brev(4, i) as i32, false);
            }
        }
        if n >= 5 {
            for i in 0..8 {
                $t.b(16 + i, 31 - i, 6 + ((brev(3, 7 - i) as i32) << 3), false);
            }
        }
        if n == 6 {
            for i in 0..16 {
                $t.h(32 + i * 2, 33 + i * 2, i & 1 == 1, r);
            }
        }
        if n >= 4 {
            for i in 0..4 {
                $t.b(8 + i, 15 - i, 12 + (b(3 - i) << 4), false);
            }
        }
        if n >= 5 {
            for i in 0..8 {
                $t.h(16 + 2 * i, 17 + 2 * i, i & 1 == 1, r);
            }
        }
        if n == 6 {
            for i in 0..4 {
                for j in 0..2 {
                    $t.b(
                        62 - i * 4 - j,
                        33 + i * 4 + j,
                        60 - 16 * b(i) + 64 * j as i32,
                        true,
                    );
                }
            }
        }
        if n >= 3 {
            for i in 0..2 {
                $t.b(4 + i, 7 - i, 56 - 32 * i as i32, false);
            }
        }
        if n >= 4 {
            for i in 0..4 {
                $t.h(8 + 2 * i, 9 + 2 * i, i & 1 == 1, r);
            }
        }
        if n >= 5 {
            for i in 0..2 {
                for j in 0..2 {
                    let angle = 24 + ((j as i32) << 6) + ((1 - i as i32) << 5);
                    $t.b(30 - 4 * i - j, 17 + 4 * i + j, angle, true);
                }
            }
        }
        if n == 6 {
            for i in 0..8 {
                for j in 0..2 {
                    $t.h(32 + i * 4 + j, 35 + i * 4 - j, i & 1 == 1, r);
                }
            }
        }
        for i in 0..2 {
            $t.b(2 * i, 2 * i + 1, 32 + 16 * i as i32, i == 0);
        }
        if n >= 3 {
            for i in 0..2 {
                $t.h(4 + 2 * i, 5 + 2 * i, i == 1, r);
            }
        }
        if n >= 4 {
            for i in 0..2 {
                $t.b(14 - i, 9 + i, 48 + 64 * i as i32, true);
            }
        }
        if n >= 5 {
            for i in 0..4 {
                for j in 0..2 {
                    $t.h(16 + 4 * i + j, 19 + 4 * i - j, i & 1 == 1, r);
                }
            }
        }
        if n == 6 {
            for i in 0..2 {
                for j in 0..4 {
                    let angle = 56 - i as i32 * 32 + (j as i32 >> 1) * 64;
                    $t.b(61 - i * 8 - j, 34 + i * 8 + j, angle, true);
                }
            }
        }
        for i in 0..2 {
            $t.h(i, 3 - i, false, r);
        }
        if n >= 3 {
            $t.b(6, 5, 32, true);
        }
        if n >= 4 {
            for i in 0..2 {
                for j in 0..2 {
                    $t.h(8 + 4 * i + j, 11 + 4 * i - j, i == 1, r);
                }
            }
        }
        if n >= 5 {
            for i in 0..4 {
                $t.b(29 - i, 18 + i, 48 + (i as i32 >> 1) * 64, true);
            }
        }
        if n == 6 {
            for i in 0..4 {
                for j in 0..4 {
                    $t.h(32 + 8 * i + j, 39 + 8 * i - j, i & 1 == 1, r);
                }
            }
        }
        if n >= 3 {
            for i in 0..4 {
                $t.h(i, 7 - i, false, r);
            }
        }
        if n >= 4 {
            for i in 0..2 {
                $t.b(13 - i, 10 + i, 32, true);
            }
        }
        if n >= 5 {
            for i in 0..2 {
                for j in 0..4 {
                    $t.h(16 + i * 8 + j, 23 + i * 8 - j, i == 1, r);
                }
            }
        }
        if n == 6 {
            for i in 0..8 {
                $t.b(59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
            }
        }
        if n >= 4 {
            for i in 0..8 {
                $t.h(i, 15 - i, false, r);
            }
        }
        if n >= 5 {
            for i in 0..4 {
                $t.b(27 - i, 20 + i, 32, true);
            }
        }
        if n == 6 {
            for i in 0..8 {
                $t.h(32 + i, 47 - i, false, r);
                $t.h(48 + i, 63 - i, true, r);
            }
        }
        if n >= 5 {
            for i in 0..16 {
                $t.h(i, 31 - i, false, r);
            }
        }
        if n == 6 {
            for i in 0..8 {
                $t.b(55 - i, 40 + i, 32, true);
            }
        }
        if n == 6 {
            for i in 0..32 {
                $t.h(i, 63 - i, false, r);
            }
        }
    }};
    // The inverse ADST8 process (section 7.13.2.7).
    (adst8 $t:ident, $r:expr) => {{
        let r = $r;
        adst_input_permutation(&mut $t.t, 3);
        for i in 0..4 {
            $t.b(2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
        }
        for i in 0..4 {
            $t.h(i, 4 + i, false, r);
        }
        for i in 0..2 {
            $t.b(4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
        }
        for i in 0..2 {
            for j in 0..2 {
                $t.h(4 * j + i, 2 + 4 * j + i, false, r);
            }
        }
        for i in 0..2 {
            $t.b(2 + 4 * i, 3 + 4 * i, 32, true);
        }
        adst_output_permutation(&mut $t.t, 3);
        for i in (1..8).step_by(2) {
            let v = $t.minus($t.get(i));
            $t.set(i, v);
        }
    }};
    // The inverse ADST16 process (section 7.13.2.8).
    (adst16 $t:ident, $r:expr) => {{
        let r = $r;
        adst_input_permutation(&mut $t.t, 4);
        for i in 0..8 {
            $t.b(2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
        }
        for i in 0..8 {
            $t.h(i, 8 + i, false, r);
        }
        for i in 0..2 {
            $t.b(8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
            $t.b(13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
        }
        for i in 0..4 {
            for j in 0..2 {
                $t.h(8 * j + i, 4 + 8 * j + i, false, r);
            }
        }
        for i in 0..2 {
            for j in 0..2 {
                $t.b(4 + 8 * j + 3 * i, 5 + 8 * j + i, 48 - 32 * i as i32, true);
            }
        }
        for i in 0..2 {
            for j in 0..4 {
                $t.h(4 * j + i, 2 + 4 * j + i, false, r);
            }
        }
        for i in 0..4 {
            $t.b(2 + 4 * i, 3 + 4 * i, 32, true);
        }
        adst_output_permutation(&mut $t.t, 4);
        for i in (1..16).step_by(2) {
            let v = $t.minus($t.get(i));
            $t.set(i, v);
        }
    }};
}
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
pub(crate) use butterflies;

impl Butterfly {
    fn get(&self, i: usize) -> i64 {
        self.t.get(i).copied().unwrap_or(0)
    }

    fn set(&mut self, i: usize, v: i64) {
        if let Some(t) = self.t.get_mut(i) {
            *t = v;
        }
    }

    fn minus(&self, v: i64) -> i64 {
        self.stored(-v)
    }

    /// `v` as `T` holds it. In a transform with a 16-bit range a value
    /// outside it saturates. Section 7.13.2 has no such value in a
    /// conforming stream and defines no output for another one; this gives
    /// every kernel the same.
    fn stored(&self, v: i64) -> i64 {
        if self.r == 16 {
            v.clamp(i64::from(i16::MIN), i64::from(i16::MAX))
        } else {
            v
        }
    }

    /// `B( a, b, angle, flip, r )`.
    fn b(&mut self, a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (self.get(a), self.get(b));
        let x = ta * cos128(angle) - tb * sin128(angle);
        let y = ta * sin128(angle) + tb * cos128(angle);
        let (x, y) = (round2(x, 12), round2(y, 12));
        require(x, self.r);
        require(y, self.r);
        let (x, y) = if flip { (y, x) } else { (x, y) };
        self.set(a, self.stored(x));
        self.set(b, self.stored(y));
    }

    /// `H( a, b, flip, r )`.
    fn h(&mut self, a: usize, b: usize, flip: bool, r: u32) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (self.get(a), self.get(b));
        let max = (1i64 << (r - 1)) - 1;
        let min = -(1i64 << (r - 1));
        self.set(a, (x + y).clamp(min, max));
        self.set(b, (x - y).clamp(min, max));
    }

    /// The inverse DCT process (section 7.13.2.3).
    fn dct(&mut self, n: u32, r: u32) {
        butterflies!(dct self, n, r)
    }

    /// The inverse ADST8 process (section 7.13.2.7).
    fn adst8(&mut self, r: u32) {
        butterflies!(adst8 self, r)
    }

    /// The inverse ADST16 process (section 7.13.2.8).
    fn adst16(&mut self, r: u32) {
        butterflies!(adst16 self, r)
    }

    /// The inverse ADST4 process (section 7.13.2.6).
    fn adst4(&mut self) {
        let t = |i| self.get(i);
        let (sinpi1, sinpi2, sinpi3, sinpi4) = (
            i64::from(SINPI_1_9),
            i64::from(SINPI_2_9),
            i64::from(SINPI_3_9),
            i64::from(SINPI_4_9),
        );
        let mut s = [
            sinpi1 * t(0),
            sinpi2 * t(0),
            sinpi3 * t(1),
            sinpi4 * t(2),
            sinpi1 * t(2),
            sinpi2 * t(3),
            sinpi4 * t(3),
        ];
        let a7 = t(0) - t(2);
        let b7 = a7 + t(3);
        require(a7, self.r + 1);
        require(b7, self.r);
        let first = s;
        s[0] += s[3];
        s[1] -= s[4];
        let middle = [s[0], s[1]];
        s[3] = s[2];
        s[2] = sinpi3 * b7;
        s[0] += s[5];
        s[1] -= s[6];
        let x = [s[0] + s[3], s[1] + s[3], s[2], s[0] + s[1] - s[3]];
        for v in first
            .iter()
            .chain(&middle)
            .chain(&s)
            .chain(&x)
            .chain(&[s[0] + s[1]])
        {
            require(*v, self.r + 12);
        }
        for (i, x) in x.into_iter().enumerate() {
            self.set(i, self.stored(round2(x, 12)));
        }
    }

    /// The inverse identity transform process (section 7.13.2.15).
    fn identity(&mut self, n: u32) {
        for i in 0..1usize << n {
            let t = self.get(i);
            self.set(
                i,
                match n {
                    2 => round2(t * 5793, 12),
                    3 => t * 2,
                    4 => round2(t * 11586, 12),
                    _ => t * 4,
                },
            );
        }
    }

    /// The inverse Walsh-Hadamard transform process (section 7.13.2.10).
    fn wht(&mut self, shift: u32) {
        let mut a = self.get(0) >> shift;
        let mut c = self.get(1) >> shift;
        let mut d = self.get(2) >> shift;
        let mut b = self.get(3) >> shift;
        a += c;
        d -= b;
        let e = (a - d) >> 1;
        b = e - b;
        c = e - c;
        a -= b;
        d += c;
        for (i, v) in [a, b, c, d].into_iter().enumerate() {
            self.set(i, v);
        }
    }

    /// The 1D transform `kind` of 2 to the `n` points, or the WHT when
    /// `lossless`, with the clamping range `r`.
    fn transform(&mut self, kind: Kind, n: u32, r: u32, lossless: Option<u32>) {
        self.r = r;
        if let Some(shift) = lossless {
            self.wht(shift);
            return;
        }
        match kind {
            Kind::Dct => self.dct(n, r),
            Kind::Adst => match n {
                2 => self.adst4(),
                3 => self.adst8(r),
                _ => self.adst16(r),
            },
            Kind::Identity => self.identity(n),
        }
    }
}

/// Inverse transforms the dequantized coefficients `dequant` of a
/// `tx_size` block of type `tx_type` and adds the result to the samples of
/// `plane` at `(x, y)` (the 2D inverse transform process, section 7.13.3,
/// and step 3 of the reconstruct process, section 7.12.3); `lossless`
/// selects the Walsh-Hadamard transform of `Lossless` blocks.
///
/// `dequant` holds `Dequant[ i ][ j ]` at `i * tw + j` for the first `th`
/// rows and `tw` columns, `tw` and `th` being the block's width and height
/// capped at 32. Each is clamped to the range the dequantization process
/// gives it, `-(1 << (7 + BitDepth))` to `(1 << (7 + BitDepth)) - 1`.
///
/// Returns `None`, writing nothing, when the block is not inside `plane`,
/// `dequant` holds fewer than `tw * th` values, `tx_type` has a 1D
/// transform the specification does not define at that size, or a lossless
/// block is not 4x4.
#[allow(clippy::too_many_arguments)]
pub fn inverse_transform_add<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    tx_size: TxSize,
    tx_type: TxType,
    lossless: bool,
    dequant: &[i32],
    bit_depth: BitDepth,
) -> Option<()> {
    let (log2w, log2h) = tx_size.log2();
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let (tw, th) = (w.min(32), h.min(32));
    let (col_kind, flip_ud, row_kind, flip_lr) = tx_type.parts();
    if !plane.holds(x, y, w, h)
        || dequant.len() < tw * th
        || !defined(row_kind, log2w)
        || !defined(col_kind, log2h)
        || (lossless && tx_size != TxSize::Tx4x4)
    {
        return None;
    }
    let bd = bit_depth.bits();
    let limit = 1i64 << (7 + bd);
    let row_shift = if lossless {
        0
    } else {
        u32::from(
            TRANSFORM_ROW_SHIFT
                .get(tx_size as usize)
                .copied()
                .unwrap_or(0),
        )
    };
    let col_shift = if lossless { 0 } else { 4 };
    let row_clamp_range = bd + 8;
    let col_clamp_range = (bd + 6).max(16);
    let col_min = -(1i64 << (col_clamp_range - 1));
    let col_max = (1i64 << (col_clamp_range - 1)) - 1;
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    let added = !lossless
        && Avx2::detect().is_some_and(|avx2| {
            let (at, log2, parts) = ((x, y), (log2w, log2h), tx_type.parts());
            let done =
                avx2.inverse_transform_add(plane, at, log2, parts, row_shift, dequant, bit_depth);
            done.is_some()
        });
    #[cfg(not(all(target_arch = "x86_64", not(feature = "scalar"))))]
    let added = false;
    // With `conformance` the scalar transforms run as well, to report the
    // values outside the ranges.
    if added && !cfg!(feature = "conformance") {
        return Some(());
    }
    let mut residual = [0i64; 64 * 64];
    let mut t = Butterfly { t: [0; 64], r: 0 };
    for i in 0..h {
        for j in 0..w {
            let v = if i < 32 && j < 32 {
                dequant
                    .get(i * tw + j)
                    .map_or(0, |&d| i64::from(d).clamp(-limit, limit - 1))
            } else {
                0
            };
            t.set(j, v);
        }
        if log2w.abs_diff(log2h) == 1 {
            for j in 0..w {
                t.set(j, round2(t.get(j) * 2896, 12));
            }
        }
        t.transform(row_kind, log2w, row_clamp_range, lossless.then_some(2));
        for j in 0..w {
            if let Some(r) = residual.get_mut(i * w + j) {
                *r = round2(t.get(j), row_shift).clamp(col_min, col_max);
            }
        }
    }
    for j in 0..w {
        for i in 0..h {
            t.set(i, residual.get(i * w + j).copied().unwrap_or(0));
        }
        t.transform(col_kind, log2h, col_clamp_range, lossless.then_some(0));
        for i in 0..h {
            if let Some(r) = residual.get_mut(i * w + j) {
                *r = round2(t.get(i), col_shift);
            }
        }
    }
    if added {
        return Some(());
    }
    for i in 0..h {
        let yy = if flip_ud { h - i - 1 } else { i };
        let row = plane.row_mut(x, y + yy, w);
        for j in 0..w {
            let xx = if flip_lr { w - j - 1 } else { j };
            let r = residual.get(i * w + j).copied().unwrap_or(0);
            if let Some(p) = row.get_mut(xx) {
                *p = P::clip(p.get() + r, bit_depth);
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
