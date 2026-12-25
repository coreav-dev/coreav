//! The two frame rates `ffprobe` states for H.264 in MPEG-TS, found black
//! box on streams crafted with 700 clocks, and with 1,000 patterns of
//! timestamps (`docs/design/compat-cli.md`).

use super::super::mkv::best_rational;

const TIMESCALE: u64 = 90_000;

/// The largest term of a rate that is not one of [`standard`].
const MAX_TERM: u128 = 60_000;

/// Timestamps with a common step count from this many pictures on, when
/// fewer than [`MAX_STEPS`] of the steps fit in a second.
const STEPPED: usize = 17;
const MAX_STEPS: u64 = 500;

/// The frames a second of a clock that `ffprobe` takes no average from.
const TOO_FAST: u64 = 1000;

/// How far, as a variance in pictures, times may stray from those of a rate.
const MAX_VARIANCE: f64 = 0.01;

/// The rates that others are taken for: twelfths up to 30, whole numbers up
/// to 60, 80, 120, 240, and six of NTSC's.
fn standard() -> impl Iterator<Item = (u64, u64)> {
    (1..=360)
        .map(|n| (n, 12))
        .chain((31..=60).chain([80, 120, 240]).map(|n| (n, 1)))
        .chain([12, 15, 24, 30, 48, 60].map(|n| (n * 1000, 1001)))
}

#[allow(clippy::cast_precision_loss)]
fn real((num, den): (u64, u64)) -> f64 {
    num as f64 / den as f64
}

/// `avg_frame_rate`: the rate of frames of two ticks, `units / scale` seconds
/// each, or the standard rate within a hundredth of it. A frame counts both
/// as its exact duration and as that in whole 90 kHz ticks, rounded down.
/// `None` from [`TOO_FAST`] frames a second on.
pub(super) fn average(units: u32, scale: u32) -> Option<(u64, u64)> {
    let frame = 2 * u64::from(units);
    if u64::from(scale) >= TOO_FAST * frame {
        return None;
    }
    let ticks = (TIMESCALE * frame).checked_div(scale.into())?;
    let exact = real((scale.into(), frame));
    let whole = real((TIMESCALE, ticks));
    let error = |rate| {
        let rate = real(rate);
        (rate - exact).abs().min((rate - whole).abs())
    };
    let nearest = standard().min_by(|a, b| error(*a).total_cmp(&error(*b)))?;
    if error(nearest) < real(nearest) / 100.0 {
        return Some(nearest);
    }
    let (num, den) = best_rational(TIMESCALE.into(), ticks.into(), MAX_TERM)?;
    Some((num.try_into().ok()?, den.try_into().ok()?))
}

/// `r_frame_rate` where the times show none: the rate of the clock's ticks,
/// `units / scale` seconds each, and never more than that of the timestamps.
pub(super) fn clock(tick: Option<(u32, u32)>) -> (u64, u64) {
    tick.map(|(units, scale)| (scale.into(), units.into()))
        .filter(|(scale, units)| *scale < TIMESCALE * units)
        .unwrap_or((TIMESCALE, 1))
}

/// `r_frame_rate`: the common step of the times, or else the standard rate
/// that they stray least from. `None` where they show neither, or fewer than three pictures
/// have a time.
pub(super) fn shown(times: &[Option<i64>]) -> Option<(u64, u64)> {
    let mut known: Vec<i64> = times.iter().flatten().copied().collect();
    known.sort_unstable();
    known.dedup();
    let (first, rest) = known.split_first()?;
    let since: Vec<u64> = rest.iter().map(|time| time.abs_diff(*first)).collect();
    if since.len() < 2 {
        return None;
    }
    let step = since.iter().fold(0, |step, t| crate::compat::gcd(step, *t));
    if known.len() >= STEPPED && step.checked_mul(MAX_STEPS)? > TIMESCALE {
        return Some((TIMESCALE, step));
    }
    let shortest = known.windows(2).filter_map(|w| match w {
        [a, b] => Some(b.abs_diff(*a)),
        _ => None,
    });
    let shortest = real((shortest.min()?, TIMESCALE));
    let mut best: Option<(f64, (u64, u64))> = None;
    for rate in standard().filter(|rate| real(*rate) * shortest >= 0.5) {
        let variance = variance(&since, real(rate));
        if variance < MAX_VARIANCE && best.is_none_or(|(least, _)| variance < least - 1e-9) {
            best = Some((variance, rate));
        }
    }
    best.map(|(_, rate)| rate)
}

/// The variance of how far `times`, in ticks, lie from the nearest pictures
/// of `rate`, in pictures.
#[allow(clippy::cast_precision_loss)]
fn variance(times: &[u64], rate: f64) -> f64 {
    let (mut sum, mut squares) = (0.0, 0.0);
    for time in times {
        let pictures = real((*time, TIMESCALE)) * rate;
        let off = pictures - pictures.round();
        sum += off;
        squares += off * off;
    }
    let count = times.len() as f64;
    let mean = sum / count;
    squares / count - mean * mean
}
