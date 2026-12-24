//! What the encoder decides from the signal (`docs/design/opus-encoder.md`,
//! "Decisions"): so far the resolution in time and frequency, by an estimate
//! of the bits that each choice costs.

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
    let floors = [long, short].map(|s| {
        let energies = s.signal.energy.iter().take(channels).flatten();
        let loudest = energies.copied().fold(FLOOR, f32::max);
        (s, FLOOR.max(loudest - RANGE))
    });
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
