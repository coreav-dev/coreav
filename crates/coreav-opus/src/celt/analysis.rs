//! What the encoder decides from the signal (`docs/design/opus-encoder.md`,
//! "Decisions"): the resolution in time and frequency, by an estimate of the
//! bits that each choice costs, the spreading, the trim and the boosts.

use super::bands::change_resolution;
use super::energy::FLOOR;
use super::frame::Signal;
use super::pvq::MAX_BAND;
use super::{BANDS, MAX_FRAME, at, edge, set};
use crate::math::log2;
use crate::tables::celt as t;

/// log2 of the frame's size in 2.5 ms units.
const LM: usize = 3;

/// The share of the estimate that counts against the bits of the symbols.
/// The estimate holds for finely coded coefficients.
const WEIGHT: f32 = 0.5;

/// How many bits a coefficient short transforms have to save.
const MARGIN: f32 = 0.1;

/// How far below the frame's loudest band one still counts, in the
/// bitstream's units of 6 dB. The noise of 16-bit input has a shape too, and
/// would otherwise decide for the sound far above it.
const RANGE: f32 = 10.0;

/// The tonality up to which spreading is 3, and from which it is 1.
const TONAL: [f32; 2] = [0.05, 0.25];

/// How far the trim moves for energies that fall by 6 dB a band, and for
/// fully correlated channels.
const TILT: f32 = 4.0;
const CORRELATION: f32 = 2.0;

/// The coefficients of a frame at one resolution, and what they measure.
#[derive(Clone, Debug)]
pub(super) struct Spectrum {
    /// Per channel, each band at unit norm; those of short transforms
    /// interleaved.
    pub(super) rows: [[f32; MAX_FRAME]; 2],
    pub(super) signal: Signal,
}

impl Default for Spectrum {
    fn default() -> Self {
        Self {
            rows: [[0.0; MAX_FRAME]; 2],
            signal: Signal {
                energy: [[FLOOR; BANDS]; 2],
                amplitude: [[1.0; BANDS]; 2],
            },
        }
    }
}

impl Spectrum {
    /// The energy above which a band counts.
    fn floor(&self, channels: usize) -> f32 {
        let energies = self.signal.energy.iter().take(channels).flatten();
        FLOOR.max(energies.copied().fold(FLOOR, f32::max) - RANGE)
    }

    /// The bands that count, by channel: each band's number, energy and
    /// shape.
    fn heard(&self, channels: usize) -> impl Iterator<Item = (usize, f32, &[f32])> {
        let floor = self.floor(channels);
        let rows = self.rows.iter().zip(&self.signal.energy).take(channels);
        rows.flat_map(move |(row, energy)| {
            energy.iter().enumerate().filter_map(move |(band, &e)| {
                let x = row.get(edge(band) << LM..edge(band + 1) << LM)?;
                (e > floor).then_some((band, e, x))
            })
        })
    }
}

/// How a frame is resolved in time and frequency.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Resolution {
    pub(super) transient: bool,
    pub(super) tf_change: [bool; BANDS],
    pub(super) tf_select: bool,
}

/// The cheaper of the long transform and the short ones, each with its best
/// time-frequency changes.
pub(super) fn resolution(long: &Spectrum, short: &Spectrum, channels: usize) -> Resolution {
    let floors = [long, short].map(|s| (s, s.floor(channels)));
    let heard = |c: usize, band: usize| {
        floors.iter().all(|(s, floor)| {
            s.signal
                .energy
                .get(c)
                .is_some_and(|row| at(row, band) > *floor)
        })
    };
    let (long_bits, long) = changes(long, channels, false, heard);
    let (short_bits, short) = changes(short, channels, true, heard);
    let coefficients = (channels * edge(BANDS)) << LM;
    if short_bits + WEIGHT * MARGIN * (coefficients as f32) < long_bits {
        short
    } else {
        long
    }
}

/// The time-frequency changes of the least cost, and that cost in bits: for
/// each meaning of the changes, the best path through the bands by the
/// Viterbi algorithm (5.3.6).
fn changes(
    spectrum: &Spectrum,
    channels: usize,
    transient: bool,
    heard: impl Fn(usize, usize) -> bool,
) -> (f32, Resolution) {
    let base = 4 * usize::from(transient);
    let levels: [i32; 4] = core::array::from_fn(|i| {
        i32::from(t::TF_SELECT.get(LM).map_or(0, |row| at(row, base + i)))
    });
    let mut bits = [[0f32; 4]; BANDS];
    for (band, bits) in bits.iter_mut().enumerate() {
        for (c, row) in spectrum.rows.iter().enumerate().take(channels) {
            let x = row.get(edge(band) << LM..edge(band + 1) << LM);
            if let (Some(x), true) = (x, heard(c, band)) {
                for (bits, &level) in bits.iter_mut().zip(&levels) {
                    *bits += WEIGHT * shape_bits(x, level, transient);
                }
            }
        }
    }
    let mut best = (f32::INFINITY, Resolution::default());
    for select in 0..2 {
        // The least cost of a path that ends in each choice, and the choice
        // before it.
        let mut costs = [0.0, f32::INFINITY];
        let mut before = [[0usize; 2]; BANDS];
        for (band, bits) in bits.iter().enumerate() {
            // The probability of a change is 2^-change (4.3.4.5).
            let change = match (band, transient) {
                (0, true) => 2.0,
                (0, false) | (_, true) => 4.0,
                (_, false) => 5.0,
            };
            let keep = -log2(1.0 - crate::math::exp2(-change));
            let mut next = [0.0; 2];
            for (choice, next) in next.iter_mut().enumerate() {
                let stay = at(&costs, choice) + keep;
                let turn = at(&costs, 1 - choice) + change;
                if let Some(before) = before.get_mut(band) {
                    set(
                        before,
                        choice,
                        if turn < stay { 1 - choice } else { choice },
                    );
                }
                *next = stay.min(turn) + at(bits, 2 * select + choice);
            }
            costs = next;
        }
        let mut choice = usize::from(at(&costs, 1) < at(&costs, 0));
        let cost = at(&costs, choice);
        if cost < best.0 {
            let mut tf_change = [false; BANDS];
            for (change, before) in tf_change.iter_mut().zip(&before).rev() {
                *change = choice == 1;
                choice = at(before, choice);
            }
            best = (
                cost,
                Resolution {
                    transient,
                    tf_change,
                    tf_select: select == 1,
                },
            );
        }
    }
    best
}

/// The bits that a band's shape `x` saves against an evenly spread one, as a
/// number below 0, after a time-frequency change: `N log2` of the L1 norms'
/// ratio.
fn shape_bits(x: &[f32], level: i32, transient: bool) -> f32 {
    let mut buffer = [0f32; MAX_BAND];
    let Some(y) = buffer.get_mut(..x.len()) else {
        return 0.0;
    };
    y.copy_from_slice(x);
    change_resolution(y, level, if transient { 1 << LM } else { 1 });
    let n = x.len() as f32;
    let sum: f32 = y.iter().map(|v| v.abs()).sum();
    n * log2(sum / n.sqrt())
}

/// The spreading (5.3.7): the less, the more tonal the frame. Of a band's
/// coefficients, scaled to a mean square of 1, a quarter is below 0.319 if
/// they are normally distributed, and more if a few hold most of the energy.
/// The tonality is the share above that quarter.
pub(super) fn spreading(spectrum: &Spectrum, channels: usize) -> usize {
    let (mut small, mut all) = (0, 0);
    for (_, _, x) in spectrum.heard(channels) {
        if x.len() > 8 {
            let edge = 0.319 / (x.len() as f32).sqrt();
            small += x.iter().filter(|v| v.abs() < edge).count();
            all += x.len();
        }
    }
    if all == 0 {
        return 2;
    }
    let tonality = small as f32 / all as f32 - 0.25;
    match TONAL {
        [low, _] if tonality <= low => 3,
        [_, high] if tonality >= high => 1,
        _ => 2,
    }
}

/// The allocation trim (5.3.4.2): more bits for low bands where the energies
/// fall with frequency, fewer where the channels agree at low frequencies.
pub(super) fn trim(spectrum: &Spectrum, channels: usize) -> usize {
    let (mut n, mut x, mut y, mut xx, mut xy) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (band, energy, _) in spectrum.heard(channels) {
        let band = band as f32;
        n += 1.0;
        x += band;
        y += energy;
        xx += band * band;
        xy += band * energy;
    }
    let spread = n * xx - x * x;
    let slope = if spread > 0.0 {
        (n * xy - x * y) / spread
    } else {
        0.0
    };
    let [left, right] = &spectrum.rows;
    let agreement = if channels == 2 {
        let low = left.iter().zip(right).take(edge(8) << LM);
        low.map(|(l, r)| l * r).sum::<f32>().max(0.0) / 8.0
    } else {
        0.0
    };
    let trim = 5.0 - (TILT * slope).clamp(-2.0, 2.0) - (CORRELATION * agreement).min(4.0);
    trim.round().clamp(0.0, 10.0) as usize
}

/// Whether the channels are coded apart (5.3.5): by the L1 norms of the first
/// 13 bands as left and right, and as mid and side with 13 more degrees of
/// freedom.
pub(super) fn dual_stereo(spectrum: &Spectrum) -> bool {
    let bins = edge(13) << LM;
    let [left, right] = &spectrum.rows;
    let (mut apart, mut coupled) = (0.0, 0.0);
    for (l, r) in left.iter().zip(right).take(bins) {
        apart += l.abs() + r.abs();
        coupled += ((l + r).abs() + (l - r).abs()) * core::f32::consts::FRAC_1_SQRT_2;
    }
    coupled / (bins + 13) as f32 >= apart / bins as f32
}

/// How sparse the frame is: the bits a coefficient that its shapes save, by
/// the estimate, against evenly spread ones.
pub(super) fn demand(spectrum: &Spectrum, channels: usize) -> f32 {
    let (mut saved, mut all) = (0.0, 0);
    for (_, _, x) in spectrum.heard(channels) {
        saved -= shape_bits(x, 0, false);
        all += x.len();
    }
    saved / all.max(1) as f32
}

/// How many times each band is boosted (5.3.4.1): where it is louder than
/// its neighbours, in either channel.
pub(super) fn boosts(spectrum: &Spectrum, channels: usize) -> [u8; BANDS] {
    let mut boosts = [0; BANDS];
    let floor = spectrum.floor(channels);
    for energy in spectrum.signal.energy.iter().take(channels) {
        for (band, three) in energy.windows(3).enumerate() {
            if let &[below, e, above] = three {
                let rise = 2.0 * e - below.max(floor) - above.max(floor);
                let wanted = u8::from(rise > 2.0) + u8::from(rise > 4.0);
                if let (Some(boost), true) = (boosts.get_mut(band + 1), e > floor) {
                    *boost = wanted.max(*boost);
                }
            }
        }
    }
    boosts
}
