//! The bitstream of a CELT frame (RFC 6716 4.3, Table 56): the symbols in
//! their order, each with the budget test that says whether it is coded. The
//! decoder and the encoder both run [`code`].

use super::alloc::{self, Allocation, Choices};
use super::bands::{self, Folding};
use super::{BANDS, Frame, PostFilter, at, energy, set, width};
use crate::coder::Coder;
use crate::tables::celt as t;

/// What an encoder decides about a frame; a decoder ignores it. A decision
/// that the frame has no room to code is taken as the decoder takes it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Decisions {
    pub(super) silence: bool,
    /// The post-filter (4.3.7.1), off at a gain of 0.
    pub(super) filter: PostFilter,
    /// Short transforms instead of a long one (4.3.1).
    pub(super) transient: bool,
    /// Energies without the prediction from the last frame (4.3.2.1).
    pub(super) intra: bool,
    /// The time-frequency change of each band, and which pair of changes
    /// the two values stand for (4.3.4.5).
    pub(super) tf_change: [bool; BANDS],
    pub(super) tf_select: bool,
    /// The spreading (4.3.4.3), 0 to 3.
    pub(super) spread: usize,
    /// How many times each band is boosted (4.3.3).
    pub(super) boosts: [u8; BANDS],
    /// The allocation trim (4.3.3), 0 to 10.
    pub(super) trim: usize,
    pub(super) allocation: Choices,
    /// Noise in a transient's empty blocks (4.3.5).
    pub(super) anti_collapse: bool,
}

/// What an encoder measures of a frame, per channel and band; a decoder
/// ignores it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Signal {
    /// The energies to code, as [`energy`] counts them.
    pub(super) energy: [[f32; BANDS]; 2],
    /// The bands' amplitudes, above 0.
    pub(super) amplitude: [[f32; BANDS]; 2],
}

/// What a frame's symbols say besides its energies and shapes.
pub(super) struct Coded {
    pub(super) silence: bool,
    pub(super) filter: PostFilter,
    pub(super) transient: bool,
    pub(super) anti_collapse: bool,
    /// The blocks with pulses, by band and channel.
    pub(super) masks: [[u8; 2]; BANDS],
    pub(super) allocation: Allocation,
}

/// Codes a frame. `energy` holds the last frame's energies and takes this
/// one's, both rows also for a mono frame. `rows` are the coded channels'
/// normalized coefficients, which a decoder writes and an encoder gives.
#[allow(clippy::too_many_arguments)]
pub(super) fn code<C: Coder>(
    coder: &mut C,
    frame: Frame,
    decisions: &Decisions,
    signal: &Signal,
    energy: &mut [[f32; BANDS]; 2],
    rows: &mut [&mut [f32]],
    seed: &mut u32,
    folding: &mut Folding,
) -> Coded {
    let Frame { lm, stereo, bands } = frame;
    let coded = if stereo { 2 } else { 1 };
    if !stereo {
        // A mono frame predicts from the louder channel.
        let [e0, e1] = &mut *energy;
        for (a, &b) in e0.iter_mut().zip(e1.iter()) {
            *a = a.max(b);
        }
    }

    // The header (4.3.1, 4.3.7.1).
    let total = coder.storage_bits() as i32;
    let mut tell = coder.tell() as i32;
    let silence = if tell >= total {
        true
    } else {
        tell == 1 && coder.code_bit(decisions.silence, 15)
    };
    if silence {
        // As if every bit had been used.
        coder.skip_to_end();
        tell = total;
    }
    let mut filter = PostFilter::default();
    if bands.start == 0 && tell + 16 <= total {
        let wanted = decisions.filter;
        if coder.code_bit(wanted.gain > 0.0, 1) {
            // The period plus 1 is from 16 to 1023: its octave above 16, and
            // the rest.
            let from = wanted.period as u32 + 1;
            let octave = coder.code_uint((from | 16).ilog2() - 4, 6);
            let fine = coder.code_bits(from.saturating_sub(16 << octave), 4 + octave);
            filter.period = ((16u32 << octave) + fine - 1) as usize;
            let gain = coder.code_bits((wanted.gain / 0.093_75 - 0.5).max(0.0) as u32, 3);
            if coder.tell() as i32 + 2 <= total {
                filter.tapset = coder.code_icdf(wanted.tapset, &t::TAPSET_ICDF, 2);
            }
            filter.gain = 0.093_75 * (gain + 1) as f32;
        }
        tell = coder.tell() as i32;
    }
    // `tell` is not refreshed where the reference does not refresh it.
    let mut transient = false;
    if lm > 0 && tell + 3 <= total {
        transient = coder.code_bit(decisions.transient, 3);
        tell = coder.tell() as i32;
    }
    let intra = tell + 3 <= total && coder.code_bit(decisions.intra, 3);

    let target = &signal.energy;
    energy::code_coarse(
        coder,
        bands,
        lm,
        intra,
        target,
        energy.get_mut(..coded).unwrap_or(&mut []),
    );
    let tf = time_frequency(coder, frame, transient, decisions);
    let spread = if coder.tell() as i32 + 4 <= total {
        coder.code_icdf(decisions.spread, &t::SPREAD_ICDF, 5)
    } else {
        2
    };

    // Boosts of single bands (4.3.3), then the trim.
    let caps = alloc::caps(lm, coded);
    let mut boost = [0; BANDS];
    let mut budget = total << 3;
    let mut tell = coder.tell_frac() as i32;
    let mut first_logp = 6;
    for band in bands.range() {
        let w = ((coded * width(band)) << lm) as i32;
        let quanta = (w << 3).min((6 << 3).max(w));
        let mut logp = first_logp;
        let mut b = 0;
        let mut wanted = at(&decisions.boosts, band);
        while tell + (logp << 3) < budget && b < at(&caps, band) {
            let more = coder.code_bit(wanted > 0, logp as u32);
            tell = coder.tell_frac() as i32;
            if !more {
                break;
            }
            wanted = wanted.saturating_sub(1);
            b += quanta;
            budget -= quanta;
            logp = 1;
        }
        set(&mut boost, band, b);
        if b > 0 {
            first_logp = (first_logp - 1).max(2);
        }
    }
    let trim = if tell + (6 << 3) <= budget {
        coder.code_icdf(decisions.trim, &t::TRIM_ICDF, 7) as i32
    } else {
        5
    };

    let mut bits = (total << 3) - coder.tell_frac() as i32 - 1;
    let anti_collapse_reserve = if transient && lm >= 2 && bits >= ((lm as i32) + 2) << 3 {
        8
    } else {
        0
    };
    bits -= anti_collapse_reserve;
    let allocation = alloc::allocate(
        coder,
        decisions.allocation,
        bands,
        &boost,
        &caps,
        trim,
        bits,
        coded,
        lm,
    );
    energy::code_fine(
        coder,
        bands,
        &allocation.fine,
        target,
        energy.get_mut(..coded).unwrap_or(&mut []),
    );

    // The bands' shapes, then what is left for the energy.
    let shape = bands::Frame {
        bands,
        lm,
        transient,
        spread,
        allocation: &allocation,
        tf: &tf,
        total: (total << 3) - anti_collapse_reserve,
        amplitude: &signal.amplitude,
    };
    let masks = bands::code(coder, &shape, seed, rows, folding);
    let anti_collapse =
        anti_collapse_reserve > 0 && coder.code_bits(u32::from(decisions.anti_collapse), 1) == 1;
    let left = total - coder.tell() as i32;
    energy::code_final(
        coder,
        bands,
        &allocation.fine,
        &allocation.priority,
        left,
        target,
        energy.get_mut(..coded).unwrap_or(&mut []),
    );
    if silence {
        for e in energy.iter_mut().take(coded) {
            e.fill(-28.0);
        }
    }
    if !stereo {
        let [e0, e1] = energy;
        e1.copy_from_slice(e0);
    }
    Coded {
        silence,
        filter,
        transient,
        anti_collapse,
        masks,
        allocation,
    }
}

/// The time-frequency resolution change of each band (4.3.4.5).
fn time_frequency<C: Coder>(
    coder: &mut C,
    frame: Frame,
    transient: bool,
    decisions: &Decisions,
) -> [i32; BANDS] {
    let Frame { lm, bands, .. } = frame;
    let mut budget = coder.storage_bits();
    let mut tell = coder.tell();
    let mut logp = if transient { 2 } else { 4 };
    let reserve = lm > 0 && tell + logp < budget;
    budget -= u32::from(reserve);
    let mut flags = [0usize; BANDS];
    let mut changed = 0;
    let mut current = 0;
    for band in bands.range() {
        if tell + logp <= budget {
            let want = usize::from(at(&decisions.tf_change, band));
            current ^= usize::from(coder.code_bit(want != current, logp));
            tell = coder.tell();
            changed |= current;
        }
        set(&mut flags, band, current);
        logp = if transient { 4 } else { 5 };
    }
    let row = t::TF_SELECT.get(lm).map_or(&[][..], |r| &r[..]);
    let base = 4 * usize::from(transient);
    let mut select = 0;
    if reserve && at(row, base + changed) != at(row, base + 2 + changed) {
        select = usize::from(coder.code_bit(decisions.tf_select, 1));
    }
    let mut tf = [0; BANDS];
    for band in bands.range() {
        set(
            &mut tf,
            band,
            i32::from(at(row, base + 2 * select + at(&flags, band))),
        );
    }
    tf
}
