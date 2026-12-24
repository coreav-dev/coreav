//! Band energies (RFC 6716 4.3.2): the coarse energy, predicted in time and
//! in frequency with a Laplace-like residual, then its fine refinement and
//! the bits left over at the end of the frame.
//!
//! Energies are base-2 logarithms of the band's amplitude relative to the
//! band's mean ([`t::ENERGY_MEANS`]), in `f32`. The arithmetic that
//! decides which symbols are coded (the budget tests, the Laplace model)
//! is integer and the reference's; the energies themselves only shape the
//! output. An encoder takes the value nearest its target at each step
//! (5.3.3) and reconstructs it by the decoder's own lines.

use super::{BANDS, Bands, at};
use crate::coder::{Coder, Symbol};
use crate::math::nearest;
use crate::tables::celt as t;

/// The most fine-energy bits a band takes (4.3.2.2).
pub(super) const MAX_FINE: i32 = 8;

/// Every band's energy, per channel.
type Energies = [[f32; BANDS]];

/// The least energy of the last frame that the prediction uses.
pub(super) const FLOOR: f32 = -9.0;

/// Codes the coarse energy of `bands`, `target` for an encoder, into
/// `energy`, which holds the previous frame's (4.3.2.1).
pub(super) fn code_coarse<C: Coder>(
    coder: &mut C,
    bands: Bands,
    lm: usize,
    intra: bool,
    target: &Energies,
    energy: &mut Energies,
) {
    let model = t::ENERGY_MODEL
        .get(lm)
        .and_then(|m| m.get(usize::from(intra)))
        .map_or(&[][..], |m| &m[..]);
    let (alpha, beta) = if intra {
        (0.0, 4915.0 / 32768.0)
    } else {
        (
            f32::from(at(&t::ENERGY_PREDICTION_Q15, lm)) / 32768.0,
            f32::from(at(&t::ENERGY_BETA_Q15, lm)) / 32768.0,
        )
    };
    let budget = i64::from(coder.storage_bits());
    // The prediction from the lower bands, per channel.
    let mut below = [0f32; 2];
    for band in bands.range() {
        for ((channel, target), below) in energy.iter_mut().zip(target).zip(&mut below) {
            let predicted = alpha * at(channel, band).max(FLOOR) + *below;
            let want = if C::ENCODES {
                nearest(at(target, band) - predicted)
            } else {
                0
            };
            let left = budget - i64::from(coder.tell());
            let q = if left >= 15 {
                let k = 2 * band.min(20);
                laplace(
                    coder,
                    want,
                    u32::from(at(model, k)) << 7,
                    u32::from(at(model, k + 1)) << 6,
                )
            } else if left >= 2 {
                // 0, -1, 1 (4.3.2.1).
                let sign = want.signum();
                let folded = (2 * sign.abs() - i32::from(sign < 0)) as usize;
                let s = coder.code_icdf(folded, &t::SMALL_ENERGY_ICDF, 2) as i32;
                (s >> 1) ^ -(s & 1)
            } else if left >= 1 {
                -i32::from(coder.code_bit(want < 0, 1))
            } else {
                -1
            } as f32;
            if let Some(e) = channel.get_mut(band) {
                *e = predicted + q;
            }
            *below += q - beta * q;
        }
    }
}

/// A walk over the magnitudes of a Laplace-distributed integer, from 1 up:
/// each has a probability, out of 32768, for its negative and as much for
/// its positive value, which falls from one to the next but not below 1
/// (4.3.2.1).
#[derive(Clone, Copy)]
struct Laplace {
    decay: u32,
    magnitude: i32,
    /// Where the magnitude starts, its negative value first.
    low: u32,
    /// The probability of each of its two values.
    width: u32,
}

impl Laplace {
    /// At the magnitude 1, for a probability `fs0` of 0.
    fn new(fs0: u32, decay: u32) -> Self {
        let rest = 32768u32.saturating_sub(32 + fs0) * 16384u32.saturating_sub(decay);
        Self {
            decay,
            magnitude: 1,
            low: fs0,
            width: (rest >> 15) + 1,
        }
    }

    /// Whether every magnitude from here on has the least probability.
    fn flat(&self) -> bool {
        self.width <= 1
    }

    fn next(&mut self) {
        let both = 2 * self.width;
        self.low += both;
        self.width = (((both - 2) * self.decay) >> 15) + 1;
        self.magnitude += 1;
    }

    /// `steps` magnitudes on, once they are flat.
    fn skip(&mut self, steps: u32) {
        self.magnitude += steps as i32;
        self.low += 2 * steps;
    }

    fn symbol(self, negative: bool) -> Symbol {
        let (value, low) = if negative {
            (-self.magnitude, self.low)
        } else {
            (self.magnitude, self.low + self.width)
        };
        Symbol {
            value,
            low,
            high: (low + self.width).min(32768),
        }
    }
}

/// A Laplace-distributed integer with probability `fs0` of 0, out of
/// 32768, and decay `decay`, out of 16384 (4.3.2.1).
fn laplace<C: Coder>(coder: &mut C, value: i32, fs0: u32, decay: u32) -> i32 {
    let zero = Symbol {
        value: 0,
        low: 0,
        high: fs0,
    };
    let find = |fm: u32| {
        if fm < fs0 {
            return zero;
        }
        let mut walk = Laplace::new(fs0, decay);
        while !walk.flat() && fm >= walk.low + 2 * walk.width {
            walk.next();
        }
        if walk.flat() {
            walk.skip((fm - walk.low) >> 1);
        }
        walk.symbol(fm < walk.low + walk.width)
    };
    let place = |value: i32| {
        if value == 0 {
            return zero;
        }
        let negative = value < 0;
        let magnitude = value.unsigned_abs().min(32768) as i32;
        let mut walk = Laplace::new(fs0, decay);
        while !walk.flat() && walk.magnitude < magnitude {
            walk.next();
        }
        // The flat magnitudes end with the range.
        let room = 32767u32.saturating_sub(walk.low + u32::from(!negative)) / 2;
        walk.skip(((magnitude - walk.magnitude) as u32).min(room));
        walk.symbol(negative)
    };
    coder.code_symbol(value, 32768, find, place)
}

/// Codes the fine energy, `fine[band]` bits per channel (4.3.2.2).
pub(super) fn code_fine<C: Coder>(
    coder: &mut C,
    bands: Bands,
    fine: &[i32; BANDS],
    target: &Energies,
    energy: &mut Energies,
) {
    for band in bands.range() {
        let bits = at(fine, band);
        if bits <= 0 {
            continue;
        }
        let steps = 1u32 << bits;
        let step = 1.0 / steps as f32;
        for (channel, target) in energy.iter_mut().zip(target) {
            let want = if C::ENCODES {
                let above = at(target, band) - at(channel, band) + 0.5;
                ((above * steps as f32) as u32).min(steps - 1)
            } else {
                0
            };
            let q = coder.code_bits(want, bits as u32) as f32;
            if let Some(e) = channel.get_mut(band) {
                *e += (q + 0.5) * step - 0.5;
            }
        }
    }
}

/// Spends `left` bits that the frame has not used on one more bit of fine
/// energy per band and channel, the bands of priority 0 first (4.3.2.2).
pub(super) fn code_final<C: Coder>(
    coder: &mut C,
    bands: Bands,
    fine: &[i32; BANDS],
    priority: &[bool; BANDS],
    mut left: i32,
    target: &Energies,
    energy: &mut Energies,
) {
    let channels = energy.len() as i32;
    for pass in [false, true] {
        for band in bands.range() {
            if left < channels {
                break;
            }
            let bits = at(fine, band);
            if bits >= MAX_FINE || at(priority, band) != pass {
                continue;
            }
            let step = 1.0 / (2u32 << bits) as f32;
            for (channel, target) in energy.iter_mut().zip(target) {
                let want = C::ENCODES && at(target, band) >= at(channel, band);
                let q = coder.code_bits(u32::from(want), 1) as f32;
                if let Some(e) = channel.get_mut(band) {
                    *e += (q - 0.5) * step;
                }
                left -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range::RangeDecoder;
    use crate::range_encoder::RangeEncoder;

    #[test]
    fn every_laplace_value_is_decoded() {
        for model in t::ENERGY_MODEL.iter().flatten() {
            for pair in model.chunks_exact(2) {
                let (fs0, decay) = (u32::from(pair[0]) << 7, u32::from(pair[1]) << 6);
                for want in (-300..=300).chain([-40_000, 40_000, i32::MIN, i32::MAX]) {
                    let mut coder = RangeEncoder::new(8);
                    let coded = laplace(&mut coder, want, fs0, decay);
                    if want.unsigned_abs() < 8 {
                        assert_eq!(coded, want);
                    }
                    assert_eq!(coded.signum(), want.signum());
                    assert!(coder.tell() <= 1 + 15, "{want}: {} bits", coder.tell());
                    let range = coder.range();
                    let mut frame = Vec::new();
                    coder.finish(&mut frame).unwrap();
                    let mut decoder = RangeDecoder::new(&frame);
                    assert_eq!(laplace(&mut decoder, 0, fs0, decay), coded);
                    assert_eq!(decoder.range(), range, "{want} of {fs0} and {decay}");
                }
            }
        }
    }
}
