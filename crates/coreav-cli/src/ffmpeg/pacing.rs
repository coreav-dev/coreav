//! Which output frames each decoded frame gives at a constant output rate
//! (`docs/design/frame-output.md`, "Constant output rate").

#[cfg(feature = "transcode")]
use std::cmp::Ordering;

use coreav_isobmff::Rational;

/// The most output frames the pinned FFmpeg gives for one source frame:
/// it skips a source frame that asks for more.
const MAX_REPEATS: i128 = 3_240_000;

/// Steps of [`Pacer`]'s positions per output frame are multiples of this,
/// so that 1.1 and 0.6 frames, a microsecond at any rate, and the parts of
/// [`Pacer::placed`] are whole numbers of steps.
const PARTS: i128 = 10_000_000 << 10;

/// The finest parts of an output frame, as a power of two, that FFmpeg
/// rounds times to.
const FINEST: u32 = 16;

/// How late FFmpeg places a frame that lies between two output frames, as a
/// power of two that divides an output frame.
const LATE: u32 = 17;

/// `-ss` and `-t` on one side of `-i`, in ticks: they choose the frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Window {
    pub start: Option<i128>,
    pub duration: Option<i128>,
}

/// A [`Window`] and the first frame it let through, which its duration
/// counts from.
#[derive(Clone, Debug)]
struct Trim {
    window: Window,
    first: Option<i128>,
    /// Without a start, frames before 0 are let through.
    early: bool,
    /// A frame came after the duration.
    ended: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Trimmed {
    Before,
    At(i128),
    After,
}

impl Trim {
    fn new(window: Window) -> Self {
        Self {
            window,
            first: None,
            early: false,
            ended: false,
        }
    }

    fn take(&mut self, time: i128) -> Option<Trimmed> {
        let start = self.window.start.or((!self.early).then_some(0));
        if start.is_some_and(|start| time < start) {
            return Some(Trimmed::Before);
        }
        let first = *self.first.get_or_insert(time);
        let since = time.checked_sub(first)?;
        if self.window.duration.is_some_and(|d| since >= d) {
            self.ended = true;
            return Some(Trimmed::After);
        }
        Some(Trimmed::At(time))
    }
}

/// What to write when a decoded frame arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Writes {
    /// The number of the first output frame written.
    pub number: i128,
    /// How often to write the decoded frame before it again.
    pub previous: u64,
    /// How often to write the frame itself; 0 drops it.
    pub current: u64,
}

/// Repeats and drops frames to keep the output's rate.
#[derive(Clone, Debug)]
pub(super) struct Pacer {
    input: Trim,
    output: Trim,
    /// Positions per tick and per output frame.
    per_tick: i128,
    per_frame: i128,
    /// Seconds per tick and per output frame.
    #[cfg(feature = "transcode")]
    tick: f64,
    #[cfg(feature = "transcode")]
    frame: f64,
    /// The steps of [`Pacer::placed`].
    part: i128,
    /// How late a frame between two output frames is placed.
    late: i128,
    /// The output's `-ss`, which the times count from.
    start: i128,
    /// The first frame starts the output wherever it lies.
    starts_anywhere: bool,
    /// The number of the next output frame.
    next: i128,
    /// The output's `-t`, and the output frame numbers at or past it.
    limit: Option<i128>,
    end: Option<i128>,
    any: bool,
    done: bool,
    /// A source frame asked for more than [`MAX_REPEATS`].
    skipped: bool,
    each_once: bool,
    /// [`Writes::previous`] of the last three frames.
    repeated: [u64; 3],
}

impl Pacer {
    /// Times are in ticks of `time_base` seconds from the input's start.
    /// `start` and `duration` are the output's `-ss` and `-t` in
    /// microseconds. `None` when the numbers are out of range.
    pub fn new(
        time_base: Rational,
        rate: Rational,
        input: Window,
        output: Window,
        (start, duration): (i128, Option<i128>),
        starts_anywhere: bool,
    ) -> Option<Self> {
        let per_tick = time_base.num.checked_mul(rate.num)?.checked_mul(PARTS)?;
        let per_frame = i128::from(time_base.den)
            .checked_mul(i128::from(rate.den))?
            .checked_mul(PARTS)?;
        if per_tick <= 0 || per_frame <= 0 {
            return None;
        }
        let steps = |micros: i128| {
            micros
                .checked_mul(i128::from(time_base.den))?
                .checked_mul(rate.num)?
                .checked_mul(PARTS / 1_000_000)
        };
        let limit = match duration {
            Some(micros) => Some(steps(micros)?),
            None => None,
        };
        let end = match limit {
            Some(limit) => Some(ceil_div(limit, per_frame)?),
            None => None,
        };
        Some(Self {
            input: Trim::new(input),
            output: Trim::new(output),
            per_tick,
            per_frame,
            #[cfg(feature = "transcode")]
            tick: time_base.num as f64 / time_base.den as f64,
            #[cfg(feature = "transcode")]
            frame: rate.den as f64 / rate.num as f64,
            part: per_frame.checked_div(1_i128.checked_shl(parts(rate.num)?)?)?,
            late: per_frame.checked_div(1_i128.checked_shl(LATE)?)?,
            start: steps(start)?,
            starts_anywhere,
            next: 0,
            limit,
            end,
            any: false,
            done: false,
            skipped: false,
            each_once: false,
            repeated: [0; 3],
        })
    }

    /// Keeps the frames before the input's start, which are otherwise left
    /// out as what an edit list cuts off.
    pub fn keep_early(&mut self) {
        self.input.early = true;
        self.output.early = true;
    }

    /// Writes every frame in the time windows once, for a source whose rate
    /// is not known. The windows then count from their own starts.
    pub fn write_each_once(&mut self) {
        self.each_once = true;
        for trim in [&mut self.input, &mut self.output] {
            trim.first = Some(trim.window.start.unwrap_or(0));
        }
    }

    /// Whether no later frame changes the output.
    pub fn done(&self) -> bool {
        self.done
    }

    /// Whether a frame was left out because it asked for too many output
    /// frames.
    #[cfg(feature = "transcode")]
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// The number of the next output frame.
    #[cfg(feature = "transcode")]
    pub fn next_number(&self) -> i128 {
        self.next
    }

    /// Counts the duration of the input's window anew from the next frame, as
    /// FFmpeg does after a frame of another size or format.
    pub fn restart_input(&mut self) {
        self.input.first = None;
    }

    /// Whether a frame came after the `-t` or `-to` before `-i`.
    pub fn input_ended(&self) -> bool {
        self.input.ended
    }

    /// Takes the next frame in presentation order. The outer `None` is an
    /// arithmetic overflow, the inner one a frame outside the options' time
    /// windows.
    pub fn take(&mut self, time: i128, duration: i128) -> Option<Option<Writes>> {
        let Some(time) = self.inside(time)? else {
            return Some(None);
        };
        if self.each_once {
            let position = time.checked_mul(self.per_tick)?.checked_sub(self.start)?;
            if self.limit.is_some_and(|limit| position >= limit) {
                self.done = true;
                return Some(None);
            }
            return Some(Some(Writes {
                number: 0,
                previous: 0,
                current: 1,
            }));
        }
        let first = !std::mem::replace(&mut self.any, true);
        let mut position = self.placed(time)?;
        if first && self.starts_anywhere && position.checked_mul(2)? >= self.per_frame {
            self.next = round(position, self.per_frame)?;
            position = self.next.checked_mul(self.per_frame)?;
        }
        let ahead = position.checked_sub(self.next.checked_mul(self.per_frame)?)?;
        let reach = ahead.checked_add(duration.checked_mul(self.per_tick)?)?;
        let tenth = self.per_frame.checked_div(10)?;
        let margin = tenth.checked_mul(11)?;
        let (mut total, mut previous) = (1, 0);
        if reach < margin.checked_neg()? {
            total = 0;
        } else if reach > margin {
            total = round_single(reach, self.per_frame)?;
            if ahead > margin {
                previous = round_single(ahead.checked_sub(tenth.checked_mul(6)?)?, self.per_frame)?;
            }
        }
        if total > MAX_REPEATS {
            (total, previous) = (0, 0);
            self.skipped = true;
        }
        let previous = u64::try_from(previous.min(total)).ok()?;
        let [a, b, _] = self.repeated;
        self.repeated = [previous, a, b];
        let number = self.next;
        let writes = self.cut(total)?;
        let previous = previous.min(writes);
        Some(Some(Writes {
            number,
            previous,
            current: writes.checked_sub(previous)?,
        }))
    }

    /// The number of the output frame that the next frame in presentation
    /// order becomes in an output that leaves gaps open, as FFmpeg's MP4 and
    /// Matroska do: the nearest one that is still free, and how many output
    /// frames it lasts, less what it is too early for a free number. The outer `None` is an arithmetic overflow, the inner
    /// one a frame outside the options' time windows or one that would end too
    /// long before the next number.
    #[cfg(feature = "transcode")]
    pub fn number(&mut self, time: i128, duration: i128) -> Option<Option<(i128, i128)>> {
        let Some(time) = self.inside(time)? else {
            return Some(None);
        };
        let position = self.placed(time)?;
        let next = self.next.checked_mul(self.per_frame)?;
        let lasts = duration.checked_mul(self.per_tick)?;
        let reach = position.checked_sub(next)?.checked_add(lasts)?;
        let late = self.per_frame.checked_div(10)?.checked_mul(6)?;
        if reach <= late.checked_neg()? {
            return Some(None);
        }
        let number = if reach > late {
            round(position.max(next), self.per_frame)?
        } else {
            self.next
        };
        if self.end.is_some_and(|end| number >= end) {
            self.done = true;
            return Some(None);
        }
        self.next = number.checked_add(1)?;
        let less = if reach > 0 {
            lasts.checked_sub(reach)?.max(0)
        } else {
            0
        };
        let lasts = self.whole_frames(duration, lasts.checked_sub(less)?, less)?;
        Some(Some((number, lasts.max(1))))
    }

    /// `lasts`, a frame's `duration` in ticks `less` some, in whole output
    /// frames. FFmpeg takes the nearest number, and of a half the one its
    /// floating-point product lies closer to: at 30 a second, 2.5 frames round to
    /// 3 at 1/90000 s a tick, 4.5 frames to 4, and to 5 at 1/600 s.
    #[cfg(feature = "transcode")]
    #[allow(clippy::cast_precision_loss)]
    fn whole_frames(&self, duration: i128, lasts: i128, less: i128) -> Option<i128> {
        let nearest = round(lasts, self.per_frame)?;
        if lasts.checked_mul(2)?.checked_rem(self.per_frame)? != 0
            || lasts.checked_rem(self.per_frame)? == 0
        {
            return Some(nearest);
        }
        let below = lasts.div_euclid(self.per_frame);
        let frames = duration as f64 * self.tick / self.frame - less as f64 / self.per_frame as f64;
        let half = below as f64 + 0.5;
        Some(match frames.partial_cmp(&half)? {
            Ordering::Less => below,
            Ordering::Equal => nearest,
            Ordering::Greater => below.checked_add(1)?,
        })
    }

    /// The time from the start of both windows of a frame inside them.
    fn inside(&mut self, time: i128) -> Option<Option<i128>> {
        if self.done {
            return Some(None);
        }
        let after = match self.input.take(time)? {
            Trimmed::At(time) => {
                let start = self.input.window.start.unwrap_or(0);
                match self.output.take(time.checked_sub(start)?)? {
                    Trimmed::At(time) => return Some(Some(time)),
                    outside => outside == Trimmed::After,
                }
            }
            outside => outside == Trimmed::After,
        };
        self.done |= after;
        Some(None)
    }

    /// Where a frame lies in the output. FFmpeg rounds its time and the start
    /// each to a part of an output frame, [`parts`], and places a frame
    /// between two output frames a little late.
    fn placed(&self, time: i128) -> Option<i128> {
        let rounded = |value: i128| {
            let half = self.part.checked_div(2)?;
            let parts = value.checked_add(half)?.div_euclid(self.part);
            parts.checked_mul(self.part)
        };
        let position = rounded(time.checked_mul(self.per_tick)?)?;
        let position = position.checked_sub(rounded(self.start)?)?;
        if position.checked_rem(self.per_frame)? == 0 {
            return Some(position);
        }
        position.checked_add(self.late)
    }

    /// How often to write the last frame again at the end of the input.
    pub fn finish(&mut self) -> Option<u64> {
        if !self.any {
            return Some(0);
        }
        let mut repeated = self.repeated;
        repeated.sort_unstable();
        let [_, middle, _] = repeated;
        self.cut(i128::from(middle))
    }

    /// Counts `total` output frames, and returns how many of them lie before
    /// the output's end.
    fn cut(&mut self, total: i128) -> Option<u64> {
        let after = self.next.checked_add(total)?;
        let kept = match self.end {
            Some(end) => {
                self.done |= after >= end;
                total.min(end.checked_sub(self.next)?.max(0))
            }
            None => total,
        };
        self.next = after;
        u64::try_from(kept).ok()
    }
}

/// Into how many parts FFmpeg divides an output frame, as a power of two:
/// 29 less the whole part of the rate's numerator's base-2 logarithm, and at
/// most [`FINEST`].
fn parts(rate: i128) -> Option<u32> {
    Some(29_u32.saturating_sub(rate.checked_ilog2()?).min(FINEST))
}

/// `value / per` rounded to the nearest whole number, an exact half to the
/// even one.
fn round(value: i128, per: i128) -> Option<i128> {
    let whole = value.div_euclid(per);
    let twice = value.rem_euclid(per).checked_mul(2)?;
    let up = twice > per || (twice == per && whole.rem_euclid(2) == 1);
    whole.checked_add(i128::from(up))
}

/// [`round`] of `value / per` in single precision, in which FFmpeg counts how
/// often it writes a frame: in a long gap, 102,401.499 is a half.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn round_single(value: i128, per: i128) -> Option<i128> {
    let frames = (value as f64 / per as f64) as f32;
    frames.is_finite().then(|| frames.round_ties_even() as i128)
}

fn ceil_div(value: i128, per: i128) -> Option<i128> {
    let whole = value.div_euclid(per);
    whole.checked_add(i128::from(value.rem_euclid(per) != 0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// How often the pacer writes each frame of a 25 fps output, from times
    /// and durations in milliseconds.
    fn counts(frames: &[(i128, i128)], duration: Option<i128>, starts_anywhere: bool) -> Vec<u64> {
        let time_base = Rational::new(1, 1000).unwrap();
        let window = Window::default();
        let span = (0, duration);
        let rate = Rational::from_int(25);
        let mut pacer = Pacer::new(time_base, rate, window, window, span, starts_anywhere).unwrap();
        let mut counts = Vec::new();
        for &(time, duration) in frames {
            let writes = pacer.take(time, duration).unwrap().unwrap_or_default();
            if let Some(last) = counts.last_mut() {
                *last += writes.previous;
                counts.push(writes.current);
            } else {
                counts.push(writes.previous + writes.current);
            }
        }
        *counts.last_mut().unwrap() += pacer.finish().unwrap();
        counts
    }

    #[test]
    fn a_gap_is_filled_with_the_frame_before_it() {
        let gap = [(0, 40), (40, 40), (280, 40), (320, 40)];
        assert_eq!(counts(&gap, None, true), [1, 5, 2, 1]);
        assert_eq!(counts(&gap, Some(200_000), true), [1, 4, 0, 0]);
    }

    #[test]
    fn a_restarted_input_counts_its_duration_from_the_next_frame() {
        let time_base = Rational::new(1, 1000).unwrap();
        let window = Window {
            start: Some(40),
            duration: Some(100),
        };
        let (rate, output) = (Rational::from_int(25), Window::default());
        let mut pacer = Pacer::new(time_base, rate, window, output, (0, None), true).unwrap();
        let written = |pacer: &mut Pacer, time| pacer.take(time, 40).unwrap().is_some();
        assert!(!written(&mut pacer, 0));
        assert!(written(&mut pacer, 40) && written(&mut pacer, 120));
        pacer.restart_input();
        assert!(written(&mut pacer, 160) && written(&mut pacer, 240));
        assert!(!written(&mut pacer, 280) && pacer.done());
    }

    /// The number and length of each frame of a 25 fps output that leaves gaps
    /// open.
    #[cfg(feature = "transcode")]
    fn numbers(frames: &[(i128, i128)], early: bool) -> Vec<Option<(i128, i128)>> {
        let time_base = Rational::new(1, 1000).unwrap();
        let (window, rate) = (Window::default(), Rational::from_int(25));
        let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
        if early {
            pacer.keep_early();
        }
        let number = |&(time, duration)| pacer.number(time, duration).unwrap();
        frames.iter().map(number).collect()
    }

    #[test]
    #[cfg(feature = "transcode")]
    fn a_numbered_frame_takes_the_nearest_free_number_and_leaves_gaps_open() {
        let frames = [(0, 40), (42, 40), (75, 40), (281, 80), (320, 40)];
        let numbers = numbers(&frames, false);
        assert_eq!(numbers, [(0, 1), (1, 1), (2, 1), (7, 2), (8, 1)].map(Some));
    }

    #[test]
    #[cfg(feature = "transcode")]
    fn a_numbered_frame_that_ends_too_early_is_dropped() {
        // It would end 0.625 and 0.575 frames before the next number.
        assert_eq!(numbers(&[(0, 40), (5, 10)], false), [Some((0, 1)), None]);
        let kept = numbers(&[(0, 40), (7, 10)], false);
        assert_eq!(kept, [(0, 1), (1, 1)].map(Some));
    }

    #[test]
    #[cfg(feature = "transcode")]
    fn frames_before_the_input_starts_are_kept_on_request() {
        let frames = [(-30, 40), (10, 40)];
        assert_eq!(numbers(&frames, false), [None, Some((0, 1))]);
        assert_eq!(numbers(&frames, true), [(0, 1), (1, 1)].map(Some));
    }

    #[test]
    fn a_late_first_frame_fills_the_time_before_it_beside_another_stream() {
        let late = [(400, 40), (440, 40)];
        assert_eq!(counts(&late, None, true), [1, 1]);
        assert_eq!(counts(&late, None, false), [11, 1]);
    }

    #[test]
    fn frames_closer_than_the_output_rate_are_dropped() {
        let close: Vec<_> = (0..10).map(|i| (i * 10, 10)).collect();
        let kept: u64 = counts(&close, None, true).iter().sum();
        assert!(kept < 6, "{kept}");
    }

    /// One frame, 0.2237 frames late and 1.2805 frames long: at a rate whose
    /// numerator allows only steps of 1/64 it falls just short of a half.
    #[test]
    fn a_large_numerator_places_frames_on_a_coarse_grid() {
        assert_eq!(parts(25), Some(16));
        assert_eq!(parts(132_400), Some(12));
        assert_eq!(parts(1_241_250), Some(9));
        assert_eq!(parts(8_550_000), Some(6));
        assert_eq!(parts(165_500_000), Some(2));
        assert_eq!(parts(1 << 40), Some(0));
        let writes = |rate| {
            let window = Window::default();
            let time_base = Rational::new(1, 90_000).unwrap();
            let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
            pacer.next = 76;
            pacer.any = true;
            pacer.take(114_354, 1922).unwrap().unwrap().current
        };
        assert_eq!(writes(Rational::new(8_550_000, 142_523).unwrap()), 1);
        assert_eq!(writes(Rational::new(59_990_318, 1_000_000).unwrap()), 1);
        assert_eq!(writes(Rational::new(599_903, 10_000).unwrap()), 2);
    }

    /// `-ss` leaves the first frame almost half an output frame late, and it
    /// ends almost 1.5 frames after the start. How the frame's time and the
    /// start are each rounded decides whether it is written twice.
    #[test]
    fn a_frame_and_the_start_are_rounded_separately() {
        let writes = |rate, start, time, duration| {
            let window = Window {
                start: Some(start),
                duration: None,
            };
            let time_base = Rational::new(1, 1_000_000).unwrap();
            let rate = Rational::from_int(rate);
            let span = (start, None);
            let mut pacer =
                Pacer::new(time_base, rate, Window::default(), window, span, true).unwrap();
            pacer.take(time, duration).unwrap().unwrap().current
        };
        assert_eq!(writes(12, 291_667, 333_333, 83_334), 1);
        assert_eq!(writes(12, 291_668, 333_333, 83_334), 2);
        assert_eq!(writes(24, 187_500, 208_333, 41_667), 2);
        assert_eq!(writes(30, 116_667, 133_333, 33_334), 1);
        assert_eq!(writes(120, 29_167, 33_333, 8_334), 1);
        assert_eq!(writes(90, 38_889, 44_444, 11_112), 2);
    }

    /// Just under 2,321.5 frames of a pause count as 2,321.5, which goes to
    /// the even 2,322.
    #[test]
    fn repeats_are_counted_in_single_precision() {
        let window = Window::default();
        let time_base = Rational::new(1, 1000).unwrap();
        let rate = Rational::new(24_000, 1001).unwrap();
        let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
        pacer.next = 10;
        pacer.any = true;
        let writes = pacer.take(97_268, 40).unwrap().unwrap();
        assert_eq!((writes.previous, writes.current), (2322, 1));
    }

    /// A frame that ends 1.1 output frames before the next one is still
    /// written: rounded, its time is a little later.
    #[test]
    fn a_frame_at_the_margin_is_written() {
        let window = Window::default();
        let time_base = Rational::new(1, 1000).unwrap();
        let rate = Rational::from_int(25);
        let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
        pacer.next = 10;
        pacer.any = true;
        assert_eq!(pacer.take(316, 40).unwrap().unwrap().current, 1);
    }

    /// Whatever the times are, the frames written end where the last source
    /// frame does, and the end repeats at most one of the last three gaps.
    #[test]
    fn frames_never_run_past_the_time_shown() {
        let mut state = 1_u64;
        let mut below = |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            i128::from((state >> 33) % n)
        };
        for case in 0..2_000 {
            let mut time = below(500);
            let mut end = 0;
            let mut gaps = Vec::new();
            let mut frames = Vec::new();
            for _ in 0..=below(12) {
                let duration = below(200);
                frames.push((time, duration));
                end = end.max(time + duration);
                let gap = if below(4) == 0 {
                    below(100_000)
                } else {
                    below(90)
                };
                gaps.push(gap);
                time += gap;
            }
            let total: u64 = counts(&frames, None, case % 2 == 0).iter().sum();
            let longest = gaps.iter().rev().skip(1).take(3).max().copied();
            let most = (end + longest.unwrap_or(0)) / 40 + 5;
            assert!(i128::from(total) <= most, "{total} > {most}: {frames:?}");
        }
    }

    #[test]
    fn a_frame_that_asks_for_too_many_repeats_is_skipped() {
        let frames = |gap| [(0, 40), (gap, 40)];
        let limit = 40 * MAX_REPEATS;
        let total: u64 = counts(&frames(limit), None, true).iter().sum();
        assert_eq!(i128::from(total), MAX_REPEATS + 1);
        assert_eq!(counts(&frames(limit + 40), None, true), [1, 0]);
    }
}
