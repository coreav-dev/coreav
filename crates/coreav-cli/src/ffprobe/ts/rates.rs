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

/// The least part of a picture that the mean step of the times may be.
const MIN_STEP: f64 = 0.8;

/// Half a second, in ticks.
const JUMP: i64 = 45_000;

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

/// Whether a clock gives [`TOO_FAST`] frames, of two ticks each, a second.
pub(super) fn too_fast((units, scale): (u32, u32)) -> bool {
    u64::from(scale) >= TOO_FAST * 2 * u64::from(units)
}

#[allow(clippy::cast_precision_loss)]
fn real((num, den): (u64, u64)) -> f64 {
    num as f64 / den as f64
}

/// The pictures `ffprobe` averages: those from the third on that last five
/// seconds together, by their durations in whole 90 kHz ticks and by how many
/// ticks of their clock, one a field, they are shown. A picture whose clock is
/// missing or gives [`TOO_FAST`] frames a second is not one of them, but counts
/// among the first two.
#[derive(Default)]
pub(super) struct Span {
    seen: u64,
    fields: u64,
    ticks: u64,
    /// The fields of the last picture, when it is averaged.
    last: Option<u32>,
    over: bool,
    /// The clock of the last picture, the one after the five seconds
    /// included: `units / scale` seconds a tick.
    clock: Option<(u32, u32)>,
}

impl Span {
    /// No picture to average.
    pub(super) fn is_short(&self) -> bool {
        self.fields == 0
    }

    /// The five seconds, and the picture after them, were read.
    pub(super) fn is_over(&self) -> bool {
        self.over
    }

    /// The next picture, shown for `fields` ticks of `clock`, or `ticks` of
    /// 90 kHz.
    pub(super) fn note(&mut self, clock: Option<(u32, u32)>, fields: u32, ticks: Option<i64>) {
        if self.over {
            return;
        }
        self.seen += 1;
        self.last = None;
        self.clock = clock.filter(|clock| !too_fast(*clock));
        self.over = self.ticks >= 5 * TIMESCALE;
        let (Some(_), Some(ticks)) = (self.clock, ticks) else {
            return;
        };
        if !self.over && self.seen > 2 {
            self.last = Some(fields);
            self.fields += u64::from(fields);
            self.ticks += ticks.unsigned_abs();
        }
    }

    /// The stream ended: its last picture counts as two fields, unless the five
    /// seconds were over before it.
    pub(super) fn end(&mut self) {
        if let Some(fields) = self.last.take() {
            self.fields = self.fields + 2 - u64::from(fields);
        }
    }

    /// `avg_frame_rate`: the standard rate within a hundredth of the
    /// pictures' or of the last clock's, whose frames are of two ticks, or
    /// else the pictures'.
    pub(super) fn average(&self) -> Option<(u64, u64)> {
        if self.is_short() {
            return None;
        }
        let shown = TIMESCALE * self.fields;
        let clock = self.clock.map_or(f64::INFINITY, |(units, scale)| {
            real((scale.into(), 2 * u64::from(units)))
        });
        let mean = real((shown, 2 * self.ticks));
        let error = |rate| {
            let rate = real(rate);
            (rate - clock).abs().min((rate - mean).abs()) / rate
        };
        let nearest = standard().min_by(|a, b| error(*a).total_cmp(&error(*b)))?;
        if error(nearest) < 0.01 {
            return Some(nearest);
        }
        let (num, den) = best_rational(shown.into(), (2 * self.ticks).into(), MAX_TERM)?;
        Some((num.try_into().ok()?, den.try_into().ok()?))
    }
}

/// `r_frame_rate` where the times show none: the rate of the clock's ticks,
/// `units / scale` seconds each, and never more than that of the timestamps.
pub(super) fn clock(tick: Option<(u32, u32)>) -> (u64, u64) {
    tick.map(|(units, scale)| (scale.into(), units.into()))
        .filter(|(scale, units)| *scale < TIMESCALE * units)
        .unwrap_or((TIMESCALE, 1))
}

/// Whether the rules of [`shown`] are known to hold for these times: three are
/// evenly spaced, give or take a tick, and none is before the last one, or, where
/// they have no common step, half a second or more later than the least gap.
pub(super) fn settled(times: &[Option<i64>]) -> bool {
    let known: Vec<i64> = times.iter().flatten().copied().collect();
    let gaps: Vec<i64> = (known.windows(2))
        .filter_map(|w| Some(w.last()? - w.first()?))
        .collect();
    let least = gaps.iter().copied().filter(|gap| *gap > 0).min();
    let late = |gap: &i64| *gap >= least.unwrap_or(0) + JUMP;
    !matches!(*gaps, [a, b] if a.abs_diff(b) > 1)
        && known.is_sorted()
        && (common_step(&known).is_some() || !gaps.iter().any(late))
}

/// Whether `times` that do not go back keep to `rate`: their mean step is that of
/// the rate, give or take a tick. A repeated time counts once. Three times or fewer
/// keep to none, nor do any to one of [`TOO_FAST`].
pub(super) fn keeps(times: &[Option<i64>], (num, den): (u64, u64)) -> bool {
    let mut known: Vec<i64> = times.iter().flatten().copied().collect();
    known.dedup();
    let ([first, _, .., _, last], true) = (&*known, num < TOO_FAST * den) else {
        return false;
    };
    let (num, den, steps) = (u128::from(num), u128::from(den), known.len() as u128 - 1);
    let shown = u128::from(last.abs_diff(*first)) * num;
    shown.abs_diff(steps * u128::from(TIMESCALE) * den) <= steps * num
}

/// Whether a time comes less than half a picture of `rate` after the one before.
pub(super) fn crowded(times: &[Option<i64>], (num, den): (u64, u64)) -> bool {
    let known: Vec<i64> = times.iter().flatten().copied().collect();
    known.windows(2).any(|pair| {
        let gap = pair.last().zip(pair.first()).map_or(0, |(b, a)| b - a);
        gap > 0
            && 2 * u128::from(gap.unsigned_abs()) * u128::from(num) < u128::from(TIMESCALE * den)
    })
}

/// `r_frame_rate`: the common step of the times, or else the standard rate
/// that they stray least from. `None` where they show neither, or fewer than
/// three pictures have a time.
pub(super) fn shown(times: &[Option<i64>]) -> Option<(u64, u64)> {
    let mut known: Vec<i64> = times.iter().flatten().copied().collect();
    known.sort_unstable();
    known.dedup();
    if let Some(step) = common_step(&known) {
        return Some((TIMESCALE, step));
    }
    let since = since(&known);
    if since.len() < 2 {
        return None;
    }
    let mean = real((*since.iter().max()?, TIMESCALE * since.len() as u64));
    let mut best: Option<(f64, (u64, u64))> = None;
    for rate in standard().filter(|rate| real(*rate) * mean > MIN_STEP) {
        let variance = variance(&since, real(rate));
        if variance < MAX_VARIANCE - 1e-9 && best.is_none_or(|(least, _)| variance < least - 1e-9) {
            best = Some((variance, rate));
        }
    }
    best.map(|(_, rate)| rate)
}

/// How long after the least of `times` each other one is.
fn since(times: &[i64]) -> Vec<u64> {
    let first = times.iter().min().copied().unwrap_or_default();
    let since = times.iter().map(|time| time.abs_diff(first));
    since.filter(|time| *time > 0).collect()
}

/// The common step of [`STEPPED`] times or more, when fewer than
/// [`MAX_STEPS`] of it fit in a second.
fn common_step(times: &[i64]) -> Option<u64> {
    let since = since(times);
    let step = since.iter().fold(0, |step, t| crate::compat::gcd(step, *t));
    (since.len() + 1 >= STEPPED && step.checked_mul(MAX_STEPS)? > TIMESCALE).then_some(step)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_steps() {
        let times = |t: &[i64]| t.iter().map(|v| Some(*v)).collect::<Vec<_>>();
        assert!(keeps(&times(&[0, 3751, 7500, 11250]), (24, 1)));
        // A picture missing, or a drift of four ticks a picture.
        assert!(!keeps(&times(&[0, 7500, 11250]), (24, 1)));
        assert!(!keeps(&times(&[0, 3754, 7508]), (24, 1)));
        assert!(!keeps(&times(&[0, 7500, 11250, 15000]), (24, 1)));
        assert!(!keeps(&times(&[0, 3754, 7508, 11262]), (24, 1)));
    }
}
