//! The pitch pre-filter (RFC 6716 5.3.1): the period, gain and taps from the
//! signal's correlation with itself, and the inverse of the decoder's
//! post-filter. `docs/design/opus-encoder.md` ("Pitch pre-filter") explains
//! the choices.

use super::mdct::{self, OVERLAP};
use super::{HISTORY, MIN_PERIOD, PostFilter, TAPS, five};

/// The samples a frame's window covers.
pub(super) const WINDOW: usize = super::MAX_FRAME + OVERLAP;

/// The longest period of the bitstream.
const MAX_PERIOD: usize = 1022;

/// The step of the first search, in samples.
const COARSE: usize = 4;

/// The periods of the first search, in its steps.
const PERIODS: usize = MAX_PERIOD / COARSE + 1;

/// The correlation from which the filter is on.
const PERIODIC: f32 = 0.6;

/// The share of the best correlation that a fraction of the best period, and
/// a period near the last frame's, have to reach.
const FRACTION: f32 = 0.85;
const CONTINUED: f32 = 0.9;

/// The power of the correlation that eases the gain. The gain that leaves the
/// least energy would hold for a decoder that has the signal itself, but it
/// feeds back its own noise.
const EASE: i32 = 2;

/// A channel's samples: [`HISTORY`] before the frame's window, then it.
pub(super) type Signal = [f32; HISTORY + WINDOW];

/// The products of a window with itself and with the signal `period` samples
/// earlier.
#[derive(Clone, Copy, Debug, Default)]
struct Products {
    own: f32,
    cross: f32,
    earlier: f32,
}

impl Products {
    fn add(&mut self, now: &[f32], earlier: &[f32]) {
        for (&a, &b) in now.iter().zip(earlier) {
            self.own += a * a;
            self.cross += a * b;
            self.earlier += b * b;
        }
    }

    /// The normalized correlation; 0 for a signal without energy.
    fn correlation(self) -> f32 {
        let energy = self.own * self.earlier;
        if energy > 0.0 {
            self.cross / energy.sqrt()
        } else {
            0.0
        }
    }
}

/// The filter for the frame whose window ends `signals`, after `last`'s.
pub(super) fn choose(signals: &[&Signal], last: PostFilter) -> PostFilter {
    let coarse = coarse(signals);
    let near = |step: usize| {
        // A period between two steps of the first search is at most this far.
        let from = (COARSE * step).saturating_sub(COARSE - 1).max(MIN_PERIOD);
        let to = (COARSE * step + COARSE - 1).min(MAX_PERIOD);
        (from..=to)
            .map(|period| (correlation(signals, period), period))
            .fold((0.0, MIN_PERIOD), |best, found| {
                if found.0 > best.0 { found } else { best }
            })
    };
    // Four samples a step blur the peak of a period between two steps, so the
    // first search only proposes the fractions. Only a peak is a period: a
    // slow signal also resembles itself a few samples later.
    let peaks = || {
        coarse.windows(3).enumerate().filter_map(|(i, three)| {
            let &[before, here, after] = three else {
                return None;
            };
            (here > 0.0 && here >= before && here >= after).then_some((here, i + 1))
        })
    };
    let best = peaks().fold((0.0, 0), |a, b| if b.0 > a.0 { b } else { a });
    if best.1 == 0 {
        return PostFilter::default();
    }
    let longest = near(best.1);
    let fraction = peaks().find_map(|(found, step)| {
        let times = (longest.1 as f32 / (COARSE * step) as f32).round();
        let whole = (longest.1 as f32 - times * (COARSE * step) as f32).abs()
            <= times * COARSE as f32 / 2.0;
        if step >= best.1 || times < 2.0 || !whole || 2.0 * found < best.0 {
            return None;
        }
        Some(near(step)).filter(|fine| fine.0 >= FRACTION * longest.0)
    });
    let mut chosen = fraction.unwrap_or(longest);
    if last.gain > 0.0 {
        let continued = near((last.period + COARSE / 2) / COARSE);
        if continued.0 >= CONTINUED * chosen.0 {
            chosen = continued;
        }
    }
    if chosen.0 < PERIODIC {
        return PostFilter::default();
    }
    strength(signals, chosen.1)
}

/// The correlation at every fourth period, over the means of four samples.
fn coarse(signals: &[&Signal]) -> [f32; PERIODS] {
    const BEFORE: usize = HISTORY / COARSE;
    let mut slow = [[0f32; (HISTORY + WINDOW) / COARSE]; 2];
    for (slow, signal) in slow.iter_mut().zip(signals) {
        for (out, four) in slow.iter_mut().zip(signal.chunks_exact(COARSE)) {
            *out = four.iter().sum();
        }
    }
    core::array::from_fn(|step| {
        let mut products = Products::default();
        for slow in slow.iter().take(signals.len()) {
            products.add(
                slow.get(BEFORE..).unwrap_or(&[]),
                slow.get(BEFORE - step..).unwrap_or(&[]),
            );
        }
        products.correlation()
    })
}

fn correlation(signals: &[&Signal], period: usize) -> f32 {
    let mut products = Products::default();
    for signal in signals {
        products.add(
            signal.get(HISTORY..).unwrap_or(&[]),
            signal.get(HISTORY - period..).unwrap_or(&[]),
        );
    }
    products.correlation()
}

/// The gain and taps that leave the least energy at `period`, for a
/// correlation eased by [`EASE`].
fn strength(signals: &[&Signal], period: usize) -> PostFilter {
    let mut best = (0.0, PostFilter::default());
    for (tapset, &taps) in TAPS.iter().enumerate() {
        let mut products = Products::default();
        for signal in signals {
            let source = signal.get(HISTORY - period - 2..).unwrap_or(&[]);
            for (&x, five_) in signal.iter().skip(HISTORY).zip(source.windows(5)) {
                products.add(&[x], &[five(five_, taps)]);
            }
        }
        let cross = products.cross * products.correlation().max(0.0).powi(EASE);
        for step in 1..=8u8 {
            let gain = 0.093_75 * f32::from(step);
            let change = gain * (gain * products.earlier - 2.0 * cross);
            if change < best.0 {
                let filter = PostFilter {
                    period,
                    gain,
                    tapset,
                };
                best = (change, filter);
            }
        }
    }
    best.1
}

/// Filters a frame's window, the end of `signal`, into `out`, whose first
/// [`OVERLAP`] samples the last frame has filtered: `from` fades into `to`
/// over the samples after those, as in the decoder.
pub(super) fn apply(signal: &Signal, from: PostFilter, to: PostFilter, out: &mut [f32; WINDOW]) {
    let taps = |filter: PostFilter| {
        let period = filter.clamped().period;
        let taps = TAPS.get(filter.tapset).copied().unwrap_or_default();
        let source = signal
            .get(HISTORY + OVERLAP - period - 2..)
            .unwrap_or(&[])
            .windows(5);
        source.map(move |x| filter.gain * five(x, taps))
    };
    let fades = mdct::window().iter().map(|w| w * w);
    let fades = fades.chain(core::iter::repeat(1.0));
    let new = signal.iter().skip(HISTORY + OVERLAP);
    let echoes = taps(from).zip(taps(to)).zip(fades);
    for ((out, &x), ((old, new), fade)) in out.iter_mut().skip(OVERLAP).zip(new).zip(echoes) {
        *out = x - ((1.0 - fade) * old + fade * new);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MAX_FRAME, SHORT, comb};
    use super::*;

    fn filter(period: usize, step: u8, tapset: usize) -> PostFilter {
        PostFilter {
            period,
            gain: 0.093_75 * f32::from(step),
            tapset,
        }
    }

    /// The frames' windows of `x`, with the samples before them.
    fn windows(x: &[f32]) -> impl Iterator<Item = &Signal> {
        x.windows(HISTORY + WINDOW)
            .step_by(MAX_FRAME)
            .map(|w| w.try_into().unwrap())
    }

    /// Across changes of period, gain and taps, on and off.
    #[test]
    fn the_post_filter_undoes_the_pre_filter() {
        let mut state = 1u32;
        let mut x = vec![0f32; HISTORY];
        x.extend((0..12 * MAX_FRAME + OVERLAP).map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as f32 - 32768.0
        }));
        let filters = [
            filter(100, 4, 0),
            filter(101, 4, 1),
            filter(1022, 8, 2),
            PostFilter::default(),
            PostFilter::default(),
            filter(15, 8, 0),
            filter(16, 1, 2),
            filter(700, 6, 1),
        ];
        let mut out = [0f32; WINDOW];
        out[..OVERLAP].copy_from_slice(&x[HISTORY..HISTORY + OVERLAP]);
        let mut y = vec![0f32; x.len()];
        let mut from = PostFilter::default();
        for (f, (signal, &to)) in windows(&x).zip(&filters).enumerate() {
            apply(signal, from, to, &mut out);
            let start = HISTORY + f * MAX_FRAME;
            y[start..start + WINDOW].copy_from_slice(&out);
            out.copy_within(MAX_FRAME.., 0);
            let (window, late) = (mdct::window(), MAX_FRAME - SHORT);
            comb(&mut y, start, SHORT, from, from, window);
            comb(&mut y, start + SHORT, late, from, to, window);
            from = to;
        }
        let (start, end) = (HISTORY, HISTORY + filters.len() * MAX_FRAME);
        for (i, (a, b)) in x.iter().zip(&y).enumerate().take(end).skip(start) {
            assert!((a - b).abs() < 0.5, "sample {}: {a} {b}", i - start);
        }
    }

    #[test]
    fn the_period_is_the_shortest_and_stays() {
        let mut state = 7u32;
        let mut noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as f32 - 32768.0
        };
        let x: Vec<f32> = (0..HISTORY + 4 * MAX_FRAME).map(|_| noise()).collect();
        for signal in windows(&x) {
            assert_eq!(choose(&[signal], PostFilter::default()).gain, 0.0);
        }
        for period in [40, 109, 218, 333, 800] {
            let one: Vec<f32> = (0..period).map(|_| noise()).collect();
            let x: Vec<f32> = (0..HISTORY + 4 * MAX_FRAME)
                .map(|i| one[i % period] + 0.1 * noise())
                .collect();
            let mut last = PostFilter::default();
            for signal in windows(&x) {
                last = choose(&[signal, signal], last);
                assert_eq!(last.period, period);
                assert!(last.gain > 0.5);
            }
        }
    }
}
