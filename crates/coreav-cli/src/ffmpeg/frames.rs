//! Decoded video output, with image naming independent of the packet encoder.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use coreav_decode::picture_pool::Pool;
use coreav_decode::{Codec, ConfigKind, Decoder, Frame, Isolation, Packet};
use coreav_frame::{
    Chroma, ChromaLocation, ChromaSiting, ChromaUpsampling, ColorInfo, Filter, Orientation,
    Picture, PixelFormat, RgbLayout,
};
use coreav_isobmff::{BufferedSource, FileSource, IndexedRange, Rational, Source, indexed_ranges};
use coreav_thumbnail::{Container, StreamPacket, ThumbnailOptions, VideoStream};

use super::args::{Command, Muxer, VideoEncoder};
use super::in_order::InOrder;
use super::pacing::{Pacer, Window, Writes};
use super::writer::{Clock, Writer};
use super::{Refusal, Stop, check_placed_output, input_start};
use crate::error::Failure;
use crate::ffprobe::{
    Report, Stream, StreamKind,
    model::Value,
    video::{Leading, hevc_leading},
};
use crate::output::{self, WriteFailure};
use crate::split::Pattern;
use crate::strict_safe::StrictSafe;

fn unsupported(why: &'static str) -> Stop {
    Refusal::not_native(why).into()
}

fn image_error(error: coreav_thumbnail::Error) -> Stop {
    Stop::Failed(crate::thumbnail::failure(error))
}

fn source_error(failure: WriteFailure) -> Stop {
    let why = match &failure {
        WriteFailure::Rejected(Failure::Unsupported(why) | Failure::StrictSafe(why)) => {
            Some(why.clone())
        }
        WriteFailure::Rejected(Failure::VideoDecode(e))
            if matches!(
                e.kind,
                coreav_decode::ErrorKind::Unsupported | coreav_decode::ErrorKind::CodecNotAllowed
            ) =>
        {
            Some(e.to_string())
        }
        WriteFailure::Rejected(Failure::Library(coreav_isobmff::Error::Unsupported { reason }))
        | WriteFailure::Rejected(Failure::Matroska(coreav_mkv::Error::Unsupported { reason })) => {
            Some((*reason).to_owned())
        }
        _ => None,
    };
    match why {
        Some(why) => Refusal::NotNative(super::NotNative::property(
            "a source this frame output cannot decode",
            format!("not supported by coreav ffmpeg: {why}"),
        ))
        .into(),
        None => Stop::Failed(failure),
    }
}

fn frame_error(error: coreav_frame::FrameError) -> Stop {
    match error {
        coreav_frame::FrameError::Unsupported(why) => unsupported(why),
        error => decode_error(error.into()),
    }
}

fn decode_error(error: coreav_decode::Error) -> Stop {
    Stop::Failed(WriteFailure::Rejected(Failure::VideoDecode(error)))
}

fn checked<T>(value: Option<T>) -> Result<T, Stop> {
    value.ok_or({
        Stop::Failed(WriteFailure::Rejected(Failure::Invalid(
            "frame-output arithmetic outside its range",
        )))
    })
}

fn multiply(a: Rational, b: Rational) -> Result<Rational, Stop> {
    checked(Rational::new(
        checked(a.num.checked_mul(b.num))?,
        checked(a.den.checked_mul(b.den))?,
    ))
}

fn times_rate(video: &VideoStream) -> Result<Option<Rational>, Stop> {
    let pts: BTreeSet<_> = video
        .packets
        .iter()
        .filter(|p| p.presented)
        .map(|p| p.pts)
        .collect();
    let mut step = None;
    for (a, b) in pts.iter().zip(pts.iter().skip(1)) {
        let delta = checked(b.checked_sub(*a))?;
        if step.is_some_and(|s| s != delta) {
            return Ok(None);
        }
        step = Some(delta);
    }
    let ticks = step.or_else(|| {
        video
            .packets
            .iter()
            .find(|p| p.presented)
            .and_then(|p| p.duration)
            .and_then(|d| i64::try_from(d).ok())
    });
    let Some(ticks) = ticks.filter(|t| *t > 0) else {
        return Ok(None);
    };
    let duration = multiply(Rational::from_int(i128::from(ticks)), video.time_base)?;
    Ok(Rational::new(
        i128::from(duration.den),
        u64::try_from(duration.num).unwrap_or(0),
    ))
}

/// The source's and the output's frame rates, after checking the options
/// against the source.
fn validate(
    command: &Command,
    video: &VideoStream,
    decoded_rate: Option<(u64, u64)>,
) -> Result<(Rational, Rational), Stop> {
    if command.frames.update && command.muxer != Muxer::Image2 {
        return Err(unsupported("-update on an output other than image2"));
    }
    if command.output != "-"
        && command.muxer == Muxer::Image2
        && command.output.contains('%')
        && Pattern::parse(&command.output).is_none()
        && !command.frames.update
    {
        return Err(unsupported(
            "an image name other than one %d or %0Nd pattern",
        ));
    }
    let spacing = times_rate(video)?;
    if command.frames.rate.is_some() || command.muxer == Muxer::Yuv4mpeg {
        let source = spacing.ok_or_else(|| {
            unsupported("frame-rate selection or YUV4MPEG for variable or unknown frame timing")
        })?;
        if let Some(wanted) = command.frames.rate {
            if checked(source.checked_lt(wanted))? {
                return Err(unsupported(
                    "an output frame rate that requires duplicated frames",
                ));
            }
        }
    }
    let source = decoded_rate
        .and_then(|(n, d)| Rational::new(i128::from(n), d))
        .or(spacing)
        .unwrap_or(Rational::from_int(25));
    Ok((source, command.frames.rate.unwrap_or(source)))
}

/// The rate an H.264 stream's own clock states.
fn stated_rate(video: &VideoStream) -> Option<(u64, u64)> {
    let config = video.stream.config.as_ref()?;
    if config.kind != ConfigKind::Avcc {
        return None;
    }
    crate::ffprobe::video::avc(&config.data, false)?.frame_rate
}

/// `seconds` in whole ticks of `time_base`, as FFmpeg rounds them.
fn ticks(seconds: Rational, time_base: Rational) -> Option<i128> {
    let num = seconds.num.checked_mul(i128::from(time_base.den))?;
    let den = i128::from(seconds.den).checked_mul(time_base.num)?;
    Some(Rational::new(num, u64::try_from(den).ok()?)?.round())
}

/// `-t`, or what `-to` leaves after `-ss`; the outer `None` is an overflow.
fn duration(
    start: Option<Rational>,
    duration: Option<Rational>,
    until: Option<Rational>,
) -> Option<Option<Rational>> {
    match (duration, until) {
        (None, Some(until)) => {
            let from = start.unwrap_or(Rational::from_int(0));
            let before = Rational::new(from.num.checked_neg()?, from.den)?;
            Some(Some(until.checked_add(before)?))
        }
        (duration, _) => Some(duration),
    }
}

/// The output's `-ss` and its `-t` or `-to`, in microseconds.
fn output_span(command: &Command) -> Option<(i128, Option<i128>)> {
    let micros = |time: Rational| ticks(time, Rational::new(1, 1_000_000)?);
    let start = command.seek.map_or(Some(0), micros)?;
    match duration(command.seek, command.duration, command.until)? {
        Some(duration) => Some((start, Some(micros(duration)?))),
        None => Some((start, None)),
    }
}

/// The options' time windows before and after `-i`, in ticks. FFmpeg takes
/// a duration of no whole tick for no limit.
fn windows(command: &Command, time_base: Rational) -> Option<(Window, Window)> {
    let window = |start: Option<Rational>, limit: Option<Rational>, until: Option<Rational>| {
        let duration = duration(start, limit, until)?;
        let whole = |time: Option<Rational>| match time {
            Some(time) => ticks(time, time_base).map(Some),
            None => Some(None),
        };
        Some(Window {
            start: whole(start)?,
            duration: whole(duration)?.filter(|ticks| *ticks != 0),
        })
    };
    Some((
        window(
            command.input_seek,
            command.input_duration,
            command.input_until,
        )?,
        window(command.seek, command.duration, command.until)?,
    ))
}

/// How much earlier FFmpeg looks for a keyframe in a Matroska file whose
/// video has reordered frames, in microseconds: three frames at 23 a second.
const SEEK_EARLIER: i128 = 3_000_000 / 23;

type FrameTimes = BTreeMap<i64, VecDeque<FrameTime>>;

/// When a frame is shown, in ticks from the input's start.
#[derive(Clone, Copy)]
struct FrameTime {
    start: i128,
    duration: i128,
    /// In seconds, as the source's packet list gives it.
    #[cfg(feature = "input-capture")]
    shown: Rational,
}

/// Whether FFmpeg finds no start time of the video and so counts times from
/// where the other streams start, or from 0: an H.264 stream in Matroska with
/// fewer than eight packets, or, when frames are reordered, too few to fill
/// the decoder's delay.
fn start_unknown(report: &Report, video: &VideoStream) -> bool {
    let Some(stream) = report.streams.get(video.stream_index) else {
        return false;
    };
    let known_from = match reordering(stream).unwrap_or(0) {
        0 => 8,
        delay => delay.saturating_add(2),
    };
    video.container == Container::Matroska
        && video.stream.codec == Codec::H264
        && video.packets.len() < known_from
}

/// Where the file starts for FFmpeg, in seconds.
fn decoded_start(report: &Report, video: &VideoStream) -> Rational {
    if start_unknown(report, video) {
        let others = report.streams.iter().enumerate();
        return others
            .filter(|(index, _)| *index != video.stream_index && !report.unstarted.contains(index))
            .filter_map(|(_, stream)| super::entry_micros(&stream.entries, "start_time"))
            .min()
            .and_then(|us| Rational::new(us, 1_000_000))
            .unwrap_or(Rational::from_int(0));
    }
    report
        .decoded_start
        .and_then(|us| Rational::new(us.into(), 1_000_000))
        .unwrap_or_else(|| input_start(report))
}

/// Whether FFmpeg splits the packets into frames, which loses the durations
/// that a VP9 track in MP4 states. Each frame then lasts one frame at a rate
/// that FFmpeg guesses.
fn split_into_frames(video: &VideoStream) -> bool {
    video.container != Container::Matroska && video.stream.codec == Codec::Vp9
}

fn reordering(stream: &Stream) -> Option<usize> {
    stream.entries.iter().find_map(|(key, value)| match value {
        Value::Int(delay) if *key == "has_b_frames" => usize::try_from(*delay).ok(),
        _ => None,
    })
}

/// Corrects the timestamps of an MP4 or MOV file's decoded frames as FFmpeg
/// does: once more of them than of the decode times failed to increase, the
/// decode times take their place.
#[derive(Clone, Default)]
struct Believed {
    /// The decode times by decoded frame: a decoder gives a frame back when
    /// it reads the packet that many places later as frames are reordered.
    decode_times: VecDeque<Option<i64>>,
    last: Option<i64>,
    last_decode: Option<i64>,
    wrong: u64,
    wrong_decode: u64,
}

impl Believed {
    /// The `skipped` packets after the file's first give no frame.
    fn new(
        container: Container,
        packets: &[StreamPacket],
        start: &Start,
        skipped: usize,
        delay: usize,
    ) -> Self {
        if container == Container::Matroska {
            return Self::default();
        }
        // FFmpeg moves the decode times back until none is later than its
        // frame's timestamp.
        let late = packets.iter().filter_map(|p| p.dts?.checked_sub(p.pts));
        let shift = late.max().unwrap_or(0).max(0);
        let decoded: Vec<_> = (packets.iter().enumerate())
            .filter(|(index, _)| start.gives(packets, *index) && !(1..=skipped).contains(index))
            .map(|(_, packet)| packet)
            .collect();
        let presented = decoded.iter().enumerate().filter(|(_, p)| p.presented);
        let decode_times = presented
            .map(|(index, _)| {
                let packet = decoded.get(index.checked_add(delay)?)?;
                packet.dts?.checked_sub(shift)
            })
            .collect();
        Self {
            decode_times,
            ..Self::default()
        }
    }

    /// The timestamp to use for the next decoded frame instead of `pts`.
    fn take(&mut self, pts: i64) -> i64 {
        let decode = self.decode_times.pop_front().flatten();
        if let Some(decode) = decode {
            let wrong = self.last_decode.is_some_and(|last| decode <= last);
            self.wrong_decode = self.wrong_decode.saturating_add(u64::from(wrong));
            self.last_decode = Some(decode);
        }
        let wrong = self.last.is_some_and(|last| pts <= last);
        self.wrong = self.wrong.saturating_add(u64::from(wrong));
        self.last = Some(pts);
        decode
            .filter(|_| self.wrong > self.wrong_decode)
            .unwrap_or(pts)
    }
}

/// How many packets after the first of an H.265 track in MP4 or MOV give no
/// frame, because they reference pictures cut off before it.
fn skipped_leading<S: Source>(video: &VideoStream, source: &mut S, max: u64) -> usize {
    if video.container == Container::Matroska {
        return 0;
    }
    leading(video, source, 0, max)
        .take_while(|kind| *kind == Leading::Skipped)
        .count()
}

/// The HEVC leading pictures right after packet `first`.
fn leading<'a, S: Source>(
    video: &'a VideoStream,
    source: &'a mut S,
    first: usize,
    max: u64,
) -> impl Iterator<Item = Leading> + 'a {
    let config = video.stream.config.as_ref();
    let hvcc = config.filter(|c| c.kind == ConfigKind::Hvcc);
    (first.saturating_add(1)..video.packets.len()).map_while(move |index| {
        let data = video.read_packet(source, index, max);
        hevc_leading(&hvcc?.data, &data.ok()?)
    })
}

/// The longest time between two timestamps that FFmpeg believes: 30 hours.
fn longest_jump(time_base: Rational) -> Option<i128> {
    ticks(Rational::from_int(108_000), time_base)
}

/// Whether a damaged composition offset puts a frame of an MP4 or MOV file
/// further from its decode time than FFmpeg believes. FFmpeg then loses the
/// times of the whole track.
fn times_lost(video: &VideoStream) -> Option<bool> {
    let longest = longest_jump(video.time_base)?;
    Some(
        video.container != Container::Matroska
            && video.packets.iter().any(|p| {
                p.dts
                    .is_some_and(|dts| i128::from(p.pts.abs_diff(dts)) > longest)
            }),
    )
}

/// How long before 0 a file starts whose edit list starts inside a frame, in
/// ticks: the frames' times count from the edit, and FFmpeg's from the start
/// of the file.
fn started_before_zero(video: &VideoStream, file_start: i128) -> i128 {
    match video.presentation {
        Some(_) => file_start.min(0).saturating_neg(),
        None => 0,
    }
}

/// The presented frames' times by timestamp, in decode order where several
/// have the same; the inner `None` when one has no known time, the outer
/// when a number is out of range. `start_pts` is what `ffprobe` prints for
/// the stream, and `stated` the rate its own clock gives. `as_listed` keeps
/// the times of the packet list. `from` is where decoding starts.
fn frame_times(
    video: &VideoStream,
    file_start: Rational,
    start_pts: Option<i64>,
    rate: Rational,
    stated: Option<(u64, u64)>,
    as_listed: bool,
    from: &Start,
) -> Option<Option<FrameTimes>> {
    let time_base = video.time_base;
    let one_frame = ticks(
        Rational::new(i128::from(rate.den), u64::try_from(rate.num).ok()?)?,
        time_base,
    )?;
    let matroska = video.container == Container::Matroska;
    // What a sample of duration 0 lasts.
    let empty = if matroska {
        one_frame
    } else if time_base.checked_lt(Rational::new(1, 1000)?)? {
        match stated {
            Some((n, d)) => ticks(Rational::new(i128::from(d), n)?, time_base)?,
            None => one_frame,
        }
    } else {
        1
    };
    // FFmpeg takes a longer jump between two Matroska frames for an error
    // of the clock, and closes it.
    let matroska = matroska && !as_listed;
    let longest_jump = longest_jump(time_base)?;
    let file_start = ticks(file_start, time_base)?;
    let early = started_before_zero(video, file_start);
    // Where an edit starts inside a frame, FFmpeg drops that frame and
    // starts the stream at the next one.
    let skipped = match (start_pts, video.packets.iter()) {
        (Some(start_pts), packets) if !matroska && !as_listed && early == 0 => packets
            .filter(|p| p.presented)
            .filter_map(|p| ticks(p.time?, time_base))
            .filter(|time| *time >= 0)
            .min()
            .and_then(|first| first.checked_sub(i128::from(start_pts).checked_sub(file_start)?))
            .filter(|skipped| *skipped > 0)
            .unwrap_or(0),
        _ => 0,
    };
    // Without composition offsets, FFmpeg reads the durations of a cut track
    // from the start of its tables, not from the sample it starts at.
    let unread = if matroska || video.packets.iter().any(|p| p.dts != Some(p.pts)) {
        0
    } else {
        let first = video.packets.iter().position(|p| p.presented);
        video
            .packets
            .iter()
            .take(first.unwrap_or(0).saturating_add(1))
            .rposition(|p| p.keyframe)
            .unwrap_or(0)
    };
    let split = split_into_frames(video);
    let durations = video.packets.iter().map(|p| p.duration.filter(|_| !split));
    let mut times = FrameTimes::new();
    let mut closed = 0_i128;
    let mut expected = None;
    let listed = (video.packets.iter().enumerate().skip(unread)).zip(durations);
    for ((index, packet), duration) in listed.filter(|((_, p), _)| p.presented) {
        let Some(time) = packet.time else {
            return Some(None);
        };
        // A Matroska file does not start with the priming of its audio,
        // which `time` counts from.
        let start = if matroska {
            i128::from(packet.pts).checked_sub(file_start)?
        } else {
            ticks(time, time_base)?
                .checked_sub(skipped)?
                .checked_add(early)?
        };
        let mut start = start.checked_sub(closed)?;
        let duration = match duration.map(i128::from) {
            None => one_frame,
            Some(0) => empty,
            Some(duration) => duration,
        };
        if let Some(expected) = expected.filter(|_| matroska) {
            let jump = start.checked_sub(expected)?;
            if jump > longest_jump {
                closed = closed.checked_add(jump)?;
                start = expected;
            }
        }
        expected = Some(start.checked_add(duration)?);
        if !from.gives(&video.packets, index) {
            continue;
        }
        times.entry(packet.pts).or_default().push_back(FrameTime {
            start,
            duration,
            #[cfg(feature = "input-capture")]
            shown: time,
        });
    }
    Some(Some(times))
}

/// The most frames that an encode with a constant rate writes beyond those of
/// the source.
#[cfg(feature = "transcode")]
const MAX_REPEATED: u64 = 1_000_000;

/// The ticks a second in which MPEG-TS counts.
#[cfg(feature = "transcode")]
const MPEGTS_CLOCK: u64 = 90_000;

/// The places of a video's frames in an encode.
#[cfg(feature = "transcode")]
struct Places {
    /// By packet.
    frames: Vec<Option<coreav_transcode::Place>>,
    /// How many more frames the output takes.
    left: u64,
}

#[cfg(feature = "transcode")]
impl Places {
    /// The places of the frames `shown`, each a packet's index, its time and
    /// its duration, with up to `repeats` frames more where the source has
    /// none, or with its gaps left open. `None` when they take more.
    fn of(
        pacer: &mut Pacer,
        shown: impl ExactSizeIterator<Item = Option<(usize, i128, i128)>>,
        packets: usize,
        limit: Option<u64>,
        repeats: Option<u64>,
    ) -> Option<Self> {
        let most = repeats.map_or(u64::MAX, |most| most.saturating_add(shown.len() as u64));
        let left = limit.unwrap_or(u64::MAX).min(most.saturating_add(1));
        let mut places = Self {
            frames: vec![None; packets],
            left,
        };
        let mut before = None;
        for frame in shown {
            if places.left == 0 || pacer.done() {
                break;
            }
            let (index, start, duration) = frame?;
            if repeats.is_none() {
                if let Some((number, lasts)) = pacer.number(start, duration)? {
                    places.write(index, number, lasts, 1)?;
                }
            } else if let Some(writes) = pacer.take(start, duration)? {
                // The first frame also stands for the time before it.
                let previous = before.unwrap_or(index);
                places.write(previous, writes.number, 1, writes.previous)?;
                let number = writes.number.checked_add(writes.previous.into())?;
                places.write(index, number, 1, writes.current)?;
                before = Some(index);
            }
        }
        if let Some(last) = before {
            let number = pacer.next_number();
            places.write(last, number, 1, pacer.finish()?)?;
        }
        (left.checked_sub(places.left)? <= most).then_some(places)
    }

    /// Writes the frame of packet `index` that many `times` from `number` on.
    fn write(&mut self, index: usize, number: i128, lasts: i128, times: u64) -> Option<()> {
        let times = times.min(self.left);
        self.left = self.left.checked_sub(times)?;
        let times = u32::try_from(times).ok()?;
        match self.frames.get_mut(index)? {
            _ if times == 0 => {}
            Some(place) => place.times = place.times.checked_add(times)?,
            place => {
                *place = Some(coreav_transcode::Place {
                    number: u32::try_from(number).ok()?,
                    lasts: u32::try_from(lasts).ok()?,
                    times,
                });
            }
        }
        Some(())
    }

    /// Whether every sample's duration fits the 32 bits that MP4 has for it.
    fn fit(&self, rate: coreav_transcode::encoder::FrameRate) -> bool {
        // The writer's timescale is less than twice this many times the rate's.
        let scale = 20_000_u64.div_ceil(u64::from(rate.num).max(1));
        let longest = u64::from(u32::MAX) / u64::from(rate.den).max(1) / scale;
        let mut places: Vec<_> = self.frames.iter().flatten().collect();
        places.sort_unstable_by_key(|place| place.number);
        places.windows(2).all(|pair| match pair {
            [a, b] => u64::from(b.number.abs_diff(a.number)) <= longest,
            _ => true,
        }) && places.iter().all(|place| u64::from(place.lasts) <= longest)
    }
}

/// The rate at which FFmpeg encodes the frames of a Matroska file, and the
/// output frame that each becomes. `None` when the rate is not known, no
/// frame is left, or a number is out of range, and where the frames' own times
/// are kept.
#[cfg(feature = "transcode")]
pub(super) fn numbered(
    command: &Command,
    report: &Report,
    video: &VideoStream,
) -> Option<coreav_transcode::Numbered> {
    let filled = || placed(command, report, video, Some(MAX_REPEATED));
    if command.frames.rate.is_some() {
        return filled();
    }
    let open = || placed(command, report, video, None);
    if !command.encoding.exact_rate {
        return open();
    }
    let matroska = video.container == Container::Matroska;
    // MPEG-TS cannot keep the times of more frames a second apart.
    let kept = |numbered: &coreav_transcode::Numbered| {
        u64::from(numbered.rate.num) <= MPEGTS_CLOCK * u64::from(numbered.rate.den)
    };
    let filled = filled().filter(|numbered| matroska || kept(numbered));
    // A Matroska source whose output would need more leaves its gaps open.
    filled.or_else(|| open().filter(|_| matroska))
}

/// Whether frames that are shown before a keyframe and stored behind it could
/// start an output: those of the first keyframe, and with `seek` of any. FFmpeg
/// leaves such frames of H.265 out where it starts to decode at the keyframe.
#[cfg(feature = "transcode")]
pub(super) fn may_start_before_a_keyframe(packets: &[StreamPacket], seek: bool) -> bool {
    let first = packets.iter().skip(1).position(|packet| packet.keyframe);
    let end = first.filter(|_| !seek).map_or(packets.len(), |at| at + 1);
    let mut keyframe = i64::MIN;
    packets.iter().take(end).any(|packet| {
        if packet.keyframe {
            keyframe = packet.pts;
        }
        packet.presented && packet.pts < keyframe
    })
}

/// Whether `rate` is not far from what the times of `packets` show, however it was
/// found. Around a long pause FFmpeg's rate is hard to tell, and a wrong one can
/// leave out nearly all the frames or spread them over many numbers. So at least
/// a fifth of the frames need a number of their own, and at a standard rate the
/// usual distance between two may be at most 20 numbers. Of the recordings
/// compared with FFmpeg, one keeps only a quarter of its frames and one has 6
/// numbers between them. Where no standard rate fits, FFmpeg can count in the
/// ticks of the video's clock, hundreds to a frame. A rate below one frame a
/// second, and frames that are usually more than a second apart, are left to
/// FFmpeg, which often takes another rate there. So are those more than a
/// quarter of a second apart where `rate` is not `listed`: the listed one is
/// then the clock's, because no standard rate fits, and with few frames FFmpeg
/// can find one that does.
#[cfg(feature = "transcode")]
pub(super) fn rate_is_likely(
    packets: &[StreamPacket],
    time_base: Rational,
    rate: coreav_transcode::encoder::FrameRate,
    listed: Option<(u64, u64)>,
) -> bool {
    const FASTEST: u64 = 240;
    let shown = packets.iter().filter(|packet| packet.presented);
    let mut times: Vec<_> = shown.map(|packet| i128::from(packet.pts)).collect();
    times.sort_unstable();
    let first = times.first().copied().unwrap_or(0);
    let num = time_base.num * i128::from(rate.num);
    let den = i128::from(time_base.den) * i128::from(rate.den);
    let mut numbers: Vec<_> = (times.iter())
        .map(|time| (2 * (time - first) * num + den).div_euclid(2 * den.max(1)))
        .collect();
    numbers.dedup();
    let mut gaps: Vec<_> = (times.windows(2))
        .filter_map(|pair| Some(pair.get(1)? - pair.first()?))
        .collect();
    gaps.sort_unstable();
    let usual = gaps.get(gaps.len() / 2).copied().unwrap_or(0);
    let (frames, seconds) = (u64::from(rate.num), u64::from(rate.den));
    let same = |(n, d): (u64, u64)| {
        u128::from(n) * u128::from(seconds) == u128::from(d) * u128::from(frames)
    };
    let most = if listed.is_some_and(same) { 1 } else { 4 };
    let standard = frames <= FASTEST * seconds;
    let slow = frames < seconds || most * usual * time_base.num > i128::from(time_base.den);
    5 * numbers.len() >= times.len() && !slow && !(standard && usual * num > 20 * den)
}

/// [`numbered`], with up to `repeats` frames written again where the source
/// has none, or with its gaps left open.
#[cfg(feature = "transcode")]
fn placed(
    command: &Command,
    report: &Report,
    video: &VideoStream,
    repeats: Option<u64>,
) -> Option<coreav_transcode::Numbered> {
    let matroska = video.container == Container::Matroska;
    if command.encoding.passthrough
        || !video.warnings.is_empty()
        // FFmpeg loses the times of such frames and works out others.
        || matroska && video.packets.iter().any(|packet| packet.pts < 0)
        || times_lost(video)?
    {
        return None;
    }
    let stream = report.streams.get(video.stream_index);
    let stated = stated_rate(video);
    let real = report.listed_rate(video.stream_index);
    let listed = stream
        .filter(|_| !report.guessed_rates.contains(&video.stream_index))
        .and_then(|stream| stream.decoded_rate(real, stated))
        // How long FFmpeg takes a split frame to last changes within the stream
        // when its rate isn't the listed one.
        .filter(|rate| !split_into_frames(video) || Some(*rate) == real);
    let source_rate = match listed {
        Some((num, den)) => Rational::new(i128::from(num), den)?,
        // Where the stated rate is another one, FFmpeg's guess can be either.
        None => times_rate(video).ok()?.filter(|rate| {
            stated.is_none_or(|(num, den)| Rational::new(i128::from(num), den) == Some(*rate))
        })?,
    };
    let rate = command.frames.rate.unwrap_or(source_rate);
    let terms = coreav_transcode::encoder::FrameRate {
        num: u32::try_from(rate.num).ok()?,
        den: u32::try_from(rate.den).ok()?,
    };
    // A chapter, subtitle or data track can start the file earlier.
    let start = match report.decoded_start {
        None if !matroska => super::copy_origin(report),
        _ => decoded_start(report, video),
    };
    let start_pts = stream.and_then(Stream::start_pts);
    let first = Start::default();
    let times = frame_times(video, start, start_pts, source_rate, stated, false, &first)??;
    let (input, output) = windows(command, video.time_base)?;
    let span = output_span(command)?;
    let alone = report.streams.len() == 1;
    let mut pacer = Pacer::new(video.time_base, rate, input, output, span, alone)?;
    if matroska {
        pacer.keep_early();
    }
    let mut shown: Vec<_> = (video.packets.iter().enumerate())
        .filter(|(_, packet)| packet.presented)
        .map(|(index, packet)| (packet.pts, index))
        .collect();
    shown.sort_unstable();
    let shown = shown.into_iter().map(|(pts, index)| {
        // Which of two frames of one time FFmpeg takes for the first is not
        // known.
        let [time] = times.get(&pts)?.as_slices().0 else {
            return None;
        };
        Some((index, time.start, time.duration))
    });
    let packets = video.packets.len();
    let places = Places::of(&mut pacer, shown, packets, command.frames.limit, repeats)?;
    // FFmpeg leaves such a frame out, and `-r` does as it does.
    if pacer.skipped() && command.frames.rate.is_none() {
        return None;
    }
    let micros = ticks(start, Rational::new(1, 1_000_000)?)?;
    let any = places.frames.iter().any(Option::is_some);
    (any && places.fit(terms)).then_some(coreav_transcode::Numbered {
        rate: terms,
        origin_us: i64::try_from(micros).ok()?,
        frames: places.frames,
    })
}

pub(super) fn write(
    command: &Command,
    stream: usize,
    encoder: VideoEncoder,
    report: &Report,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
) -> Result<serde_json::Value, Stop> {
    let started = Arc::new(AtomicBool::new(false));
    let result = decode(
        command,
        stream,
        encoder,
        report,
        strict_safe,
        capture,
        &started,
    );
    if command.muxer == Muxer::Image2Pipe {
        return pipe_result(started.load(Ordering::Relaxed), result);
    }
    result
}

/// The degrees that the track itself turns the pictures, when it states exactly
/// a quarter turn without a mirror.
fn track_turn(source: &mut BufferedSource<FileSource>, video: &VideoStream) -> u16 {
    let turn = if video.container == Container::Mp4 {
        let movie = coreav_isobmff::probe(
            source,
            &coreav_isobmff::Limits::default(),
            &coreav_isobmff::Allowlist::listing(),
        );
        movie.ok().and_then(|movie| {
            let mut tracks = movie.tracks.iter();
            let track = tracks.find(|t| t.stream_index == video.stream_index);
            track.and_then(|t| t.rotation)
        })
    } else {
        let segment = coreav_mkv::probe(
            source,
            &coreav_mkv::Limits::default(),
            &coreav_mkv::Allowlist::any(),
        );
        segment.ok().and_then(|segment| {
            let mut tracks = segment.tracks.iter();
            let track = tracks.find(|t| t.stream_index == video.stream_index);
            track
                .and_then(|t| t.video.as_ref())
                .and_then(|v| v.rotation())
        })
    };
    turn.unwrap_or(0)
}

/// The end of a command that writes images to a pipe, whose first byte decides
/// who writes them all: until it is `started`, FFmpeg can still write the
/// whole pipe unless a time limit was reached, and from then on it must not write to it.
pub(super) fn pipe_result<T>(started: bool, result: Result<T, Stop>) -> Result<T, Stop> {
    match result {
        Err(Stop::Failed(failure)) if !started && !failure.is_strict_safe() => {
            let reason = "images to a pipe that fail before any is written";
            Err(super::handed_over(reason, reason, failure))
        }
        Err(Stop::Refused(Refusal::NotNative(reason))) if started => Err(refused_late(reason)),
        result => result,
    }
}

/// A refusal that comes once output is written, as an error.
fn refused_late(reason: super::NotNative) -> Stop {
    decode_error(coreav_decode::Error::new(
        coreav_decode::ErrorKind::InvalidData,
        reason.message,
    ))
}

fn decode(
    command: &Command,
    stream: usize,
    encoder: VideoEncoder,
    report: &Report,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    started: &Arc<AtomicBool>,
) -> Result<serde_json::Value, Stop> {
    #[cfg(not(feature = "input-capture"))]
    if capture.is_some() {
        return Err(unsupported("image capture is not enabled in this build"));
    }
    let mut source = BufferedSource::new(
        FileSource::open(Path::new(&command.input)).map_err(WriteFailure::from)?,
    );
    let mut options = ThumbnailOptions::at(Rational::from_int(0));
    options.stream = Some(stream);
    let video = coreav_thumbnail::video_stream(&mut source, &options)
        .map_err(|e| source_error(crate::thumbnail::failure(e)))?;
    if !video.warnings.is_empty() {
        return Err(unsupported("a video stream with ambiguous packet timing"));
    }
    let stated = stated_rate(&video);
    let guessed_rate = report.guessed_rates.contains(&stream);
    let listed = report.streams.get(stream);
    let real = listed.and_then(Stream::r_frame_rate);
    let decoded_rate = listed.and_then(|s| s.decoded_rate(real, stated));
    // How long FFmpeg takes a split frame to last changes within the stream
    // when its rate isn't the listed one.
    let unknown_rate = guessed_rate || (split_into_frames(&video) && decoded_rate != real);
    // Even times then show the rate.
    let decoded_rate = decoded_rate.filter(|_| !unknown_rate);
    let each_once = (unknown_rate && times_rate(&video)?.is_none()) || checked(times_lost(&video))?;
    let (source_rate, rate) = validate(command, &video, decoded_rate)?;
    if raw_rgb(command).is_some() && video.orientation.is_none() && !command.noautorotate {
        return Err(unsupported(
            "raw RGB from video shown at an angle that is not a quarter turn",
        ));
    }
    if command.muxer == Muxer::Yuv4mpeg
        && video.orientation.is_none()
        && !command.noautorotate
        && track_turn(&mut source, &video) != 0
    {
        return Err(unsupported(
            "YUV4MPEG from a turned track in a movie shown at another angle",
        ));
    }
    if command.muxer == Muxer::Yuv4mpeg
        && report.streams.get(stream).is_none_or(|s| {
            !s.entries.iter().any(|(key, value)| {
                *key == "field_order" && matches!(value, Value::Str(s) if s == "progressive")
            })
        })
    {
        return Err(unsupported("YUV4MPEG without known progressive frames"));
    }
    let shown = video.orientation.unwrap_or_default();
    let yuv4mpeg = command.muxer == Muxer::Yuv4mpeg;
    let needed = shown.swaps_sides()
        || video.orientation.is_none()
        || command.encoding.size.is_some()
        || yuv4mpeg;
    let own_turn = if command.noautorotate || !needed {
        Orientation::UPRIGHT
    } else {
        Orientation::clockwise((track_turn(&mut source, &video) / 90) as u8)
    };
    let turned = !command.noautorotate && !(shown.is_upright() && own_turn.is_upright());
    let delayed = video
        .packets
        .iter()
        .filter(|p| p.presented)
        .min_by_key(|p| p.pts)
        .and_then(|p| p.time)
        .is_some_and(|time| time.num != 0);
    if command.frames.rate.is_some() && delayed {
        return Err(unsupported(
            "frame-rate selection with a delayed video start",
        ));
    }
    let start = decoded_start(report, &video);
    let start_pts = report.streams.get(stream).and_then(Stream::start_pts);
    let delay = report.streams.get(stream).and_then(reordering).unwrap_or(0);
    let limits = &options.isobmff_limits;
    let from = sought(command, report, stream, &video, &mut source, start, limits);
    let mut from = checked(from)?;
    from.read_leading(&video, &mut source, options.decode_limits.max_packet_bytes);
    let times = checked(frame_times(
        &video,
        start,
        start_pts,
        source_rate,
        stated,
        each_once,
        &from,
    ))?
    .ok_or_else(|| unsupported("a video without known presentation times"))?;
    let (input, output) = checked(windows(command, video.time_base))?;
    let span = checked(output_span(command))?;
    let mut pacer = checked(Pacer::new(
        video.time_base,
        rate,
        input,
        output,
        span,
        report.streams.len() == 1,
    ))?;
    if each_once {
        pacer.write_each_once();
    }
    if video.container == Container::Matroska {
        pacer.keep_early();
    }
    let skipped = skipped_leading(&video, &mut source, options.decode_limits.max_packet_bytes);
    let mut left_out = BTreeMap::new();
    let unread = video.packets.iter().take(from.first);
    for packet in unread.filter(|p| p.presented) {
        *left_out.entry(packet.pts).or_default() += 1;
    }
    let choice = Choice {
        times,
        left_out,
        believed: Believed::new(video.container, &video.packets, &from, skipped, delay),
        pacer,
        limit: command.frames.limit,
        count: 0,
        any: false,
    };
    // Without the window, which would read far more than is looked at.
    let mut file = source.into_inner();
    let coded = if video.orientation == Some(Orientation::UPRIGHT) && !command.noautorotate {
        coded_orientation(&video, &mut file, choice.clone(), &from)?
    } else {
        Orientation::UPRIGHT
    };
    let this = std::env::current_exe().ok();
    let image_pipe = command.muxer == Muxer::Image2Pipe;
    let threads = command
        .encoding
        .threads
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    #[cfg(feature = "transcode")]
    let time = super::encode_limit()?;
    #[cfg(feature = "transcode")]
    let clock = time.clock().cloned();
    #[cfg(not(feature = "transcode"))]
    let clock = None;
    // Conversion to RGB takes every picture's own matrix and range.
    let to_rgb = encoder != VideoEncoder::Rawvideo || raw_rgb(command).is_some();
    // For raw output FFmpeg as the decoder converts pictures itself, but from
    // the start of the file and not from the keyframe of an input seek, and it
    // doesn't know a matrix or range that only the container states.
    let first = video.read_start(&mut file, 0).unwrap_or_default();
    let initial = video.opening_color(&mut file, delay == 0);
    let applied = video.color_after(&first, initial);
    let codec = video.stream.codec;
    let from_container = (first.color).is_some_and(|own| container_states(codec, own, applied));
    let as_coded = to_rgb || from.first > 0 || from_container;
    let backends = crate::thumbnail::backends(
        this.as_deref(),
        threads,
        false,
        as_coded,
        clock,
        strict_safe,
    );
    let one_thumbnail = options.decode_limits.max_decoded_bytes;
    #[cfg(feature = "transcode")]
    raise_limits(
        &mut options.decode_limits,
        video.packets.len(),
        video.stream.width.zip(video.stream.height),
    );
    let failed =
        |e| source_error(backends.explain(WriteFailure::Rejected(Failure::VideoDecode(e))));
    let open = |limits: &coreav_decode::Limits| {
        coreav_decode::open(&video.stream, &options.policy, limits, &backends.list())
    };
    // Before the checks, which need to know who turns the pictures. What they
    // refuse is refused also where no decoder opens.
    #[cfg_attr(not(feature = "transcode"), allow(unused_mut))]
    let mut opened = open(&options.decode_limits);
    #[cfg(feature = "transcode")]
    if let (Muxer::Image2, Ok(first)) = (command.muxer, &opened) {
        let (info, limits) = (first.decoder.info(), &options.decode_limits);
        let go_on = |read| time.go_on(read);
        let raised = limits_of_larger_pictures(&video, &mut file, info, limits, go_on);
        if let Some(limits) = raised.map_err(failed)? {
            opened = open(&limits);
        }
    }
    let turns = |opened: &coreav_decode::Opened| opened.decoder.info().turns_frames();
    let coded = if opened.as_ref().is_ok_and(turns) {
        Orientation::UPRIGHT
    } else {
        coded
    };
    if command.muxer != Muxer::Image2 {
        check_starts(command, &video, &mut file, choice.clone(), &from, coded)?;
    }
    source = BufferedSource::new(file);
    if image_pipe {
        if let Some(placed) = choice.clone().placed(&video)? {
            fits_decoded_bytes(&video, &placed, &options.decode_limits)?;
        }
    }
    let decoder = opened.map_err(failed)?.decoder;
    #[cfg(feature = "transcode")]
    time.moved();
    #[cfg(feature = "transcode")]
    let decoder = coreav_transcode::progress::followed(decoder, &time);
    #[cfg(all(test, feature = "native-h264"))]
    let time = tests::limit_of_the_look(time);
    #[cfg(feature = "transcode")]
    let go_on = |read| time.go_on(read);
    #[cfg(not(feature = "transcode"))]
    let go_on = |_| Ok(());
    // Image files are scaled to one size instead.
    let decoder = if command.muxer == Muxer::Image2 {
        decoder
    } else {
        video
            .cut(&mut source, decoder, None, go_on)
            .map_err(failed)?
    };
    let mut decoder = Decoding::new(decoder, video.packets.len(), one_thumbnail);
    let converted = decoder.inner.info().fell_back() && !as_coded;
    if !converted {
        decoder.follow_colors(&video, from.first, initial);
    }
    #[cfg_attr(not(feature = "input-capture"), allow(unused_mut))]
    let mut output = Output::new(command, started);
    #[cfg(feature = "input-capture")]
    {
        output.capture = capture.map(super::image_capture::Recorder::new);
    }
    let threads = image_threads(command, encoder, capture.is_some());
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let (width, height) = (video.stream.width, video.stream.height);
    let pixels = u64::from(width.unwrap_or(0)).saturating_mul(height.unwrap_or(0).into());
    let mut run = Run {
        command,
        stream: &video.stream,
        recolors: !to_rgb,
        converted,
        tags: Tags::default(),
        pixels: None,
        target: None,
        encoder,
        pixel_aspect: video.pixel_aspect,
        orientation: if command.noautorotate {
            Orientation::UPRIGHT
        } else {
            (video.orientation)
                .filter(|orientation| !orientation.is_upright())
                .unwrap_or(coded)
        },
        own_turn,
        other_angle: video.orientation.is_none(),
        listed: listed.filter(|_| turned || !coded.is_upright()),
        choice,
        rate,
        last: None,
        images: InOrder::new(Image::encoded, threads, WAITING_IMAGES),
        pictures: Arc::default(),
        times: VecDeque::new(),
        output: writer(
            output,
            writes_apart(command, encoder, capture.is_some(), threads, pixels, cpus),
            threads > 0,
        ),
        shape: None,
        input_shape: None,
        decoded: None,
        size: None,
        stretch: (1, 1),
    };
    let given = give_frames(&video, &mut source, &mut decoder, &options, &mut run);
    run.after_images(given)?;
    drop(decoder);
    run.finish()?;
    let written = checked(run.output.output())?;
    if command.muxer != Muxer::Image2 {
        let empty =
            written.continuous.is_none() || (from.unsure.is_some() && run.choice.count == 0);
        if command.muxer == Muxer::Yuv4mpeg && empty {
            return Err(unsupported("YUV4MPEG output without a selected frame"));
        }
        if command.muxer == Muxer::Image2Pipe && run.choice.count == 0 {
            return Err(unsupported("image2pipe output without an image"));
        }
        if command.muxer == Muxer::Image2Pipe {
            written.start()?;
        }
        let output = match written.continuous.take() {
            Some(output) => output,
            None => Continuous::open(command)?,
        };
        output.finish()?;
    }
    command.reported.add(&backends);
    let summary = serde_json::json!({"frames": run.choice.count});
    #[cfg(feature = "input-capture")]
    if let Some(capture) = written.capture.take() {
        capture.finish()?;
        return Ok(serde_json::json!({"frames": run.choice.count, "image_capture_stream": stream}));
    }
    Ok(summary)
}

/// Gives every frame of `video` that `run` needs to it.
fn give_frames<S: Source>(
    video: &VideoStream,
    source: &mut S,
    decoder: &mut Decoding,
    options: &ThumbnailOptions,
    run: &mut Run<'_>,
) -> Result<(), Stop> {
    let mut pending = decoder.queue(options.decode_limits.max_pending_bytes / 4);
    let mut progress = Instant::now();
    let mut unread = None;
    for (index, packet) in video.packets.iter().enumerate() {
        if run.complete() {
            break;
        }
        while let Some(queue) = pending.as_mut().filter(|queue| queue.full()) {
            if run.complete() {
                break;
            }
            match decoder.receive()? {
                Some(frame) => {
                    decoder.give(run, frame)?;
                    queue.retire();
                    progress = Instant::now();
                }
                None if progress.elapsed() >= Duration::from_secs(5) => {
                    queue.clear();
                    progress = Instant::now();
                }
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        if run.complete() {
            break;
        }
        let read = video.read_packet(source, index, options.decode_limits.max_packet_bytes);
        let data = match read {
            Ok(data) => {
                decoder.note_color(video, source, index);
                data
            }
            Err(error) => {
                unread = Some(image_error(error));
                break;
            }
        };
        decoder
            .inner
            .send_packet(&Packet {
                data: &data,
                pts: Some(packet.pts),
                dts: packet.dts,
                keyframe: packet.keyframe,
                discard: !packet.presented,
            })
            .map_err(decode_error)?;
        if let Some(queue) = &mut pending {
            queue.sent(data.len());
        }
        while let Some(frame) = decoder.receive()? {
            if let Some(queue) = &mut pending {
                queue.retire();
            }
            progress = Instant::now();
            decoder.give(run, frame)?;
            if run.complete() {
                break;
            }
        }
    }
    while !run.complete() {
        let Some(frame) = decoder.settled()? else {
            break;
        };
        decoder.give(run, frame)?;
    }
    if !run.complete() {
        if let Some(stop) = unread {
            return Err(stop);
        }
        decoder.inner.send_eof().map_err(decode_error)?;
        while let Some(frame) = decoder.receive()? {
            decoder.give(run, frame)?;
            if run.complete() {
                break;
            }
        }
    }
    Ok(())
}

/// Where FFmpeg starts to decode, and so which packets give a frame.
#[derive(Default)]
struct Start {
    first: usize,
    /// Pictures shown before the one of `first` that can be decoded from it.
    decodable: BTreeSet<usize>,
    /// When something else may decide where FFmpeg starts, the packet that the
    /// decode times point to. `first` is then the file's first one.
    unsure: Option<usize>,
}

impl Start {
    /// Whether FFmpeg writes the frame of packet `index`. Those shown before
    /// the first one reference pictures that weren't read, but for the
    /// `decodable` ones.
    fn gives(&self, packets: &[StreamPacket], index: usize) -> bool {
        let pts = |index: usize| packets.get(index).map(|p| p.pts);
        self.first == 0
            || index >= self.first
                && (pts(index) >= pts(self.first) || self.decodable.contains(&index))
    }

    fn read_leading<S: Source>(&mut self, video: &VideoStream, source: &mut S, max: u64) {
        if self.first > 0 {
            self.decodable = (self.first.saturating_add(1)..)
                .zip(leading(video, source, self.first, max))
                .filter(|(_, kind)| *kind == Leading::Decodable)
                .map(|(index, _)| index)
                .collect();
        }
    }
}

/// Up to about this packet, FFmpeg may have read a fragment while it opened the
/// file, and then goes by the fragment's own times instead of the index's. In 17
/// files with an index, the last one it had read started at packet 20.
const READ_AHEAD: usize = 24;

/// Where FFmpeg starts to decode for `-ss` before `-i`
/// (`docs/design/frame-output.md`, "Where an input seek starts").
fn sought<S: Source>(
    command: &Command,
    report: &Report,
    stream: usize,
    video: &VideoStream,
    source: &mut S,
    file_start: Rational,
    limits: &coreav_isobmff::Limits,
) -> Option<Start> {
    let Some(seek) = command.input_seek else {
        return Some(Start::default());
    };
    let listed = report.streams.get(stream);
    let reordered = listed.and_then(reordering).is_some_and(|delay| delay > 0);
    let decoded =
        |indexed: &[IndexedRange]| first_decoded(seek, video, file_start, reordered, indexed);
    let packets = &video.packets;
    let videos = (report.streams.iter()).filter(|s| s.kind == StreamKind::Video && !s.attached_pic);
    let on_a_frame = video
        .presentation
        .as_ref()
        .is_none_or(|edit| packets.iter().any(|p| p.pts == edit.start));
    let earliest = packets.iter().map(|p| p.pts).min();
    let known = videos.count() == 1
        && (raw_rgb(command).is_none() || report.streams.len() == 1)
        && on_a_frame
        && packets.first().map(|p| p.pts) == earliest;
    let indexed = if !known {
        None
    } else if video.container == Container::Matroska {
        Some(Vec::new())
    } else {
        let track = listed.and_then(Stream::track_id);
        // Reading the packets has reported what is wrong with the file.
        let ranges = track.and_then(|track| indexed_ranges(source, track, limits).ok()?);
        ranges.filter(|ranges| {
            let mut early = packets.iter().take(READ_AHEAD);
            early.all(|p| IndexedRange::holding(ranges, p.offset).is_none())
        })
    };
    if let Some(indexed) = indexed {
        let first = decoded(&indexed)?;
        let start = video.read_start(source, first);
        if first == 0 || start.is_ok_and(|start| !start.gradual) {
            return Some(Start {
                first,
                ..Start::default()
            });
        }
    }
    Some(Start {
        unsure: Some(if seek.num > 0 { decoded(&[])? } else { 0 }),
        ..Start::default()
    })
}

/// The last sync sample that the time asked has reached, which counts from the
/// file's start. FFmpeg finds the `indexed` parts of the file by the times of a
/// segment index.
fn first_decoded(
    seek: Rational,
    video: &VideoStream,
    file_start: Rational,
    reordered: bool,
    indexed: &[IndexedRange],
) -> Option<usize> {
    let micros = |time| ticks(time, Rational::new(1, 1_000_000)?);
    let matroska = video.container == Container::Matroska;
    let earlier = if matroska && reordered {
        SEEK_EARLIER
    } else {
        0
    };
    let target = (micros(seek)?.checked_add(micros(file_start)?)?).checked_sub(earlier)?;
    let target = ticks(Rational::new(target, 1_000_000)?, video.time_base)?;
    // FFmpeg counts an edit's decode times from its first shown sample.
    let shown = video.presentation.as_ref().and_then(|edit| {
        let mut packets = video.packets.iter();
        Some((edit, packets.find(|p| p.presented && p.pts >= edit.start)?))
    });
    let (shift, index_shift) = match shown {
        Some((edit, packet)) => {
            let time = ticks(packet.time?.checked_add(file_start)?, video.time_base)?;
            let since = i128::from(packet.pts).checked_sub(edit.start.into())?;
            let decoded = i128::from(packet.dts?);
            (
                time.checked_sub(since)?.checked_sub(decoded)?,
                i128::from(edit.start).checked_sub(decoded)?,
            )
        }
        None => (0, 0),
    };
    let found = |packet: &StreamPacket| {
        let range = IndexedRange::holding(indexed, packet.offset);
        range.is_none_or(|range| {
            let time = ticks(range.time, video.time_base);
            time.and_then(|time| time.checked_add(index_shift))
                .is_some_and(|time| time <= target)
        })
    };
    let reached = |packet: &StreamPacket| {
        let time = if matroska {
            Some(packet.pts)
        } else {
            packet.dts
        };
        let time = time.and_then(|time| i128::from(time).checked_add(shift));
        packet.keyframe && time.is_some_and(|time| time <= target) && found(packet)
    };
    Some(video.packets.iter().rposition(reached).unwrap_or(0))
}

/// How many bytes of the first images of a pipe wait in memory, so that FFmpeg
/// can still take over a file that turns out to be damaged.
const HELD_IMAGES: usize = 64 << 20;

/// Refuses an image pipe whose frames could reach the limit of decoded bytes:
/// FFmpeg has none, and can't take over once an image is written.
fn fits_decoded_bytes(
    video: &VideoStream,
    placed: &Placed,
    limits: &coreav_decode::Limits,
) -> Result<(), Stop> {
    let last = (video.packets.iter()).rposition(|p| p.presented && p.pts <= placed.last);
    let frames = last.map_or(0, |last| last as u64 + 1);
    let declared = video.stream.width.zip(video.stream.height);
    let area = |size: Option<(u32, u32)>| size.map(|(w, h)| u64::from(w) * u64::from(h));
    let pixels = area(declared).max(area(video.configured_start().size));
    let pixels = pixels.unwrap_or(limits.max_pixels).saturating_mul(frames);
    // Six bytes a pixel: 4:4:4 of 16 bits.
    if pixels.saturating_mul(6) > limits.max_decoded_bytes {
        return Err(unsupported("an image pipe of a video this long"));
    }
    Ok(())
}

/// Refuses, before any output, what the first bytes of the sync samples
/// already show that the conversion or the output can't follow: pictures of
/// several sizes or pixel formats, and for raw RGB a matrix that FFmpeg
/// doesn't convert, a turn or mirror that the coded data asks for and that
/// isn't in `followed`, parameter sets that disagree, or a seek past which
/// FFmpeg may write fewer frames.
/// FFmpeg scales and converts every picture as the first one it decodes, also
/// when `-ss` leaves that one out. After a change it counts a `-t` before `-i`
/// anew, also where a picture with a message for its turn comes before one
/// without.
fn check_starts<S: Source>(
    command: &Command,
    video: &VideoStream,
    source: &mut S,
    choice: Choice,
    from: &Start,
    followed: Orientation,
) -> Result<(), Stop> {
    let Some(placed) = choice.placed(video)? else {
        return Ok(());
    };
    let counts = |packet: &StreamPacket| packet.presented && packet.pts <= placed.last;
    let end = video.packets.iter().rposition(counts).map_or(0, |i| i + 1);
    let colours = raw_rgb(command).is_some();
    let first = from.unsure.unwrap_or(from.first);
    // The first frame written is shown before the one FFmpeg starts at.
    let left_out = |packet: &StreamPacket| first > 0 && placed.first < packet.pts;
    if colours && from.unsure.is_some() && video.packets.get(first).is_some_and(left_out) {
        return Err(unsupported(
            "raw RGB from before the keyframe that the seek starts at",
        ));
    }
    if colours && !followed.is_upright() && placed.input_ended {
        return Err(unsupported(
            "raw RGB of an input's first seconds from video that states its own turn",
        ));
    }
    let disagrees = || unsupported("raw RGB from video whose parameter sets disagree");
    let mut now = video.configured_start();
    if colours && now.disagrees {
        return Err(disagrees());
    }
    let (mut size, mut format) = (None, None);
    for (index, packet) in video.packets.iter().enumerate().take(end).skip(first) {
        if packet.keyframe {
            // Decoding reaches a sample that can't be read, and reports it.
            let Ok(start) = video.read_start(source, index) else {
                return Ok(());
            };
            if colours
                && start.orientation.is_some()
                && followed.is_upright()
                && !command.noautorotate
            {
                return Err(unsupported("raw RGB from video that states its own turn"));
            }
            if colours && start.disagrees {
                return Err(disagrees());
            }
            now.size = start.size.or(now.size);
            now.format = start.format.or(now.format);
            now.color = now.color.map(|before| video.color_after(&start, before));
            let converted = (now.format.zip(now.color))
                .is_none_or(|(format, color)| converted_by_ffmpeg(format, &color));
            if colours && !converted {
                return Err(unsupported("raw RGB from this colour matrix"));
            }
        }
        if !counts(packet) {
            continue;
        }
        let changed = changes(&mut size, now.size) | changes(&mut format, now.format);
        if changed && (packet.pts >= placed.first || placed.input_ended) {
            return Err(unsupported("raw video whose size or pixel format changes"));
        }
    }
    Ok(())
}

/// How the messages in the coded data ask to show the frames that `choice`
/// places.
fn coded_orientation<S: Source>(
    video: &VideoStream,
    source: &mut S,
    choice: Choice,
    from: &Start,
) -> Result<Orientation, Stop> {
    let Some(placed) = choice.placed(video)? else {
        return Ok(Orientation::UPRIGHT);
    };
    let shown_at = |index: usize| {
        let packet = video.packets.get(index).filter(|p| p.presented)?;
        from.gives(&video.packets, index).then_some(packet.pts)
    };
    let last = (video.packets.iter()).rposition(|p| p.presented && p.pts <= placed.last);
    let first = from.unsure.unwrap_or(from.first);
    let range = first..last.map_or(first, |last| last + 1);
    Ok(video.coded_orientation(source, range, shown_at, || true))
}

/// Whether `now` is known and differs from the `first` one that was.
fn changes<T: Copy + PartialEq>(first: &mut Option<T>, now: Option<T>) -> bool {
    now.is_some_and(|now| *first.get_or_insert(now) != now)
}

/// The frames from the first to the last that a [`Choice`] places, by their
/// timestamps.
struct Placed {
    first: i64,
    last: i64,
    /// The `-t` or `-to` before `-i` left out a frame after them.
    input_ended: bool,
}

/// Which decoded frames the output holds, and how often.
#[derive(Clone)]
struct Choice {
    times: FrameTimes,
    /// How many frames of each timestamp come from before the keyframe that
    /// the seek starts at. A damaged offset can give one a later time.
    left_out: BTreeMap<i64, u64>,
    believed: Believed,
    pacer: Pacer,
    limit: Option<u64>,
    count: u64,
    /// A frame was placed before.
    any: bool,
}

impl Choice {
    fn complete(&self) -> bool {
        self.limit.is_some_and(|limit| self.count >= limit) || self.pacer.done()
    }

    /// Whether FFmpeg decodes the frame of `pts` too, also to leave it out.
    fn decodes(&self, pts: i64) -> bool {
        self.times.contains_key(&pts)
    }

    /// How often to write the frame placed before the one of `pts` again,
    /// and then that one. `None` leaves it out.
    fn place(&mut self, pts: i64) -> Result<Option<Writes>, Stop> {
        if let Some(count) = self.left_out.get_mut(&pts).filter(|count| **count > 0) {
            *count -= 1;
            return Ok(None);
        }
        let Some(times) = self.times.get_mut(&pts) else {
            return Ok(None);
        };
        let next = if times.len() > 1 {
            times.pop_front()
        } else {
            times.front().copied()
        };
        let Some(mut time) = next else {
            return Ok(None);
        };
        let believed = self.believed.take(pts);
        let correction = checked(i128::from(believed).checked_sub(i128::from(pts)))?;
        time.start = checked(time.start.checked_add(correction))?;
        let Some(writes) = checked(self.pacer.take(time.start, time.duration))? else {
            return Ok(None);
        };
        // The first frame also stands for the time before it.
        let previous = if self.any { writes.previous } else { 0 };
        self.any = true;
        Ok(Some(Writes {
            number: writes.number,
            previous,
            current: (writes.previous.saturating_sub(previous)).saturating_add(writes.current),
        }))
    }

    /// The frames that are placed, if every packet that is presented gives
    /// its frame.
    fn placed(mut self, video: &VideoStream) -> Result<Option<Placed>, Stop> {
        let mut shown: Vec<i64> = (video.packets.iter())
            .filter(|p| p.presented)
            .map(|p| p.pts)
            .collect();
        shown.sort_unstable();
        let mut range = None;
        for pts in shown {
            if self.complete() {
                break;
            }
            if let Some(writes) = self.place(pts)? {
                let count = writes.previous.saturating_add(writes.current);
                self.count = self.count.saturating_add(count);
                let (first, _) = range.unwrap_or((pts, pts));
                range = Some((first, pts));
            }
        }
        Ok(range.map(|(first, last)| Placed {
            first,
            last,
            input_ended: self.pacer.input_ended(),
        }))
    }
}

/// The packed colours that raw video asks for, if any.
fn raw_rgb(command: &Command) -> Option<Rgb> {
    if command.muxer != Muxer::Rawvideo {
        return None;
    }
    match command.encoding.pixel_format.as_deref() {
        Some("rgb24") => Some(Rgb::Rgb24),
        Some("bgr24") => Some(Rgb::Bgr24),
        _ => None,
    }
}

/// The colours of a picture, and the width and height of a pixel in H.264.
type Tags = (ColorInfo, Option<(u16, u16)>);

struct Run<'a> {
    command: &'a Command,
    stream: &'a coreav_decode::StreamConfig,
    /// Whether frames get the matrix and range of the first.
    recolors: bool,
    /// Whether the decoder has converted them.
    converted: bool,
    /// The colours of the frame decoded last, and the shape of its pixels.
    tags: Tags,
    /// The shape of the pixels of the frame that is taken next.
    pixels: Option<(u16, u16)>,
    /// The matrix and range that FFmpeg converts every frame to: those of the
    /// first decoded frame, or the first ones stated after it.
    target: Option<ColorInfo>,
    encoder: VideoEncoder,
    pixel_aspect: Option<(u64, u64)>,
    orientation: Orientation,
    /// The turn without a mirror that the track itself states, for raw video
    /// that can't be shown in `orientation`. Set where that can happen.
    own_turn: Orientation,
    /// The file shows the pictures at an angle other than a quarter turn.
    other_angle: bool,
    /// The stream as `ffprobe` lists it, when the file states a turn. FFmpeg
    /// takes the header of YUV4MPEG2 from it.
    listed: Option<&'a Stream>,
    choice: Choice,
    rate: Rational,
    last: Option<Last>,
    images: InOrder<Image, Result<Encoded, Stop>>,
    /// Keeps the RGB pictures of written images for the next ones.
    pictures: Arc<Pool>,
    /// How often to write each of `images`, and its bytes.
    times: VecDeque<(u64, u64)>,
    output: Writer<Output, Repeated, Stop>,
    shape: Option<(u32, u32, PixelFormat)>,
    input_shape: Option<(u32, u32, PixelFormat)>,
    /// The shape of the frame decoded last, also of one left out.
    decoded: Option<(u32, u32, PixelFormat)>,
    /// The size of the first decoded frame, turned. FFmpeg scales every image
    /// to it, also when `-ss` leaves that frame out.
    size: Option<(u32, u32)>,
    /// How much wider the pixels of the first image became by scaling it.
    stretch: (u64, u64),
}

/// An image to write, or none for the one written last, and how often.
type Repeated = (Option<Encoded>, u64);

/// Where the images go.
struct Output {
    command: Command,
    /// The image written last, which may be written again.
    written: Option<Encoded>,
    /// How many images are written.
    count: u64,
    header: Option<String>,
    continuous: Option<Continuous>,
    /// Whether an image pipe got its first byte.
    started: Arc<AtomicBool>,
    /// The first images of a pipe, up to [`HELD_IMAGES`], as long as FFmpeg can
    /// still take over.
    held: Vec<u8>,
    /// How long writes to one file or pipe took.
    clock: Arc<Clock>,
    #[cfg(feature = "input-capture")]
    capture: Option<super::image_capture::Recorder>,
}

impl Run<'_> {
    fn complete(&self) -> bool {
        self.choice.complete()
    }

    fn take(&mut self, frame: Frame) -> Result<(), Stop> {
        let taken = self.take_frame(frame);
        self.after_images(taken)
    }

    /// `result`, an error only once the images before it are written, or the
    /// error of one of those.
    fn after_images(&mut self, result: Result<(), Stop>) -> Result<(), Stop> {
        let result = match result {
            Err(stop) => self.write_images(true).and(Err(stop)),
            result => result,
        };
        self.kept_from_ffmpeg(result)
    }

    /// `result`, but no refusal once output is written: FFmpeg must not
    /// start the command again.
    fn kept_from_ffmpeg(&mut self, result: Result<(), Stop>) -> Result<(), Stop> {
        let written = |output: &mut Output| {
            if output.command.muxer == Muxer::Image2Pipe {
                output.started.load(Ordering::Relaxed)
            } else {
                output.count > 0
            }
        };
        match result {
            Err(Stop::Refused(Refusal::NotNative(reason)))
                if self.output.output().is_none_or(written) =>
            {
                Err(refused_late(reason))
            }
            result => result,
        }
    }

    fn take_frame(&mut self, frame: Frame) -> Result<(), Stop> {
        let written = self.output.check();
        self.unless_failed(written)?;
        if self.complete() {
            return Ok(());
        }
        let pts = frame.pts.ok_or_else(|| {
            decode_error(coreav_decode::Error::new(
                coreav_decode::ErrorKind::InvalidData,
                "a decoded frame without a presentation timestamp",
            ))
        })?;
        let mut colors = None;
        if self.choice.decodes(pts) {
            let (width, height) = (frame.width(), frame.height());
            let shape = (width, height, frame.format());
            if self.decoded.replace(shape).is_some_and(|old| old != shape) {
                self.choice.pacer.restart_input();
            }
            self.size.get_or_insert(if self.orientation.swaps_sides() {
                (height, width)
            } else {
                (width, height)
            });
            colors = self.follow_tags(&frame);
        }
        let Some(writes) = self.choice.place(pts)? else {
            return Ok(());
        };
        self.write_last(writes.previous)?;
        self.last = Some(Last::Decoded(frame, colors));
        self.write_last(writes.current)
    }

    /// The colours of `frame` and those that FFmpeg converts it to.
    fn follow_tags(&mut self, frame: &Frame) -> Option<[ColorInfo; 2]> {
        if !self.recolors {
            return None;
        }
        let (codec, (before, shape)) = (self.stream.codec, self.tags);
        let mut now = frame.color;
        let target = self.target.get_or_insert(now);
        if matches!(target.matrix, None | Some(2)) {
            target.matrix = now.matrix;
        }
        target.full_range = target.full_range.or(now.full_range);
        // FFmpeg misses this change of 8-bit H.264 if nothing else changes.
        let matrix = |color: ColorInfo| color.matrix.filter(|matrix| *matrix != 2);
        let missed = codec == coreav_decode::Codec::H264
            && frame.format().depth() == 8
            && matrix(before) == matrix(now)
            && shape == self.pixels
            && (before.full_range, now.full_range) == (Some(true), Some(false))
            && !Picture::recolors(frame.format(), &before, target);
        if missed {
            now = before;
        }
        self.tags = (now, self.pixels);
        Some([if self.converted { *target } else { now }, *target])
    }

    /// Repeats the last frame where FFmpeg does at the end of the input.
    fn finish(&mut self) -> Result<(), Stop> {
        if self.last.is_none() {
            return Ok(());
        }
        let written = checked(self.choice.pacer.finish()).and_then(|times| self.write_last(times));
        self.after_images(written)?;
        // A frame shown too briefly to be written still gives the header, but
        // FFmpeg refuses an output that `-to` ends where it starts.
        let ends_at_start =
            self.command.duration.is_none() && checked(output_span(self.command))?.1 == Some(0);
        let empty = self.choice.count == 0 && !ends_at_start;
        if self.command.muxer == Muxer::Yuv4mpeg && empty {
            if let Some(Last::Decoded(frame, colors)) = self.last.take() {
                self.prepare(frame, colors)?;
                let mut output = Continuous::open(self.command)?;
                let written = checked(self.output.output())?;
                output.write(written.header.take().unwrap_or_default().as_bytes())?;
                written.continuous = Some(output);
            }
        }
        let written = self.write_images(true);
        self.kept_from_ffmpeg(written)
    }

    /// Writes the last frame `times` times, once the images before it are
    /// written. It is converted and encoded once.
    fn write_last(&mut self, times: u64) -> Result<(), Stop> {
        let more = (self.choice.limit).map_or(u64::MAX, |n| n.saturating_sub(self.choice.count));
        let times = times.min(more);
        if times == 0 {
            return Ok(());
        }
        match self.last.take() {
            Some(Last::Decoded(frame, colors)) => {
                let image = self.prepare(frame, colors)?;
                let bytes = image.bytes();
                if image.color.is_some() {
                    let (width, height) = (image.picture.width(), image.picture.height());
                    let slots = usize::try_from(WAITING_IMAGES / bytes.max(1)).unwrap_or(1);
                    (self.pictures).configure(
                        width,
                        height,
                        PixelFormat::Rgb24,
                        WAITING_IMAGES,
                        slots,
                    );
                    self.pictures.pending(0);
                }
                while self.images.full(bytes, self.output.held()) {
                    if !self.write_first(true)? {
                        let written = self.output.wait();
                        self.unless_failed(written)?;
                    }
                }
                self.images.give(image, bytes);
                self.times.push_back((times, bytes));
            }
            Some(Last::Given) => match self.times.back_mut() {
                Some((more, _)) => *more = more.saturating_add(times),
                None => {
                    let written = self.output.give((None, times), 0);
                    self.unless_failed(written)?;
                }
            },
            None => return Ok(()),
        }
        self.last = Some(Last::Given);
        self.choice.count = self.choice.count.saturating_add(times);
        self.write_images(false)
    }

    /// Gives the images that are ready to the output, or writes `all` that
    /// wait.
    fn write_images(&mut self, all: bool) -> Result<(), Stop> {
        // An image made on this thread waits in no other place.
        let here = self.images.runs_here();
        while (all || here || self.output.has_room()) && self.write_first(all)? {}
        if all {
            let written = self.output.settle();
            return self.unless_failed(written);
        }
        Ok(())
    }

    /// Gives the first image that waits to the output, if any, or without
    /// `wait` if it is ready. After an error none waits.
    fn write_first(&mut self, wait: bool) -> Result<bool, Stop> {
        let Some(image) = self.images.take(wait) else {
            return Ok(false);
        };
        let (times, bytes) = self.times.pop_front().unwrap_or_default();
        let failed = || Failure::Invalid("an image thread failed");
        let image = image.unwrap_or_else(|| Err(Stop::Failed(WriteFailure::Rejected(failed()))));
        let written = match image {
            Ok(image) => self.output.give((Some(image), times), bytes),
            // An image before it may still wait or fail.
            Err(stop) => self.output.settle().and(Err(stop)),
        };
        self.unless_failed(written).map(|()| true)
    }

    /// `written`, and after an error no image waits.
    fn unless_failed(&mut self, written: Result<(), Stop>) -> Result<(), Stop> {
        if written.is_err() {
            self.images.clear();
            self.times.clear();
        }
        written
    }

    /// Checks `frame` and says what its image holds, before most of the work
    /// on its samples. `colors` are its own and those to convert it to.
    fn prepare(&mut self, mut frame: Frame, colors: Option<[ColorInfo; 2]>) -> Result<Image, Stop> {
        let input_shape = (frame.width(), frame.height(), frame.format());
        let raw = self.encoder == VideoEncoder::Rawvideo;
        if raw && self.input_shape.is_some_and(|old| old != input_shape) {
            return Err(decode_error(coreav_decode::Error::new(
                coreav_decode::ErrorKind::InvalidData,
                "video dimensions or pixel format changed",
            )));
        }
        self.input_shape = Some(input_shape);
        frame.color =
            coreav_thumbnail::frame_color(self.stream.codec, frame.color, self.stream.color);
        let mut picture = frame.pixels.into_cpu().map_err(frame_error)?;
        if let Some([own, target]) = &colors {
            if Picture::recolors(picture.format(), own, target) {
                picture = picture.recolored(own, target).map_err(frame_error)?;
            }
            frame.color.full_range = target.full_range.or(frame.color.full_range);
        }
        let raw_rgb = raw_rgb(self.command);
        let content = match self.encoder {
            VideoEncoder::Png => Content::Png(None),
            VideoEncoder::Bmp => Content::Bmp,
            VideoEncoder::Rawvideo if raw_rgb == Some(Rgb::Bgr24) => Content::BlueFirst,
            VideoEncoder::Rawvideo => Content::Samples,
        };
        let format = picture.format();
        let mono = matches!(
            format,
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                ..
            }
        );
        let color = match content {
            Content::Png(_)
                if matches!(
                    format,
                    PixelFormat::Rgb24
                        | PixelFormat::Rgba
                        | PixelFormat::Yuv {
                            chroma: Chroma::Mono,
                            depth: 8 | 16
                        }
                ) =>
            {
                None
            }
            Content::Samples if raw_rgb.is_none() => None,
            _ if format.depth() > 8 => {
                return Err(unsupported("high-bit-depth colour image conversion"));
            }
            _ if raw_rgb.is_some() && !converted_by_ffmpeg(format, &frame.color) => {
                return Err(unsupported("raw RGB from this colour matrix"));
            }
            // FFmpeg keeps grey samples as they are, in any stated range.
            _ if mono => Some(ColorInfo {
                full_range: Some(true),
                ..ColorInfo::default()
            }),
            _ => Some(frame.color),
        };
        // 4:2:2 on its side has no pixel format here, and raw video isn't
        // scaled. FFmpeg converts and scales it.
        let cs422 = matches!(
            format,
            PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                ..
            }
        );
        let sideways = self.orientation.swaps_sides() && cs422;
        let asked = |by: Orientation| {
            let (width, height) = (picture.width(), picture.height());
            let size = if by.swaps_sides() {
                format!("{height}x{width}")
            } else {
                format!("{width}x{height}")
            };
            (self.command.encoding.size.as_ref()).is_none_or(|asked| *asked == size)
        };
        // With a size, FFmpeg changes the chroma of 4:2:2 on its side before it
        // converts the colours.
        let sized = self.command.encoding.size.is_some();
        if raw_rgb.is_some() && sideways && sized && self.orientation != self.own_turn {
            return Err(unsupported("a size for the colours of 4:2:2 on its side"));
        }
        if color.is_none()
            && self.other_angle
            && self.own_turn.swaps_sides()
            && (cs422 || !asked(self.own_turn))
        {
            return Err(unsupported("a turned track in a movie at another angle"));
        }
        // YUV4MPEG2 takes only pictures that this leaves as stored.
        let taken = self.command.muxer != Muxer::Yuv4mpeg || self.own_turn.is_upright();
        let instead = sideways || !asked(self.orientation) && asked(self.own_turn);
        if color.is_none() && taken && instead {
            self.orientation = self.own_turn;
            self.listed = None;
        }
        let mut image = Image {
            picture,
            orientation: self.orientation,
            color,
            size: None,
            content,
            threads: self.images.runs_here() && !one_thread(self.command),
            pictures: Arc::clone(&self.pictures),
        };
        if !raw {
            let (own_width, own_height) = image.turned();
            let (width, height) = self.size.unwrap_or((own_width, own_height));
            image.size = self.size;
            // Scaling the first image changes the shape of its pixels, which
            // FFmpeg then states in every image.
            if self.shape.is_none() {
                self.stretch = (
                    u64::from(own_width) * u64::from(height),
                    u64::from(own_height) * u64::from(width),
                );
            }
            if let Content::Png(aspect) = &mut image.content {
                *aspect = self.aspect();
            }
        }
        let shape = image.shape();
        if let Some(size) = &self.command.encoding.size {
            if *size != format!("{}x{}", shape.0, shape.1) {
                return Err(unsupported("scaling of raw video"));
            }
        }
        let name = match self.encoder {
            VideoEncoder::Bmp => "bgr24".to_owned(),
            VideoEncoder::Rawvideo if raw_rgb == Some(Rgb::Bgr24) => "bgr24".to_owned(),
            VideoEncoder::Png
                if shape.2
                    == (PixelFormat::Yuv {
                        chroma: Chroma::Mono,
                        depth: 16,
                    }) =>
            {
                "gray16be".to_owned()
            }
            _ => pixel_name(shape.2),
        };
        if self
            .command
            .encoding
            .pixel_format
            .as_ref()
            .is_some_and(|s| *s != name)
        {
            return Err(unsupported("a pixel format that requires conversion"));
        }
        if self.shape.is_some_and(|old| old != shape) {
            return Err(Stop::Failed(WriteFailure::Rejected(Failure::Invalid(
                "video dimensions or pixel format changed",
            ))));
        }
        if self.shape.is_none() && self.command.muxer == Muxer::Yuv4mpeg {
            let header = self.y4m(shape, &frame.color)?;
            // It still is here: no image was given to it.
            checked(self.output.output())?.header = Some(header);
        }
        self.shape = Some(shape);
        #[cfg(feature = "input-capture")]
        if let Some(capture) = self.output.output().and_then(|o| o.capture.as_mut()) {
            let (pts, time) = frame
                .pts
                .and_then(|pts| Some((pts, self.choice.times.get(&pts)?.front()?.shown)))
                .ok_or_else(|| unsupported("a video without known presentation times"))?;
            image.convert(RgbLayout::Rgb)?;
            capture.picture(
                &image.picture,
                pts,
                time,
                pixel_name(input_shape.2),
                &frame.color,
            )?;
        }
        Ok(image)
    }

    fn y4m(
        &self,
        (width, height, format): (u32, u32, PixelFormat),
        color: &ColorInfo,
    ) -> Result<String, Stop> {
        let chroma = match format {
            PixelFormat::Yuv {
                chroma: Chroma::Cs420,
                depth: 8,
            } => match color.chroma_location {
                None | Some(ChromaLocation::Left) => "420mpeg2",
                Some(ChromaLocation::Center) => "420jpeg",
                _ => return Err(unsupported("YUV4MPEG with this chroma location")),
            },
            PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 8,
            } => "422",
            PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 8,
            } => "444",
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 8,
            } => "mono",
            _ => return Err(unsupported("a pixel format outside 8-bit planar YUV4MPEG")),
        };
        let mut chroma = chroma.to_owned();
        let (mut a, mut b) = self.aspect().unwrap_or((0, 0));
        if let Some(listed) = self.listed {
            if chroma.starts_with("420") {
                let location = listed.entries.iter().find_map(|(key, value)| match value {
                    Value::Str(text) if *key == "chroma_location" => Some(text.as_str()),
                    Value::Unset(text) if *key == "chroma_location" => Some(*text),
                    _ => None,
                });
                let codec = self.stream.codec;
                let jpeg =
                    matches!(codec, Codec::H264 | Codec::Hevc) && color.full_range == Some(true);
                chroma = match location {
                    _ if jpeg => "420jpeg",
                    Some("left") => "420mpeg2",
                    Some("center" | "unspecified") => "420jpeg",
                    _ => return Err(unsupported("turned YUV4MPEG with this chroma location")),
                }
                .to_owned();
            }
            (a, b) = super::shape(listed).unwrap_or((0, 0));
            if self.orientation.swaps_sides() {
                (a, b) = (b, a);
            }
            if chroma != "mono" {
                chroma = format!("{chroma} XYSCSS={}", chroma.to_uppercase());
            }
        }
        let range = match color.full_range {
            Some(true) => " XCOLORRANGE=FULL",
            Some(false) => " XCOLORRANGE=LIMITED",
            None => "",
        };
        Ok(format!(
            "YUV4MPEG2 W{} H{} F{}:{} Ip A{a}:{b} C{chroma}{range}\n",
            width, height, self.rate.num, self.rate.den
        ))
    }

    fn aspect(&self) -> Option<(u64, u64)> {
        let (a, b) = self.pixel_aspect?;
        let (a, b) = if self.orientation.swaps_sides() {
            (b, a)
        } else {
            (a, b)
        };
        let (wide, high) = self.stretch;
        if wide == high {
            return Some((a, b));
        }
        let across = i128::from(a).checked_mul(i128::from(wide))?;
        let ratio = Rational::new(across, b.checked_mul(high)?)?;
        let most = i32::MAX.unsigned_abs();
        let side = |side: u32| (side <= most).then_some(u64::from(side));
        Some((
            side(u32::try_from(ratio.num).ok()?)?,
            side(u32::try_from(ratio.den).ok()?)?,
        ))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Rgb {
    Rgb24,
    Bgr24,
}

/// Whether FFmpeg converts these planes to RGB with the matrix they state.
/// It refuses YCgCo and the matrices of ITU-T H.273 above 9, and needs none
/// for grey samples.
fn converted_by_ffmpeg(format: PixelFormat, color: &ColorInfo) -> bool {
    let whole = match format {
        PixelFormat::Yuv {
            chroma: Chroma::Mono,
            ..
        } => return true,
        PixelFormat::Yuv { chroma, .. } => chroma == Chroma::Cs444,
        PixelFormat::Gbr { .. } => true,
        _ => false,
    };
    match color.matrix {
        // The planes are green, blue and red, which FFmpeg copies.
        Some(0) => whole && color.full_range == Some(true),
        None | Some(1 | 2 | 4..=7 | 9) => true,
        _ => false,
    }
}

fn pixel_name(format: PixelFormat) -> String {
    match format {
        PixelFormat::Rgb24 => "rgb24".into(),
        PixelFormat::Rgba => "rgba".into(),
        PixelFormat::Yuv {
            chroma: Chroma::Mono,
            depth: 8,
        } => "gray".into(),
        PixelFormat::Yuv {
            chroma: Chroma::Mono,
            depth,
        } => format!("gray{depth}le"),
        PixelFormat::Yuv { chroma, depth } => {
            let base = match chroma {
                Chroma::Cs420 => "yuv420p",
                Chroma::Cs422 => "yuv422p",
                Chroma::Cs444 => "yuv444p",
                Chroma::Mono => "gray",
            };
            if depth == 8 {
                base.into()
            } else {
                format!("{base}{depth}le")
            }
        }
        PixelFormat::Gbr { depth: 8 } => "gbrp".into(),
        PixelFormat::Gbr { depth } => format!("gbrp{depth}le"),
        PixelFormat::SemiPlanar { depth: 8 } => "nv12".into(),
        PixelFormat::SemiPlanar { depth } => format!("p0{depth}le"),
    }
}

/// The last frame taken, kept because it may be written again: decoded
/// until its image is given to [`Run::images`].
enum Last {
    /// With its colours and those to convert it to.
    Decoded(Frame, Option<[ColorInfo; 2]>),
    Given,
}

/// The most bytes that the pictures of the waiting images may take, as
/// [`Image::bytes`] counts them. A larger image waits alone.
const WAITING_IMAGES: u64 = 512 << 20;

/// How many threads make images. None when there is nothing to do at once,
/// and then the thread that decodes makes them.
fn image_threads(command: &Command, encoder: VideoEncoder, captured: bool) -> usize {
    let as_decoded = encoder == VideoEncoder::Rawvideo && raw_rgb(command).is_none();
    if captured || as_decoded || command.frames.limit == Some(1) || one_thread(command) {
        return 0;
    }
    let asked = command.encoding.threads.as_deref();
    let threads = (asked.and_then(|n| n.parse().ok()))
        .filter(|n| *n != 0)
        .or_else(|| std::thread::available_parallelism().ok().map(usize::from))
        .unwrap_or(1);
    if threads == 1 { 0 } else { threads.min(16) }
}

/// The fewest bytes of an image that go to a file or pipe with all others from
/// a thread of its own. With smaller ones the change between threads costs more
/// than it gains.
const LARGE_IMAGE: u64 = 1_500_000;

/// Whether a thread of its own writes the images, of `pixels` each: not when
/// there is one image, a capture or one thread for all the work, nor when it
/// gains nothing. A PNG file takes far longer to make than to write.
fn writes_apart(
    command: &Command,
    encoder: VideoEncoder,
    captured: bool,
    image_threads: usize,
    pixels: u64,
    cpus: usize,
) -> bool {
    let several = !captured && command.frames.limit != Some(1) && !one_thread(command);
    let quick = encoder != VideoEncoder::Png;
    // Samples written as decoded, at 8 bits in 4:2:0, take the decoder's thread
    // little time.
    let (bytes, busy) = if image_threads == 0 {
        (pixels.saturating_mul(3) / 2, 2)
    } else {
        (pixels.saturating_mul(3), 1)
    };
    several && quick && cpus > busy && (command.muxer == Muxer::Image2 || bytes >= LARGE_IMAGE)
}

fn one_thread(command: &Command) -> bool {
    let asked = command.encoding.threads.as_deref();
    asked.is_some_and(|n| n.parse() == Ok(1))
}

/// An image to make from a decoded picture, on any thread.
struct Image {
    picture: Picture,
    orientation: Orientation,
    /// What the samples mean, where they become RGB.
    color: Option<ColorInfo>,
    /// The size to scale the turned picture to, if not its own.
    size: Option<(u32, u32)>,
    content: Content,
    /// Whether the conversion of a large picture may start threads.
    threads: bool,
    pictures: Arc<Pool>,
}

enum Content {
    /// With a pixel width-to-height ratio.
    Png(Option<(u64, u64)>),
    Bmp,
    /// The samples as they are, planes packed.
    Samples,
    /// RGB samples with each pixel's blue byte first.
    BlueFirst,
}

impl Image {
    /// The size and format of the picture turned and converted.
    fn shape(&self) -> (u32, u32, PixelFormat) {
        let format = match self.color {
            Some(_) => PixelFormat::Rgb24,
            None => self.picture.format(),
        };
        let (width, height) = self.size.unwrap_or(self.turned());
        (width, height, format)
    }

    /// The size of the picture turned.
    fn turned(&self) -> (u32, u32) {
        let (width, height) = (self.picture.width(), self.picture.height());
        if self.orientation.swaps_sides() {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// About what the picture, its RGB samples and the image take, or more
    /// where the picture is scaled.
    fn bytes(&self) -> u64 {
        let own = self.turned();
        let size = self.size.unwrap_or(own);
        let pixels = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
        if size == own {
            pixels(own).saturating_mul(8)
        } else {
            pixels(own).max(pixels(size)).saturating_mul(24)
        }
    }

    /// Turns the picture and converts it to RGB where it must be, laid out as
    /// `wanted` where that takes no second pass. Returns how RGB samples lie.
    fn convert(&mut self, wanted: RgbLayout) -> Result<RgbLayout, Stop> {
        let orientation = std::mem::take(&mut self.orientation);
        let color = self.color.take();
        // A quarter turn of 4:2:2 would need chroma between samples.
        let turned_last = color.is_some()
            && orientation.swaps_sides()
            && matches!(
                self.picture.format(),
                PixelFormat::Yuv {
                    chroma: Chroma::Cs422,
                    ..
                }
            );
        if !orientation.is_upright() && !turned_last {
            self.picture = self.picture.oriented(orientation).map_err(frame_error)?;
        }
        let mut layout = RgbLayout::Rgb;
        let own = (self.picture.width(), self.picture.height());
        let size = (self.size)
            .map(|(width, height)| {
                if turned_last {
                    (height, width)
                } else {
                    (width, height)
                }
            })
            .filter(|size| *size != own);
        if let Some(((width, height), mut color)) = size.zip(color) {
            // FFmpeg turns 4:2:2 first. Its chroma then has the full width.
            let chroma = if turned_last {
                color.chroma_location = Some(ChromaLocation::Center);
                ChromaUpsampling::Full
            } else {
                ChromaUpsampling::FfmpegCompatible
            };
            self.picture = self
                .picture
                .resize_to_rgb_with_parallelism(
                    width,
                    height,
                    Filter::Bicubic,
                    &color,
                    chroma,
                    self.threads,
                )
                .map_err(frame_error)?;
        } else if let Some(color) = color {
            let (width, height) = own;
            // A bitmap's rows of other widths need padding.
            if !turned_last && (wanted != RgbLayout::Bitmap || width % 4 == 0) {
                layout = wanted;
            }
            let mut rgb = (self.pictures)
                .take(width, height, PixelFormat::Rgb24)
                .map_err(decode_error)?;
            if !self.picture.unscaled_to_rgb(&color, layout, &mut rgb) {
                layout = RgbLayout::Rgb;
                rgb = self
                    .picture
                    .resize_to_rgb_with_parallelism(
                        width,
                        height,
                        Filter::Bicubic,
                        &color,
                        ChromaUpsampling::FfmpegCompatible,
                        self.threads,
                    )
                    .map_err(frame_error)?;
            }
            self.picture = rgb;
        }
        if turned_last {
            self.picture = self.picture.oriented(orientation).map_err(frame_error)?;
        }
        let own = (self.picture.width(), self.picture.height());
        if let Some((width, height)) = self.size.filter(|size| *size != own) {
            let siting = match self.picture.format() {
                PixelFormat::Yuv { .. } => ChromaSiting::FfmpegCompatible,
                _ => ChromaSiting::Location(None),
            };
            self.picture = (self.picture)
                .resize_with(width, height, Filter::Bicubic, siting)
                .map_err(frame_error)?;
        }
        Ok(layout)
    }

    fn encoded(mut self) -> Result<Encoded, Stop> {
        let layout = self.convert(match self.content {
            Content::Bmp => RgbLayout::Bitmap,
            Content::BlueFirst => RgbLayout::Bgr,
            Content::Png(_) | Content::Samples => RgbLayout::Rgb,
        })?;
        let mut picture = self.picture;
        Ok(match self.content {
            Content::Png(aspect) => Encoded::Bytes(
                coreav_thumbnail::encode_png_with_aspect(&picture, aspect).map_err(image_error)?,
            ),
            Content::Bmp => {
                let headers = if layout == RgbLayout::Bitmap {
                    coreav_thumbnail::bmp_headers(&picture)
                } else {
                    coreav_thumbnail::encode_bmp_in_place(&mut picture)
                };
                match headers.map_err(image_error)? {
                    Some(headers) => Encoded::Bmp(headers, picture),
                    None => {
                        Encoded::Bytes(coreav_thumbnail::encode_bmp(&picture).map_err(image_error)?)
                    }
                }
            }
            Content::BlueFirst if layout == RgbLayout::Rgb => {
                let mut y = 0;
                while let Some(row) = picture.row_mut(0, y) {
                    row.chunks_exact_mut(3).for_each(<[u8]>::reverse);
                    y += 1;
                }
                Encoded::Raw(picture)
            }
            Content::Samples | Content::BlueFirst => Encoded::Raw(picture),
        })
    }
}

enum Encoded {
    Bytes(Vec<u8>),
    /// The headers of a bitmap and the samples that follow them.
    Bmp([u8; 54], Picture),
    Raw(Picture),
}

impl Encoded {
    /// How many bytes [`Self::write`] writes.
    fn len(&self) -> usize {
        let samples = |picture: &Picture| {
            (0..picture.planes().len())
                .filter_map(|plane| picture.plane_rows(plane))
                .fold(0usize, |sum, (rows, bytes)| {
                    sum.saturating_add(rows.saturating_mul(bytes))
                })
        };
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Bmp(headers, picture) => headers.len().saturating_add(samples(picture)),
            Self::Raw(picture) => samples(picture),
        }
    }

    fn write<E>(&self, mut write: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        match self {
            Self::Bytes(bytes) => write(bytes),
            Self::Bmp(headers, picture) => {
                write(headers)?;
                write_samples(picture, write)
            }
            Self::Raw(picture) => write_samples(picture, write),
        }
    }
}

fn write_samples<E>(
    picture: &Picture,
    mut write: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    for (index, plane) in picture.planes().iter().enumerate() {
        if let Some((rows, bytes)) = picture.plane_rows(index) {
            if plane.stride() == bytes {
                if let Some(packed) = plane.data().get(..rows.saturating_mul(bytes)) {
                    write(packed)?;
                    continue;
                }
            }
            for row in picture.rows(index) {
                write(row)?;
            }
        }
    }
    Ok(())
}

impl Output {
    fn new(command: &Command, started: &Arc<AtomicBool>) -> Self {
        Self {
            command: command.clone(),
            written: None,
            count: 0,
            header: None,
            continuous: None,
            started: Arc::clone(started),
            held: Vec::new(),
            clock: Arc::default(),
            #[cfg(feature = "input-capture")]
            capture: None,
        }
    }

    fn write(&mut self, (image, times): Repeated) -> Result<(), Stop> {
        let last = self.written.take();
        let Some(image) = image.or(last) else {
            return Ok(());
        };
        for _ in 0..times {
            self.write_image(&image)?;
            self.count += 1;
        }
        self.written = Some(image);
        Ok(())
    }

    fn write_image(&mut self, image: &Encoded) -> Result<(), Stop> {
        if self.command.muxer == Muxer::Image2 {
            let path = if self.command.frames.update {
                PathBuf::from(&self.command.output)
            } else if let Some(pattern) = Pattern::parse(&self.command.output) {
                PathBuf::from(
                    pattern.name(
                        usize::try_from(self.count + 1)
                            .map_err(|_| unsupported("too many image files"))?,
                    ),
                )
            } else if self.count == 0 {
                PathBuf::from(&self.command.output)
            } else {
                return Err(Refusal::Usage(
                    "An image sequence needs a %d pattern, -update 1 or -frames:v 1.".into(),
                )
                .into());
            };
            let force = if self.command.frames.update && self.count != 0 {
                if let Some(why) = output::refuse(Path::new(&self.command.input), &path, true) {
                    return Err(Refusal::Usage(why).into());
                }
                true
            } else {
                check_placed_output(&self.command, &path)?
            };
            output::to_file(&path, force, |out| {
                image.write(|chunk| out.write_all(chunk).map_err(|e| WriteFailure::output(&e)))
            })?;
            #[cfg(feature = "input-capture")]
            if let Some(capture) = &mut self.capture {
                capture.output(&path)?;
            }
        } else {
            if self.command.muxer == Muxer::Image2Pipe && !self.started.load(Ordering::Relaxed) {
                let room = HELD_IMAGES.saturating_sub(self.held.len());
                if image.len() <= room {
                    return image.write(|chunk| {
                        self.held.extend_from_slice(chunk);
                        Ok(())
                    });
                }
            }
            let clock = Arc::clone(&self.clock);
            clock.during(|| self.write_on(image))?;
        }
        Ok(())
    }

    fn write_on(&mut self, image: &Encoded) -> Result<(), Stop> {
        self.start()?;
        if let Some(output) = &mut self.continuous {
            if let Some(header) = self.header.take() {
                output.write(header.as_bytes())?;
            }
            if self.command.muxer == Muxer::Yuv4mpeg {
                output.write(b"FRAME\n")?;
            }
            image.write(|chunk| output.write(chunk))?;
        }
        Ok(())
    }

    /// Opens the output and writes the images held back from it. From here on
    /// FFmpeg can't take over.
    fn start(&mut self) -> Result<(), Stop> {
        if self.continuous.is_none() {
            self.continuous = Some(Continuous::open(&self.command)?);
        }
        self.started.store(true, Ordering::Relaxed);
        let held = std::mem::take(&mut self.held);
        match &mut self.continuous {
            Some(output) if !held.is_empty() => output.write(&held),
            _ => Ok(()),
        }
    }
}

fn writer(output: Output, apart: bool, ahead: bool) -> Writer<Output, Repeated, Stop> {
    let clock = Arc::clone(&output.clock);
    Writer::new(output, Output::write, apart, ahead, clock)
}

struct Continuous {
    writer: Option<Sink>,
    temporary: PathBuf,
    path: PathBuf,
    force: bool,
}

enum Sink {
    File(BufWriter<File>),
    Stdout(BufWriter<Box<dyn Write + Send>>),
}

#[cfg(feature = "transcode")]
fn raise_limits(limits: &mut coreav_decode::Limits, packets: usize, size: Option<(u32, u32)>) {
    limits.timeout = super::ENCODE_LIMIT;
    limits.max_decoded_bytes = coreav_transcode::pipeline::decoded_bytes_cap(
        limits,
        packets,
        size.filter(|&(w, h)| w > 0 && h > 0),
    );
}

/// The limits for image files of a video whose later pictures are larger than
/// the container states, if they are higher than `limits`: those that the
/// largest size would get. A sandboxed decoder keeps its own.
#[cfg(feature = "transcode")]
fn limits_of_larger_pictures<S: Source>(
    video: &VideoStream,
    source: &mut S,
    decoder: &coreav_decode::DecoderInfo,
    limits: &coreav_decode::Limits,
    go_on: impl Fn(bool) -> Result<(), coreav_decode::Error>,
) -> Result<Option<coreav_decode::Limits>, coreav_decode::Error> {
    if decoder.isolation != Isolation::InProcess {
        return Ok(None);
    }
    let mut raised = limits.clone();
    let largest = video.largest_size(source, go_on)?;
    raise_limits(&mut raised, video.packets.len(), largest);
    Ok((raised.max_decoded_bytes > limits.max_decoded_bytes).then_some(raised))
}

/// Whether only the container states the matrix or range in `applied`, where the
/// video itself states `own`. HEVC without a range is limited whatever the
/// container says (ITU-T H.265, E.3.1).
fn container_states(codec: Codec, own: ColorInfo, applied: ColorInfo) -> bool {
    let unstated = |color: ColorInfo| matches!(color.matrix, None | Some(2));
    let ranged = own.full_range.is_none() && applied.full_range.is_some();
    codec != Codec::Hevc && ranged || unstated(own) && !unstated(applied)
}

/// Whether a decoder states with each picture what its parameter sets do. FFmpeg
/// names the colours of the first picture for all of them.
fn states_colors(codec: Codec, decoder: &coreav_decode::DecoderInfo) -> bool {
    codec == Codec::H264 && !decoder.fell_back()
}

/// The decoder of a whole stream, which may give more than its first limit
/// of decoded bytes only as long as it gives at most a frame a packet.
struct Decoding {
    inner: Box<dyn Decoder>,
    /// Whether packets can wait for the decoder: one in this process has
    /// decoded a packet when `send_packet` returns.
    queues: bool,
    packets: usize,
    frames: usize,
    bytes: u64,
    unconditional: u64,
    format: Option<PixelFormat>,
    /// The colours that FFmpeg applies to the pictures shown at these times.
    colors: Option<BTreeMap<i64, Tags>>,
    /// The colours before the first sync sample states any.
    initial: ColorInfo,
    /// The colours until a sync sample states others.
    tags: Tags,
    /// The packet that FFmpeg starts to decode at, where no other has stated any.
    first: usize,
    /// As [`states_colors`] says.
    states: bool,
}

impl Decoding {
    fn new(inner: Box<dyn Decoder>, packets: usize, unconditional: u64) -> Self {
        Self {
            queues: inner.info().isolation == Isolation::Sandboxed,
            inner,
            packets,
            frames: 0,
            bytes: 0,
            unconditional,
            format: None,
            colors: None,
            initial: ColorInfo::default(),
            tags: Tags::default(),
            first: 0,
            states: false,
        }
    }

    /// Gives every frame the matrix and range that FFmpeg applies to it, which
    /// decodes from packet `first` on and starts with the colours `initial`.
    fn follow_colors(&mut self, video: &VideoStream, first: usize, initial: ColorInfo) {
        self.colors = Some(BTreeMap::new());
        self.initial = initial;
        self.tags = (initial, None);
        self.first = first;
        self.states = states_colors(video.stream.codec, self.inner.info());
    }

    /// Notes the colours of the picture of packet `index`, which is about to be
    /// decoded.
    fn note_color<S: Source>(&mut self, video: &VideoStream, source: &mut S, index: usize) {
        let Some((colors, packet)) = self.colors.as_mut().zip(video.packets.get(index)) else {
            return;
        };
        if index == self.first {
            self.tags = (self.initial, None);
        }
        if packet.keyframe {
            // Decoding reports a sample that can't be read.
            let start = video.read_start(source, index).unwrap_or_default();
            self.tags.0 = video.color_after(&start, self.tags.0);
            if start.color.is_some() {
                self.tags.1 = start.pixel_aspect;
            }
        }
        if packet.presented {
            colors.insert(packet.pts, self.tags);
        }
    }

    /// What the coded data states for `frame`.
    fn stated(&self, frame: &Frame) -> Option<Tags> {
        let (all, pts) = self.colors.as_ref().zip(frame.pts)?;
        all.get(&pts).copied()
    }

    fn queue(&self, budget: u64) -> Option<PacketQueue> {
        self.queues.then(|| PacketQueue {
            sizes: VecDeque::new(),
            bytes: 0,
            budget,
        })
    }

    /// Gives `run` a frame. The time in which nobody reads a pipe doesn't
    /// count toward the decoder's deadline.
    fn give(&mut self, run: &mut Run<'_>, frame: Frame) -> Result<(), Stop> {
        run.pixels = self.stated(&frame).and_then(|(_, pixels)| pixels);
        let (mut frame, mut taken) = (Some(frame), Ok(()));
        self.inner.hold(&mut || {
            let before = run.output.waited();
            if let Some(frame) = frame.take() {
                taken = run.take(frame);
            }
            run.output.waited().saturating_sub(before)
        });
        taken
    }

    /// [`Decoder::settled_frame`], within the limits.
    fn settled(&mut self) -> Result<Option<Frame>, Stop> {
        self.inner.settle().map_err(decode_error)?;
        self.receive()
    }

    fn receive(&mut self) -> Result<Option<Frame>, Stop> {
        let Some(mut frame) = self.inner.receive_frame().map_err(decode_error)? else {
            return Ok(None);
        };
        if let Some((color, _)) = self.stated(&frame) {
            if !self.states || frame.color.matrix.is_none() {
                frame.color.matrix = color.matrix;
            }
            if !self.states || frame.color.full_range.is_none() {
                frame.color.full_range = color.full_range.or(frame.color.full_range);
            }
        }
        let (width, height, format) = (frame.width(), frame.height(), frame.format());
        // FFmpeg as the decoder names the new format but keeps writing the first.
        let changed = self.format.replace(format).is_some_and(|old| old != format);
        if changed && self.inner.info().fell_back() {
            if format.depth() > 8 {
                return Err(unsupported("high-bit-depth colour image conversion"));
            }
            return Err(decode_error(coreav_decode::Error::new(
                coreav_decode::ErrorKind::InvalidData,
                "video dimensions or pixel format changed",
            )));
        }
        for plane in 0..format.plane_count() {
            let rows = format
                .plane_size(plane, width, height)
                .map(|(_, rows)| rows);
            let row = format.row_bytes(plane, width, height);
            let bytes = rows
                .zip(row.and_then(|n| u64::try_from(n).ok()))
                .map_or(u64::MAX, |(rows, row)| u64::from(rows).saturating_mul(row));
            self.bytes = self.bytes.saturating_add(bytes);
        }
        self.frames = self.frames.saturating_add(1);
        if self.frames > self.packets && self.bytes > self.unconditional {
            return Err(decode_error(coreav_decode::Error::new(
                coreav_decode::ErrorKind::Limit,
                "the frames decoded exceed the packets and the decode limits",
            )));
        }
        Ok(Some(frame))
    }
}

struct PacketQueue {
    sizes: VecDeque<usize>,
    bytes: u64,
    budget: u64,
}

impl PacketQueue {
    fn full(&self) -> bool {
        self.bytes >= self.budget
    }

    fn sent(&mut self, bytes: usize) {
        self.sizes.push_back(bytes);
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    fn retire(&mut self) {
        if let Some(bytes) = self.sizes.pop_front() {
            self.bytes = self
                .bytes
                .saturating_sub(u64::try_from(bytes).unwrap_or(u64::MAX));
        }
    }

    fn clear(&mut self) {
        self.sizes.clear();
        self.bytes = 0;
    }
}

impl Continuous {
    fn open(command: &Command) -> Result<Self, Stop> {
        let path = PathBuf::from(&command.output);
        if super::args::stdout(&command.output) {
            return Ok(Self {
                writer: Some(Sink::Stdout(output::media_stdout())),
                temporary: PathBuf::new(),
                path,
                force: false,
            });
        }
        let force = check_placed_output(command, &path)?;
        let temporary = output::temporary_path(&path);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| WriteFailure::output(&e))?;
        Ok(Self {
            writer: Some(Sink::File(BufWriter::new(file))),
            temporary,
            path,
            force,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Stop> {
        match &mut self.writer {
            Some(Sink::File(file)) => file
                .write_all(bytes)
                .map_err(|e| Stop::Failed(WriteFailure::output(&e))),
            Some(Sink::Stdout(out)) => out
                .write_all(bytes)
                .map_err(|e| Stop::Failed(WriteFailure::Rejected(Failure::io(e)))),
            None => Err(Stop::Failed(WriteFailure::Rejected(Failure::Invalid(
                "output already closed",
            )))),
        }
    }

    fn finish(mut self) -> Result<(), Stop> {
        match self.writer.take() {
            Some(Sink::File(mut file)) => {
                file.flush().map_err(|e| WriteFailure::output(&e))?;
                drop(file);
                output::place(&self.temporary, &self.path, self.force)
                    .map_err(|e| WriteFailure::output(&e))?;
            }
            Some(Sink::Stdout(mut out)) => out
                .flush()
                .map_err(|e| WriteFailure::Rejected(Failure::io(e)))?,
            None => {}
        }
        Ok(())
    }
}

impl Drop for Continuous {
    fn drop(&mut self) {
        self.writer.take();
        if !self.temporary.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[cfg(feature = "transcode")]
    #[test]
    fn a_long_video_decodes_under_the_limits_of_an_encode() {
        let one_thumbnail = coreav_decode::Limits::default();
        let mut limits = one_thumbnail.clone();
        raise_limits(&mut limits, 1800, Some((1920, 1080)));
        assert_eq!(limits.timeout, super::super::ENCODE_LIMIT);
        assert!(limits.timeout > one_thumbnail.timeout);
        let minute = 1800 * 1920 * 1080 * 3 / 2;
        assert!(one_thumbnail.max_decoded_bytes < minute);
        assert!(limits.max_decoded_bytes >= minute);
        assert_eq!(limits.max_frame_bytes, one_thumbnail.max_frame_bytes);
        assert_eq!(limits.max_pending_bytes, one_thumbnail.max_pending_bytes);
    }

    #[cfg(feature = "transcode")]
    #[allow(clippy::unwrap_used)]
    #[test]
    fn larger_pictures_than_the_container_states_raise_the_limits_of_an_own_decoder() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/six-images/h264.mp4");
        let mut source = BufferedSource::new(FileSource::open(&path).unwrap());
        let options = ThumbnailOptions::at(Rational::from_int(0));
        let mut video = coreav_thumbnail::video_stream(&mut source, &options).unwrap();
        // The pictures are 64x64.
        (video.stream.width, video.stream.height) = (Some(16), Some(16));
        let later = video.packets.last().copied().unwrap();
        video.packets.resize(400_000, later);
        let mut limits = options.decode_limits;
        raise_limits(&mut limits, video.packets.len(), Some((16, 16)));
        let mut raised = |isolation, limits: &coreav_decode::Limits| {
            let decoder = coreav_decode::DecoderInfo {
                backend: coreav_decode::BackendKind::Native,
                isolation,
                decoder: "test".into(),
            };
            limits_of_larger_pictures(&video, &mut source, &decoder, limits, |_| Ok(())).unwrap()
        };
        let higher = raised(Isolation::InProcess, &limits).unwrap();
        assert_eq!(higher.max_decoded_bytes, 400_000 * 64 * 64 * 6);
        assert!(raised(Isolation::InProcess, &higher).is_none());
        assert!(raised(Isolation::Sandboxed, &limits).is_none());
    }

    /// How many frames an encode at 25 fps writes for ten source frames, a gap
    /// of `gap` frames after the fifth, and whether one of them is left out.
    #[cfg(feature = "transcode")]
    #[allow(clippy::unwrap_used)]
    fn filled(gap: i128, limit: Option<u64>) -> (Option<u64>, bool) {
        let (time_base, rate) = (Rational::new(1, 25).unwrap(), Rational::from_int(25));
        let window = Window::default();
        let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
        let shown = (0..10_i128).map(|n| {
            let start = if n < 5 { n } else { n + gap };
            Some((usize::try_from(n).unwrap(), start, 1))
        });
        let shown = shown.collect::<Vec<_>>().into_iter();
        let places = Places::of(&mut pacer, shown, 10, limit, Some(MAX_REPEATED));
        let written = places.map(|places| {
            let places = places.frames.iter().flatten();
            places.map(|place| u64::from(place.times)).sum()
        });
        (written, pacer.skipped())
    }

    #[test]
    #[cfg(feature = "transcode")]
    fn a_million_frames_fill_a_gap_and_one_more_does_not() {
        assert_eq!(filled(1_000_000, None), (Some(1_000_010), false));
        assert_eq!(filled(1_000_001, None), (None, false));
        // `-frames:v` ends the output before it takes too many.
        assert_eq!(filled(1_000_001, Some(20)), (Some(20), false));
        assert_eq!(filled(1_000_001, Some(1_000_010)), (Some(1_000_010), false));
        assert_eq!(filled(1_000_001, Some(1_000_011)), (None, false));
        // FFmpeg leaves the frames after such a gap out.
        assert_eq!(filled(3_250_000, None), (Some(5), true));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn raw_writes_packed_planes_without_padding_or_staging() {
        for stride in [6, 8] {
            let mut pixels = vec![255; stride + 6];
            pixels
                .get_mut(..6)
                .unwrap()
                .copy_from_slice(&[1, 2, 3, 4, 5, 6]);
            pixels
                .get_mut(stride..)
                .unwrap()
                .copy_from_slice(&[7, 8, 9, 10, 11, 12]);
            let picture = Picture::new(
                2,
                2,
                PixelFormat::Rgb24,
                vec![coreav_frame::Plane::new(pixels, stride)],
            )
            .unwrap();
            let mut actual = Vec::new();
            let raw = Encoded::Raw(picture.clone());
            let Encoded::Raw(picture) = &raw else {
                unreachable!()
            };
            raw.write(|chunk| {
                assert!(picture.planes().iter().any(|plane| {
                    let start = plane.data().as_ptr() as usize;
                    let address = chunk.as_ptr() as usize;
                    address >= start && address + chunk.len() <= start + plane.data().len()
                }));
                actual.extend_from_slice(chunk);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(actual, (1..=12).collect::<Vec<_>>());
            assert_eq!(raw.write(|_| Err("closed pipe")), Err("closed pipe"));
        }
    }

    /// The timestamps believed for frames that a decoder gives back `delay`
    /// packets late, from each packet's timestamp and decode time. The
    /// `skipped` packets after the first give no frame.
    fn believed(packets: &[(i64, i64)], skipped: usize, delay: usize) -> Vec<i64> {
        let packets: Vec<_> = packets
            .iter()
            .map(|&(pts, dts)| StreamPacket {
                offset: 0,
                size: 0,
                pts,
                time: None,
                dts: Some(dts),
                duration: None,
                keyframe: false,
                presented: true,
            })
            .collect();
        let start = Start::default();
        let mut believed = Believed::new(Container::Mp4, &packets, &start, skipped, delay);
        let rest = packets.iter().skip(1).skip(skipped);
        let mut shown: Vec<_> = packets.iter().take(1).chain(rest).map(|p| p.pts).collect();
        if delay > 0 {
            shown.sort_unstable();
        }
        shown.into_iter().map(|pts| believed.take(pts)).collect()
    }

    #[test]
    fn decode_times_replace_timestamps_that_stop_increasing() {
        let jump = [(0, 0), (1, 1), (9, 2), (3, 3), (4, 4)];
        assert_eq!(believed(&jump, 0, 0), [0, 1, 9, 3, 4]);
        let back = [(5, 0), (6, 1), (2, 2), (8, 3), (9, 4)];
        assert_eq!(believed(&back, 0, 0), [5, 6, 2, 3, 4]);
        // Decode times later than their frames count from before 0.
        let repeated = [(0, 0), (3, 0), (1, 1), (0, 2), (2, 3), (4, 4)];
        assert_eq!(believed(&repeated, 0, 2), [0, 0, 1, 2, 3, 4]);
    }

    /// Frames before the packet that decoding starts at, by place or by
    /// time, give nothing and count for nothing.
    #[cfg(feature = "transcode")]
    #[test]
    fn frames_shown_before_the_keyframe_that_starts_an_output_are_found() {
        let packets = |times: &[(i64, bool)]| -> Vec<_> {
            let packet = |&(pts, keyframe)| StreamPacket {
                offset: 0,
                size: 0,
                pts,
                time: None,
                dts: None,
                duration: None,
                keyframe,
                presented: pts >= 0,
            };
            times.iter().map(packet).collect()
        };
        let found = |times: &[(i64, bool)]| {
            [false, true].map(|seek| may_start_before_a_keyframe(&packets(times), seek))
        };
        let closed = [(0, true), (2, false), (1, false), (3, true), (4, false)];
        assert_eq!(found(&closed), [false, false]);
        let open = [(0, true), (1, false), (4, true), (3, false)];
        assert_eq!(found(&open), [false, true]);
        assert_eq!(found(&[(4, true), (3, false), (5, true)]), [true, true]);
        assert_eq!(found(&[(0, true), (-1, false)]), [false, false]);
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn a_rate_is_likely_at_the_largest_denominator() {
        let clock = Some((90_000, 1));
        let judge = |distance: i64, num, listed: Option<_>| {
            let packets: Vec<_> = (0..6)
                .map(|i| StreamPacket {
                    offset: 0,
                    size: 0,
                    pts: i * distance,
                    time: None,
                    dts: None,
                    duration: None,
                    keyframe: true,
                    presented: true,
                })
                .collect();
            let time_base = Rational { num: 1, den: 1000 };
            let den = u32::MAX;
            let rate = coreav_transcode::encoder::FrameRate { num, den };
            let same = Some((u64::from(num), u64::from(den)));
            rate_is_likely(&packets, time_base, rate, listed.or(same))
        };
        let likely = |distance, num| judge(distance, num, None);
        assert!(likely(1000, u32::MAX));
        assert!(!likely(1001, u32::MAX), "more than a second apart");
        assert!(!likely(50, u32::MAX), "one number for all the frames");
        assert!(!likely(1000, u32::MAX - 1), "below one frame a second");
        assert!(judge(250, u32::MAX, clock));
        assert!(!judge(251, u32::MAX, clock), "beside a clock's rate");
    }

    #[test]
    fn decode_times_count_from_where_decoding_starts() {
        let times = [(9, 0), (2, 1), (6, 2), (5, 3), (9, 4), (8, 5)];
        let packets = times.map(|(pts, dts)| StreamPacket {
            offset: 0,
            size: 0,
            pts,
            time: None,
            dts: Some(dts),
            duration: None,
            keyframe: false,
            presented: true,
        });
        let shown = |first, decodable: &[usize]| {
            let start = Start {
                first,
                decodable: decodable.iter().copied().collect(),
                unsure: None,
            };
            let mut believed = Believed::new(Container::Mp4, &packets, &start, 0, 0);
            let given =
                (packets.iter().enumerate()).filter(|(index, _)| start.gives(&packets, *index));
            given.map(|(_, p)| believed.take(p.pts)).collect::<Vec<_>>()
        };
        assert_eq!(shown(0, &[]), [9, 1, 2, 3, 4, 5]);
        assert_eq!(shown(2, &[]), [6, 9, 5]);
        assert_eq!(shown(2, &[3]), [6, 3, 4, 5]);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn geometry_changes_are_checked_only_on_selected_frames() {
        let command = crate::ffmpeg::args::parse(
            &"-i input.mp4 -r 1 -f rawvideo -"
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let original_shape = (2, 2, PixelFormat::Rgb24);
        let stream = coreav_decode::StreamConfig::new(Codec::H264);
        let time_base = Rational::new(1, 5).unwrap();
        let (rate, window) = (command.frames.rate.unwrap(), Window::default());
        let mut pacer = Pacer::new(time_base, rate, window, window, (0, None), true).unwrap();
        assert_eq!(pacer.take(0, 15).unwrap().unwrap().current, 3);
        let time = |start| FrameTime {
            start,
            duration: 1,
            #[cfg(feature = "input-capture")]
            shown: Rational::from_int(0),
        };
        let mut run = Run {
            command: &command,
            stream: &stream,
            recolors: false,
            converted: false,
            tags: Tags::default(),
            pixels: None,
            target: None,
            encoder: VideoEncoder::Rawvideo,
            pixel_aspect: None,
            orientation: Orientation::UPRIGHT,
            own_turn: Orientation::UPRIGHT,
            other_angle: false,
            listed: None,
            choice: Choice {
                times: BTreeMap::from([(0, [time(5)].into()), (1, [time(10)].into())]),
                left_out: BTreeMap::new(),
                believed: Believed::default(),
                pacer,
                limit: None,
                count: 3,
                any: false,
            },
            rate,
            last: None,
            images: InOrder::new(Image::encoded, 0, 0),
            pictures: Arc::default(),
            times: VecDeque::new(),
            output: writer(Output::new(&command, &Arc::default()), false, false),
            shape: Some(original_shape),
            input_shape: Some(original_shape),
            decoded: None,
            size: None,
            stretch: (1, 1),
        };
        let mut frame = Frame {
            pts: Some(0),
            color: ColorInfo::default(),
            pixels: Picture::zeroed(2, 1, PixelFormat::Rgb24).unwrap().into(),
        };
        assert!(run.take(frame.clone()).is_ok());
        assert_eq!(run.choice.count, 3);
        assert_eq!(run.input_shape, Some(original_shape));
        assert!(run.output.output().unwrap().continuous.is_none());
        frame.pts = Some(1);
        assert!(
            matches!(run.take(frame), Err(Stop::Failed(WriteFailure::Rejected(Failure::VideoDecode(error)))) if error.kind == coreav_decode::ErrorKind::InvalidData)
        );
        assert_eq!(run.choice.count, 3);
    }

    /// Runs `work` on a run of `args` that has no frames yet.
    #[allow(clippy::unwrap_used)]
    fn running<T>(
        args: &str,
        encoder: VideoEncoder,
        quarter_turns: u8,
        work: impl FnOnce(&mut Run<'_>) -> T,
    ) -> T {
        let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
        let command = crate::ffmpeg::args::parse(&args).unwrap();
        let stream = coreav_decode::StreamConfig::new(Codec::Vp9);
        let (time_base, window) = (Rational::new(1, 5).unwrap(), Window::default());
        let rate = Rational::from_int(5);
        let mut run = Run {
            command: &command,
            stream: &stream,
            recolors: false,
            converted: false,
            tags: Tags::default(),
            pixels: None,
            target: None,
            encoder,
            pixel_aspect: None,
            orientation: Orientation::clockwise(quarter_turns),
            own_turn: Orientation::clockwise(quarter_turns),
            other_angle: false,
            listed: None,
            choice: Choice {
                times: BTreeMap::new(),
                left_out: BTreeMap::new(),
                believed: Believed::default(),
                pacer: Pacer::new(time_base, rate, window, window, (0, None), true).unwrap(),
                limit: None,
                count: 0,
                any: false,
            },
            rate,
            last: None,
            images: InOrder::new(Image::encoded, 0, 0),
            pictures: Arc::default(),
            times: VecDeque::new(),
            output: writer(Output::new(&command, &Arc::default()), false, false),
            shape: None,
            input_shape: None,
            decoded: None,
            size: None,
            stretch: (1, 1),
        };
        work(&mut run)
    }

    #[test]
    fn only_a_container_states_what_the_decoder_cannot_know() {
        let color = |matrix, full_range| ColorInfo {
            matrix,
            full_range,
            ..ColorInfo::default()
        };
        let limited = color(None, Some(false));
        let stated = color(Some(1), Some(false));
        for (codec, own, applied, expected) in [
            (Codec::H264, color(None, None), limited, true),
            (Codec::Hevc, color(None, None), limited, false),
            (Codec::Hevc, color(Some(1), None), stated, false),
            (Codec::H264, limited, limited, false),
            (Codec::H264, limited, stated, true),
        ] {
            let states = super::container_states(codec, own, applied);
            assert_eq!(states, expected, "{codec:?} {own:?} {applied:?}");
        }
    }

    #[allow(clippy::unwrap_used)]
    #[test]
    fn raw_frames_follow_the_first_matrix_and_range_that_the_video_states() {
        let color = |(matrix, full)| ColorInfo {
            matrix,
            full_range: Some(full),
            ..ColorInfo::default()
        };
        let (tv, pc) = (false, true);
        // The colours that the pictures state, and those they have and get.
        let followed = |codec, depth, stated: &[(Option<u8>, bool)]| {
            let mut stream = coreav_decode::StreamConfig::new(codec);
            stream.color = color(stated.first().copied().unwrap());
            let stream: &_ = Box::leak(Box::new(stream));
            running("-i i.mp4 o.yuv", VideoEncoder::Rawvideo, 0, |run| {
                run.stream = stream;
                run.recolors = true;
                let format = PixelFormat::Yuv {
                    chroma: Chroma::Cs420,
                    depth,
                };
                let follow = |stated: &_| {
                    let frame = Frame {
                        pts: Some(0),
                        color: color(*stated),
                        pixels: Picture::zeroed(16, 16, format).unwrap().into(),
                    };
                    let [own, target] = run.follow_tags(&frame).unwrap();
                    [own, target].map(|c| (c.matrix, c.full_range.unwrap()))
                };
                stated.iter().map(follow).collect::<Vec<_>>()
            })
        };
        let (one, six, open) = (Some(1), Some(6), Some(2));
        let changes = [(one, tv), (six, tv), (one, pc)];
        let all = changes.map(|own| [own, (one, tv)]);
        assert_eq!(followed(Codec::H264, 8, &changes), all);
        // The first matrix stated counts, and the start stays.
        assert_eq!(
            followed(Codec::Vp9, 8, &[(open, tv), (one, tv), (six, tv)]),
            [
                [(open, tv), (open, tv)],
                [(one, tv), (one, tv)],
                [(six, tv), (one, tv)]
            ]
        );
        // FFmpeg misses only this change of 8-bit H.264.
        let limited = [(one, pc), (one, tv), (one, tv)];
        let missed = [[(one, pc), (one, pc)]; 3];
        let seen = [missed[0], [(one, tv), (one, pc)], [(one, tv), (one, pc)]];
        assert_eq!(followed(Codec::H264, 8, &limited), missed);
        assert_eq!(followed(Codec::H264, 10, &limited), seen);
        assert_eq!(followed(Codec::Hevc, 8, &limited), seen);
        let back = [(one, tv), (one, pc), (one, tv)];
        assert_eq!(
            followed(Codec::H264, 8, &back),
            back.map(|own| [own, (one, tv)])
        );
        // Neither part names a matrix.
        assert_eq!(
            followed(Codec::H264, 8, &[(None, pc), (open, tv)]),
            [[(None, pc), (None, pc)], [(None, pc), (open, pc)]]
        );
        let both = [(one, pc), (six, tv)];
        assert_eq!(
            followed(Codec::H264, 8, &both),
            [missed[0], [(six, tv), (one, pc)]]
        );
    }

    /// What `args` writes for one decoded picture of limited range.
    #[allow(clippy::unwrap_used)]
    fn written(args: &str, encoder: VideoEncoder, quarter_turns: u8, pixels: &Picture) -> Encoded {
        written_after(args, encoder, quarter_turns, pixels, |_| ())
    }

    /// [`written`], with what `look` does with the image first.
    #[allow(clippy::unwrap_used)]
    fn written_after(
        args: &str,
        encoder: VideoEncoder,
        quarter_turns: u8,
        pixels: &Picture,
        look: impl FnOnce(&mut Image),
    ) -> Encoded {
        let frame = Frame {
            pts: Some(0),
            color: ColorInfo {
                full_range: Some(false),
                ..ColorInfo::default()
            },
            pixels: pixels.clone().into(),
        };
        running(args, encoder, quarter_turns, |run| {
            let mut image = run.prepare(frame, None).ok().unwrap();
            look(&mut image);
            image.encoded().ok().unwrap()
        })
    }

    /// A small picture can become a large image, and the other way round.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_waiting_image_counts_the_picture_and_the_size_it_is_scaled_to() {
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: 8,
        };
        for (own, size) in [((16, 16), (640, 480)), ((640, 480), (16, 16))] {
            let picture = Picture::zeroed(own.0, own.1, format).unwrap();
            let mut counted = 0;
            let args = "-i input.mp4 out%d.bmp";
            let image = written_after(args, VideoEncoder::Bmp, 0, &picture, |image| {
                image.size = Some(size);
                counted = image.bytes();
            });
            // The scaled samples and the file, which takes as much.
            let taken = picture.packed_len() + 2 * image.len();
            assert!(
                counted >= taken as u64,
                "{own:?} {size:?}: {counted} {taken}"
            );
        }
    }

    /// Or FFmpeg would write its images after those that still waited.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_refused_frame_leaves_nothing_to_ffmpeg_while_an_image_waits() {
        let args = "-i input.mp4 -f rawvideo -pix_fmt rgb24 -";
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: 8,
        };
        let give = |run: &mut Run<'_>, matrix| {
            let frame = Frame {
                pts: Some(0),
                color: ColorInfo {
                    matrix,
                    ..ColorInfo::default()
                },
                pixels: Picture::zeroed(16, 16, format).unwrap().into(),
            };
            run.last = Some(Last::Decoded(frame, None));
            let given = run.write_last(1);
            run.after_images(given)
        };
        let refused = |run: &mut Run<'_>, apart| {
            assert!(matches!(give(run, Some(3)), Err(Stop::Refused(_))));
            let slow = |image| {
                std::thread::sleep(Duration::from_millis(200));
                Image::encoded(image)
            };
            run.images = InOrder::new(slow, 1, u64::MAX);
            let mut output = Output::new(run.command, &Arc::default());
            output.continuous = Some(to_reader(std::io::sink()));
            run.output = writer(output, apart, true);
            assert!(give(run, Some(1)).is_ok());
            assert_eq!(run.output.output().unwrap().count, 0);
            assert!(matches!(give(run, Some(3)), Err(Stop::Failed(_))));
            assert_eq!(run.output.output().unwrap().count, 1);
        };
        for apart in [false, true] {
            running(args, VideoEncoder::Rawvideo, 0, |run| refused(run, apart));
        }
    }

    /// Later images would take the place of the one that failed.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn no_image_is_written_after_one_that_failed() {
        struct FailsOnce(bool);
        impl Write for FailsOnce {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    return Ok(bytes.len());
                }
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let args = "-i input.mp4 -f rawvideo -pix_fmt rgb24 -";
        for apart in [false, true] {
            running(args, VideoEncoder::Rawvideo, 0, |run| {
                let slow = |image| {
                    std::thread::sleep(Duration::from_millis(50));
                    Image::encoded(image)
                };
                run.images = InOrder::new(slow, 3, u64::MAX);
                let mut output = Output::new(run.command, &Arc::default());
                output.continuous = Some(to_reader(FailsOnce(false)));
                run.output = writer(output, apart, true);
                let given = (0..8).try_for_each(|pts| {
                    run.last = Some(Last::Decoded(picture(pts, PixelFormat::Rgb24), None));
                    let given = run.write_last(1);
                    run.after_images(given)
                });
                assert!(given.and_then(|()| run.write_images(true)).is_err());
                assert!(run.write_images(true).is_ok());
                assert_eq!(run.output.output().unwrap().count, 0);
            });
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_image_that_waits_for_the_output_takes_the_place_of_another() {
        let args = "-i input.mp4 -f rawvideo -pix_fmt rgb24 -";
        running(args, VideoEncoder::Rawvideo, 0, |run| {
            run.images = InOrder::new(Image::encoded, 2, u64::MAX);
            let mut output = Output::new(run.command, &Arc::default());
            output.continuous = Some(to_reader(SlowReader(Duration::from_millis(50))));
            run.output = writer(output, true, true);
            for pts in 0..8 {
                run.last = Some(Last::Decoded(picture(pts, PixelFormat::Rgb24), None));
                assert!(run.write_last(1).is_ok());
                // The one just given may be one more than there are threads.
                let mut others = run.output.held();
                let full = others.items > 0 && {
                    others.items -= 1;
                    run.images.full(1, others)
                };
                assert!(!full, "{pts}");
            }
            assert!(run.write_images(true).is_ok());
            assert_eq!(run.output.output().unwrap().count, 8);
        });
    }

    /// Writes images whose samples are all the number of the image, slowly, and
    /// fails at one.
    struct Numbers {
        written: Arc<Mutex<Vec<u8>>>,
        fails_at: u8,
    }

    impl Write for Numbers {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(30));
            if bytes[0] == self.fails_at {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            self.written.lock().unwrap().push(bytes[0]);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Gives images 0 to 3, made by `work`, to an output that fails at one. What
    /// was written, the error, and how many images waited or were written at
    /// most.
    #[allow(clippy::unwrap_used)]
    fn numbered_images(
        work: fn(Image) -> Result<Encoded, Stop>,
        budget: u64,
        fails_at: u8,
        apart: bool,
    ) -> (Vec<u8>, String, usize) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let args = "-i input.mp4 -f rawvideo -pix_fmt rgb24 -";
        let (result, most) = running(args, VideoEncoder::Rawvideo, 0, |run| {
            run.images = InOrder::new(work, 8, budget);
            let mut output = Output::new(run.command, &Arc::default());
            output.continuous = Some(to_reader(Numbers {
                written: Arc::clone(&written),
                fails_at,
            }));
            run.output = writer(output, apart, true);
            let mut most = 0;
            let given = (0..4).try_for_each(|n| {
                let mut pixels = Picture::zeroed(64, 64, PixelFormat::Rgb24).unwrap();
                (0..64).for_each(|y| pixels.row_mut(0, y).unwrap().fill(n));
                let frame = Frame {
                    pts: Some(n.into()),
                    color: ColorInfo::default(),
                    pixels: pixels.into(),
                };
                run.last = Some(Last::Decoded(frame, None));
                let given = run.write_last(1);
                most = most.max(usize::from(n) + 1 - written.lock().unwrap().len());
                run.after_images(given)
            });
            (given.and_then(|()| run.write_images(true)), most)
        });
        let error = match result {
            Ok(()) => String::new(),
            Err(Stop::Failed(failure)) => failure.to_json().to_string(),
            Err(_) => "refused".into(),
        };
        let written = written.lock().unwrap().clone();
        (written, error, most)
    }

    #[allow(clippy::unwrap_used)]
    fn third_fails(image: Image) -> Result<Encoded, Stop> {
        if image.picture.row(0, 0).unwrap()[0] == 3 {
            return Err(frame_error(coreav_frame::FrameError::OutOfMemory));
        }
        Image::encoded(image)
    }

    #[allow(clippy::unwrap_used)]
    fn third_panics(image: Image) -> Result<Encoded, Stop> {
        let n = image.picture.row(0, 0).unwrap()[0];
        assert!(n != 3, "the image thread broke");
        Image::encoded(image)
    }

    #[test]
    fn the_images_before_one_that_cannot_be_made_are_written() {
        for apart in [false, true] {
            let (written, error, _) = numbered_images(third_fails, u64::MAX, 9, apart);
            assert_eq!(written, [0, 1, 2]);
            assert!(error.contains("memory"), "{error}");
            let (written, error, _) = numbered_images(third_panics, u64::MAX, 9, apart);
            assert_eq!(written, [0, 1, 2]);
            assert!(error.contains("an image thread failed"), "{error}");
        }
    }

    #[test]
    fn a_failed_write_comes_before_a_later_image_that_cannot_be_made() {
        for apart in [false, true] {
            for work in [third_fails, third_panics] {
                let (written, error, _) = numbered_images(work, u64::MAX, 2, apart);
                assert_eq!(written, [0, 1]);
                assert!(error.contains("storage"), "{error}");
            }
        }
    }

    #[test]
    fn an_image_over_the_budget_waits_alone() {
        for apart in [false, true] {
            let (written, error, most) = numbered_images(Image::encoded, 64 * 64 * 8 - 1, 9, apart);
            assert_eq!((written, error.as_str(), most), (vec![0, 1, 2, 3], "", 1));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn images_get_the_threads_asked_for() {
        let threads = |args: &str, encoder| {
            let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            image_threads(&crate::ffmpeg::args::parse(&args).unwrap(), encoder, false)
        };
        for (asked, started) in [("1", 0), ("3", 3), ("40", 16)] {
            let images = format!("-i in.mp4 -threads {asked} %d.png");
            assert_eq!(threads(&images, VideoEncoder::Png), started);
            let colours = format!("-i in.mp4 -threads {asked} -f rawvideo -pix_fmt bgr24 -");
            assert_eq!(threads(&colours, VideoEncoder::Rawvideo), started);
        }
        let hd = 1920 * 1080;
        let (raw, bmp, png) = (VideoEncoder::Rawvideo, VideoEncoder::Bmp, VideoEncoder::Png);
        for (args, encoder, threads, pixels, cpus, apart) in [
            ("-i in.mp4 -f rawvideo -", raw, 0, hd, 3, true),
            ("-i in.mp4 -f rawvideo -", raw, 0, hd, 2, false),
            ("-i in.mp4 -f rawvideo -", raw, 0, 960 * 540, 3, false),
            ("-i in.mp4 -threads 1 -f rawvideo -", raw, 0, hd, 3, false),
            (
                "-i in.mp4 -f rawvideo -pix_fmt rgb24 -",
                raw,
                2,
                960 * 540,
                2,
                true,
            ),
            (
                "-i in.mp4 -f rawvideo -pix_fmt rgb24 -",
                raw,
                2,
                854 * 480,
                3,
                false,
            ),
            ("-i in.mp4 -threads 2 %d.bmp", bmp, 2, 16 * 16, 2, true),
            ("-i in.mp4 -threads 2 %d.bmp", bmp, 2, hd, 1, false),
            ("-i in.mp4 -frames:v 1 %d.bmp", bmp, 0, hd, 3, false),
            ("-i in.mp4 -threads 2 %d.png", png, 2, hd, 3, false),
        ] {
            let words: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            let command = crate::ffmpeg::args::parse(&words).unwrap();
            let apart_if =
                |captured| writes_apart(&command, encoder, captured, threads, pixels, cpus);
            assert_eq!(apart_if(false), apart, "{args} {pixels} {cpus}");
            assert!(!apart_if(true));
        }
        let one = "-i in.mp4 -threads 3 -frames:v 1 one.png";
        assert_eq!(threads(one, VideoEncoder::Png), 0);
        let as_decoded = "-i in.mp4 -threads 3 -f rawvideo -";
        assert_eq!(threads(as_decoded, VideoEncoder::Rawvideo), 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn raw_colours_of_4_2_2_video_are_converted_before_a_turn() {
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs422,
            depth: 8,
        };
        let mut pixels = Picture::zeroed(16, 8, format).unwrap();
        for (plane, y) in (0..3).flat_map(|plane| (0..8).map(move |y| (plane, y))) {
            for (x, value) in pixels.row_mut(plane, y).unwrap().iter_mut().enumerate() {
                *value = u8::try_from(60 + (plane * 31 + y * 17 + x * x * 5) % 130).unwrap();
            }
        }
        let raw = |quarter_turns| {
            let args = "-i input.mp4 -f rawvideo -pix_fmt rgb24 -";
            match written(args, VideoEncoder::Rawvideo, quarter_turns, &pixels) {
                Encoded::Raw(picture) => picture,
                _ => panic!("no raw picture"),
            }
        };
        assert!(raw(1) == raw(0).rotate(1).unwrap());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn stored_colours_are_copied_only_when_whole_and_of_full_range() {
        let converted = |format, matrix, full_range| {
            let color = ColorInfo {
                matrix,
                full_range,
                ..ColorInfo::default()
            };
            converted_by_ffmpeg(format, &color)
        };
        let planar = |chroma| PixelFormat::Yuv { chroma, depth: 8 };
        for format in [PixelFormat::Gbr { depth: 8 }, planar(Chroma::Cs444)] {
            assert!(converted(format, Some(0), Some(true)));
            assert!(!converted(format, Some(0), Some(false)));
            assert!(!converted(format, Some(0), None));
        }
        for chroma in [Chroma::Cs420, Chroma::Cs422] {
            assert!(!converted(planar(chroma), Some(0), Some(true)));
            assert!(converted(planar(chroma), None, None));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn grey_samples_are_kept_in_colours_as_in_png_files() {
        let format = PixelFormat::Yuv {
            chroma: Chroma::Mono,
            depth: 8,
        };
        let mut grey = Picture::zeroed(256, 2, format).unwrap();
        let mut colours = Picture::zeroed(256, 2, PixelFormat::Rgb24).unwrap();
        for y in 0..2 {
            for (value, sample) in (0..=255).zip(grey.row_mut(0, y).unwrap()) {
                *sample = value;
            }
            for (value, pixel) in (0..=255).zip(colours.row_mut(0, y).unwrap().chunks_mut(3)) {
                pixel.fill(value);
            }
        }
        let mut packed = Vec::new();
        colours.write_packed(&mut packed).unwrap();
        let bytes = |args, encoder| match written(args, encoder, 0, &grey) {
            Encoded::Bytes(bytes) => bytes,
            Encoded::Raw(picture) => {
                let mut bytes = Vec::new();
                picture.write_packed(&mut bytes).unwrap();
                bytes
            }
            Encoded::Bmp(headers, picture) => {
                let mut bytes = headers.to_vec();
                picture.write_packed(&mut bytes).unwrap();
                bytes
            }
        };
        for args in [
            "-i input.mp4 -f rawvideo -pix_fmt rgb24 -",
            "-i input.mp4 -f rawvideo -pix_fmt bgr24 -",
        ] {
            assert!(bytes(args, VideoEncoder::Rawvideo) == packed, "{args}");
        }
        assert!(
            bytes("-i input.mp4 out%d.bmp", VideoEncoder::Bmp)
                == coreav_thumbnail::encode_bmp(&colours).unwrap()
        );
        assert!(
            bytes("-i input.mp4 out%d.png", VideoEncoder::Png)
                == coreav_thumbnail::encode_png(&grey).unwrap()
        );
    }

    /// Whether the samples are laid out while they are converted or after it.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn bitmaps_and_blue_first_samples_hold_the_pixels_of_rgb_samples() {
        let sizes = [
            (1, 2),
            (2, 2),
            (3, 4),
            (4, 4),
            (6, 3),
            (8, 5),
            (130, 4),
            (132, 2),
        ];
        for chroma in [Chroma::Mono, Chroma::Cs420, Chroma::Cs422, Chroma::Cs444] {
            let format = PixelFormat::Yuv { chroma, depth: 8 };
            for ((width, height), turns) in
                sizes.into_iter().flat_map(|size| [(size, 0), (size, 1)])
            {
                let mut picture = Picture::zeroed(width, height, format).unwrap();
                let mut sample = 0u8;
                for plane in 0..format.plane_count() {
                    for y in 0..height as usize {
                        for to in picture.row_mut(plane, y).into_iter().flatten() {
                            sample = sample.wrapping_mul(5).wrapping_add(99);
                            *to = sample;
                        }
                    }
                }
                let after = |args: &str, encoder, look: &dyn Fn(&mut Image)| {
                    let image = written_after(args, encoder, turns, &picture, look);
                    let mut bytes = Vec::new();
                    let shape = match &image {
                        Encoded::Raw(picture) => (picture.width(), picture.height()),
                        _ => (0, 0),
                    };
                    let write = |part: &[u8]| {
                        bytes.extend_from_slice(part);
                        Ok::<_, ()>(())
                    };
                    image.write(write).unwrap();
                    (bytes, shape)
                };
                let bytes = |args: &str, encoder| after(args, encoder, &|_| ());
                let raw = |format| {
                    let args = format!("-i input.mp4 -f rawvideo -pix_fmt {format} -");
                    bytes(&args, VideoEncoder::Rawvideo)
                };
                let (mut samples, (width, height)) = raw("rgb24");
                let stride = width as usize * 3;
                let rgb = Picture::new(
                    width,
                    height,
                    PixelFormat::Rgb24,
                    vec![coreav_frame::Plane::new(samples.clone(), stride)],
                );
                let bitmap = coreav_thumbnail::encode_bmp(&rgb.unwrap()).unwrap();
                let what = format!("{format:?} {width}x{height}, {turns} turns");
                assert!(
                    bytes("-i input.mp4 out%d.bmp", VideoEncoder::Bmp).0 == bitmap,
                    "{what}"
                );
                // A capture takes the RGB picture before the image is made.
                let captured = |image: &mut Image| {
                    let layout = image.convert(RgbLayout::Rgb).ok().unwrap();
                    let mut packed = Vec::new();
                    image.picture.write_packed(&mut packed).unwrap();
                    assert!(layout == RgbLayout::Rgb && packed == samples, "{what}");
                };
                let args = "-i input.mp4 out%d.bmp";
                assert!(
                    after(args, VideoEncoder::Bmp, &captured).0 == bitmap,
                    "{what}"
                );
                samples.chunks_exact_mut(3).for_each(<[u8]>::reverse);
                assert!(raw("bgr24").0 == samples, "{what}");
            }
        }
    }

    struct Endless(coreav_decode::DecoderInfo);

    impl Decoder for Endless {
        fn send_packet(&mut self, _: &Packet<'_>) -> Result<(), coreav_decode::Error> {
            Ok(())
        }

        fn send_eof(&mut self) -> Result<(), coreav_decode::Error> {
            Ok(())
        }

        fn receive_frame(&mut self) -> Result<Option<Frame>, coreav_decode::Error> {
            Ok(Picture::zeroed(4, 2, PixelFormat::Rgb24)
                .ok()
                .map(|picture| Frame {
                    pts: Some(0),
                    color: ColorInfo {
                        matrix: Some(1),
                        ..ColorInfo::default()
                    },
                    pixels: picture.into(),
                }))
        }

        fn info(&self) -> &coreav_decode::DecoderInfo {
            &self.0
        }

        fn hold(&mut self, work: &mut dyn FnMut() -> std::time::Duration) {
            work();
        }
    }

    fn endless(isolation: Isolation, packets: usize) -> Decoding {
        let info = coreav_decode::DecoderInfo {
            backend: coreav_decode::BackendKind::Native,
            isolation,
            decoder: "endless".to_owned(),
        };
        Decoding::new(Box::new(Endless(info)), packets, 5 * 24)
    }

    /// The parameter sets of a picture can lie where the start of its keyframe
    /// isn't read.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn colours_that_a_decoder_states_come_before_those_read_from_the_file() {
        use coreav_decode::BackendKind;
        let of = |matrix, range| ColorInfo {
            matrix: Some(matrix),
            full_range: Some(range),
            ..ColorInfo::default()
        };
        for (backend, codec, matrix) in [
            (BackendKind::Native, Codec::H264, 1),
            (BackendKind::Native, Codec::Hevc, 6),
            (BackendKind::Fallback, Codec::H264, 6),
        ] {
            let mut decoder = endless(Isolation::InProcess, 1);
            let info = coreav_decode::DecoderInfo {
                backend,
                ..decoder.inner.info().clone()
            };
            decoder.colors = Some(BTreeMap::from([(0, (of(6, true), None))]));
            decoder.states = states_colors(codec, &info);
            let frame = decoder.receive().ok().unwrap().unwrap();
            assert_eq!(frame.color, of(matrix, true));
        }
    }

    /// Keeps what each [`Decoder::hold`] returned.
    struct Held(Endless, std::sync::mpsc::Sender<Duration>);

    impl Decoder for Held {
        fn send_packet(&mut self, packet: &Packet<'_>) -> Result<(), coreav_decode::Error> {
            self.0.send_packet(packet)
        }

        fn send_eof(&mut self) -> Result<(), coreav_decode::Error> {
            self.0.send_eof()
        }

        fn receive_frame(&mut self) -> Result<Option<Frame>, coreav_decode::Error> {
            self.0.receive_frame()
        }

        fn info(&self) -> &coreav_decode::DecoderInfo {
            self.0.info()
        }

        fn hold(&mut self, work: &mut dyn FnMut() -> Duration) {
            let _ = self.1.send(work());
        }
    }

    /// A reader that takes this long for each write.
    struct SlowReader(Duration);

    const SLOW: Duration = Duration::from_millis(200);

    impl Write for SlowReader {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.0);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn to_reader(reader: impl Write + Send + 'static) -> Continuous {
        Continuous {
            writer: Some(Sink::Stdout(BufWriter::new(Box::new(reader)))),
            temporary: PathBuf::new(),
            path: PathBuf::new(),
            force: false,
        }
    }

    /// Runs `work` on a run of `args` that writes the frame of timestamp 1 to
    /// a slow reader.
    #[allow(clippy::unwrap_used)]
    fn piped<T>(args: &str, encoder: VideoEncoder, work: impl FnOnce(&mut Run<'_>) -> T) -> T {
        let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
        let command = crate::ffmpeg::args::parse(&args).unwrap();
        let stream = coreav_decode::StreamConfig::new(Codec::Vp9);
        let (time_base, window) = (Rational::new(1, 5).unwrap(), Window::default());
        let rate = Rational::from_int(5);
        let time = |start| FrameTime {
            start,
            duration: 1,
            #[cfg(feature = "input-capture")]
            shown: Rational::from_int(0),
        };
        let mut output = Output::new(&command, &Arc::default());
        output.continuous = Some(to_reader(SlowReader(SLOW)));
        let mut run = Run {
            command: &command,
            stream: &stream,
            recolors: false,
            converted: false,
            tags: Tags::default(),
            pixels: None,
            target: None,
            encoder,
            pixel_aspect: None,
            orientation: Orientation::UPRIGHT,
            own_turn: Orientation::UPRIGHT,
            other_angle: false,
            listed: None,
            choice: Choice {
                times: BTreeMap::from([(1, [time(0)].into())]),
                left_out: BTreeMap::new(),
                believed: Believed::default(),
                pacer: Pacer::new(time_base, rate, window, window, (0, None), true).unwrap(),
                limit: None,
                count: 0,
                any: false,
            },
            rate,
            last: None,
            images: InOrder::new(Image::encoded, 0, 0),
            pictures: Arc::default(),
            times: VecDeque::new(),
            output: writer(output, false, false),
            shape: None,
            input_shape: None,
            decoded: None,
            size: None,
            stretch: (1, 1),
        };
        work(&mut run)
    }

    #[allow(clippy::unwrap_used)]
    fn picture(pts: i64, format: PixelFormat) -> Frame {
        Frame {
            pts: Some(pts),
            color: ColorInfo::default(),
            pixels: Picture::zeroed(64, 64, format).unwrap().into(),
        }
    }

    /// The times the decoder was held for while the output was given a frame
    /// that it leaves out and one that it writes.
    fn held(args: &str, encoder: VideoEncoder) -> Vec<Duration> {
        let (sender, times) = std::sync::mpsc::channel();
        let mut decoder = endless(Isolation::InProcess, 2);
        let info = decoder.inner.info().clone();
        decoder.inner = Box::new(Held(Endless(info), sender));
        piped(args, encoder, |run| {
            // The next image writes them.
            run.output.output().unwrap().held = vec![0; HELD_IMAGES];
            for pts in 0..2 {
                let frame = picture(pts, PixelFormat::Rgb24);
                assert!(decoder.give(run, frame).is_ok());
            }
            assert_eq!(run.choice.count, 1);
        });
        drop(decoder);
        times.iter().collect()
    }

    /// The writes of each image take longer than the time without progress.
    #[cfg(any(
        feature = "native-h264",
        feature = "native-vp9",
        feature = "native-av1",
        feature = "native-hevc"
    ))]
    #[allow(clippy::unwrap_used)]
    #[test]
    fn a_slow_reader_gets_every_image_of_a_native_decoder() {
        let limit = Duration::from_millis(500);
        let names: &[&str] = &[
            #[cfg(feature = "native-h264")]
            "h264",
            #[cfg(feature = "native-vp9")]
            "vp9",
            #[cfg(feature = "native-av1")]
            "av1",
            #[cfg(feature = "native-hevc")]
            "hevc",
        ];
        for (name, apart) in names.iter().flat_map(|name| [(name, false), (name, true)]) {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data/six-images")
                .join(format!("{name}.mp4"));
            let mut source = BufferedSource::new(FileSource::open(&path).unwrap());
            let mut options = ThumbnailOptions::at(Rational::from_int(0));
            options.decode_limits.timeout = limit;
            let video = coreav_thumbnail::video_stream(&mut source, &options).unwrap();
            let backends =
                crate::thumbnail::backends(None, 0, false, false, None, StrictSafe::new(false));
            let opened = coreav_decode::open(
                &video.stream,
                &options.policy,
                &options.decode_limits,
                &backends.list(),
            )
            .unwrap();
            assert_eq!(
                opened.decoder.info().backend,
                coreav_decode::BackendKind::Native,
                "{name}"
            );
            let decoder = video.cut(&mut source, opened.decoder, None, |_| Ok(()));
            let decoder = decoder.unwrap();
            let time = coreav_transcode::TimeLimit::Progress(
                coreav_transcode::progress::Progress::new(limit).unwrap(),
            );
            let decoder = coreav_transcode::progress::followed(decoder, &time);
            let mut decoder = Decoding::new(decoder, video.packets.len(), u64::MAX);
            let args = "-i in.mp4 -c:v bmp -f image2pipe -";
            piped(args, VideoEncoder::Bmp, |run| {
                let mut output = Output::new(run.command, &Arc::default());
                output.held = vec![0; HELD_IMAGES];
                output.continuous = Some(to_reader(SlowReader(Duration::from_millis(300))));
                run.output = writer(output, apart, true);
                let shown: BTreeSet<_> = video.packets.iter().map(|p| p.pts).collect();
                run.choice.times = (0..)
                    .zip(shown)
                    .map(|(start, pts)| {
                        let mut time = run.choice.times[&1].clone();
                        time.iter_mut().for_each(|time| time.start = start);
                        (pts, time)
                    })
                    .collect();
                let given = give_frames(&video, &mut source, &mut decoder, &options, run);
                assert!(given.is_ok(), "{name}");
                assert_eq!(run.choice.count, 6, "{name}");
                assert!(run.finish().is_ok(), "{name}");
                assert_eq!(run.output.output().unwrap().count, 6, "{name}");
                assert!(
                    run.output.waited() > limit * 6,
                    "{name} {:?}",
                    run.output.waited()
                );
            });
        }
    }

    #[cfg(feature = "native-h264")]
    thread_local! {
        static LATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The time limit while the keyframes are read to tell whether the pictures
    /// change size: a test can let it have passed.
    #[cfg(feature = "native-h264")]
    pub(super) fn limit_of_the_look(
        time: coreav_transcode::TimeLimit,
    ) -> coreav_transcode::TimeLimit {
        if LATE.get() {
            Instant::now().into()
        } else {
            time
        }
    }

    #[cfg(feature = "native-h264")]
    #[allow(clippy::unwrap_used, clippy::panic)]
    #[test]
    fn a_look_for_several_sizes_past_the_limit_writes_nothing_and_runs_no_fallback() {
        let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/six-images/h264.mp4");
        let input = input.to_str().unwrap();
        let mut file = FileSource::open(Path::new(input)).unwrap();
        let len = file.len().unwrap();
        let report = crate::ffprobe::probe(&mut file, len, input, None);
        let report = report.map_err(|error| error.to_json()).unwrap().report;
        let dir = std::env::temp_dir().join(format!("coreav-late-look-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for (encoder, options, name) in [
            (VideoEncoder::Png, "-c:v png -f image2pipe", "-"),
            (VideoEncoder::Rawvideo, "-f rawvideo", "out.yuv"),
            (VideoEncoder::Bmp, "-c:v bmp -f image2pipe", "-"),
        ] {
            let path = dir.join(name);
            let output = if name == "-" {
                name
            } else {
                path.to_str().unwrap()
            };
            let mut args = vec!["-i", input];
            args.extend(options.split(' ').chain([output]));
            let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
            let command = super::super::args::parse(&args).unwrap();
            LATE.set(true);
            let done = write(&command, 0, encoder, &report, StrictSafe::new(false), None);
            LATE.set(false);
            match done {
                Err(Stop::Failed(failure)) => assert!(failure.is_timeout(), "{name}"),
                Err(Stop::Refused(_)) => panic!("{name} went to the fallback"),
                _ => panic!("{name} was written"),
            }
            assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "{name}");
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Or FFmpeg would write its images after ours.
    #[test]
    fn an_image_pipe_refuses_nothing_once_it_has_written() {
        let deep = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: 10,
        };
        let args = "-i in.mp4 -c:v bmp -f image2pipe -";
        let taken = |written| {
            piped(args, VideoEncoder::Bmp, |run| {
                run.choice.count = 1;
                let output = run.output.output().unwrap();
                output.started.store(written, Ordering::Relaxed);
                run.take(picture(1, deep))
            })
        };
        assert!(matches!(taken(false), Err(Stop::Refused(_))));
        assert!(matches!(taken(true), Err(Stop::Failed(_))));
    }

    #[test]
    fn the_first_byte_in_an_image_pipe_ends_every_way_to_ffmpeg() {
        let failed = || Err::<(), _>(checked::<()>(None).unwrap_err());
        let refused = || Err::<(), _>(unsupported("a late refusal"));
        assert!(matches!(
            pipe_result(false, failed()),
            Err(Stop::Refused(_))
        ));
        assert!(matches!(
            pipe_result(false, refused()),
            Err(Stop::Refused(_))
        ));
        assert!(matches!(pipe_result(true, failed()), Err(Stop::Failed(_))));
        assert!(matches!(pipe_result(true, refused()), Err(Stop::Failed(_))));
    }

    #[test]
    fn an_image_pipe_holds_its_first_images_back() {
        let args = "-i in.mp4 -c:v bmp -f image2pipe -";
        let after = |held| {
            piped(args, VideoEncoder::Bmp, |run| {
                run.output.output().unwrap().held = vec![0; held];
                assert!(run.take(picture(1, PixelFormat::Rgb24)).is_ok());
                let output = run.output.output().unwrap();
                let left = output.held.len();
                (
                    output.started.load(Ordering::Relaxed),
                    left - held.min(left),
                )
            })
        };
        let image = 54 + 64 * 64 * 3;
        assert_eq!(after(0), (false, image));
        assert_eq!(after(HELD_IMAGES - image), (false, image));
        assert_eq!(after(HELD_IMAGES - image + 1), (true, 0));
    }

    #[test]
    fn only_the_reader_of_a_pipe_moves_the_decoders_deadline() {
        let times = held("-i in.mp4 -c:v bmp -f image2pipe -", VideoEncoder::Bmp);
        assert!(
            matches!(times[..], [first, second] if first.is_zero() && second >= SLOW),
            "{times:?}"
        );
        let raw = held("-i in.mp4 -f rawvideo -", VideoEncoder::Rawvideo);
        assert!(raw.iter().any(|time| *time >= SLOW), "{raw:?}");
    }

    /// The decoder works on while the output thread writes, so only the time
    /// in which it can't get rid of a frame is left out of its limit.
    #[allow(clippy::unwrap_used)]
    #[test]
    fn a_write_moves_the_decoders_deadline_only_while_it_holds_up_the_decoder() {
        for ahead in [false, true] {
            let (sender, times) = std::sync::mpsc::channel();
            let mut decoder = endless(Isolation::InProcess, 4);
            let info = decoder.inner.info().clone();
            decoder.inner = Box::new(Held(Endless(info), sender));
            piped("-i in.mp4 -f rawvideo -", VideoEncoder::Rawvideo, |run| {
                let mut output = Output::new(run.command, &Arc::default());
                output.continuous = Some(to_reader(SlowReader(SLOW)));
                run.images = InOrder::new(Image::encoded, 0, WAITING_IMAGES);
                run.output = writer(output, true, ahead);
                let time = run.choice.times[&1].clone();
                run.choice.times = (0..)
                    .zip(0..3)
                    .map(|(start, pts)| {
                        let mut time = time.clone();
                        time.iter_mut().for_each(|time| time.start = start);
                        (pts, time)
                    })
                    .collect();
                let began = Instant::now();
                for pts in 0..3 {
                    let given = decoder.give(run, picture(pts, PixelFormat::Rgb24));
                    assert!(given.is_ok());
                }
                let gave = began.elapsed();
                assert!(run.finish().is_ok());
                assert_eq!(run.output.output().unwrap().count, 3);
                assert!(began.elapsed() >= SLOW * 3);
                drop(decoder);
                let times: Vec<_> = times.iter().collect();
                assert!(
                    matches!(times[..], [first, second, third]
                        if first.is_zero()
                            && (second < SLOW / 2) == ahead
                            && third > SLOW / 2
                            && second + third <= gave),
                    "{times:?} of {gave:?}"
                );
            });
        }
    }

    #[test]
    fn more_frames_than_packets_end_at_the_first_limit() {
        let frames = |packets| {
            let mut decoder = endless(Isolation::InProcess, packets);
            std::iter::from_fn(|| decoder.receive().ok().flatten())
                .take(100)
                .count()
        };
        assert_eq!(frames(2), 5);
        assert_eq!(frames(8), 8);
    }

    #[test]
    fn only_a_sandboxed_decoder_keeps_a_packet_queue() {
        assert!(endless(Isolation::InProcess, 1).queue(1).is_none());
        assert!(endless(Isolation::Sandboxed, 1).queue(1).is_some());
    }

    #[test]
    fn packet_pacing_bounds_bytes_before_the_packet_count() {
        let mut queue = PacketQueue {
            sizes: VecDeque::new(),
            bytes: 0,
            budget: 256 << 20,
        };
        queue.sent(120 << 20);
        queue.sent(120 << 20);
        assert!(!queue.full());
        queue.sent(120 << 20);
        assert!(queue.full());
        queue.retire();
        assert!(!queue.full());
        queue.clear();
        assert_eq!(queue.bytes, 0);
        assert!(queue.sizes.is_empty());
        for _ in 0..1000 {
            queue.sent(1);
        }
        assert!(!queue.full());
    }
}
