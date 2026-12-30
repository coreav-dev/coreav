//! H.264 and AAC copied from an ISO base media file into an MPEG transport
//! stream (`docs/design/mpegts-copy.md`), in one piece or in the segments of
//! an HLS playlist (`docs/design/hls-output.md`).

mod avc;
mod wire;

#[cfg(test)]
mod tests;

pub use wire::Service;

use crate::ExtractError;
use crate::copy::{Shared, Window};
use crate::matroska::AAC_RATES;
use core::cell::RefCell;
use coreav_isobmff::access::{AccessFormat, read_frame_access};
use coreav_isobmff::{
    Allowlist, AvcClock, Budget, Codec, EditList, FourCc, Limits, Movie, Packet, Packets, Rational,
    SliceSource, Source, Track, TrackKind,
};
use std::io::Write;

/// The first decode time of an output, in ticks of the 90 kHz clock.
const START: i64 = 126_000;
/// Ticks of that clock in a second.
const CLOCK: f64 = 90_000.0;
/// Most bytes of the frames in one audio PES packet, unless one frame alone
/// has more.
const AUDIO_BYTES: usize = 2_930;
/// An audio frame this long after the first one of a PES packet starts
/// another.
const AUDIO_TICKS: u64 = 31_500;
/// Samples in an AAC frame.
const AUDIO_SAMPLES: u64 = 1_024;
/// The system clock of H.222.0 2.4.2.1, in Hz.
const SYSTEM_CLOCK: u32 = 27_000_000;
/// Audio is copied from the frame this long before the edit list's start, or
/// else from its last frame.
const PREROLL: i64 = 90_000;
/// Bytes read at once.
const READ: usize = 1 << 20;

/// The streams to copy, by their index in the file, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Streams {
    /// The H.264 video.
    pub video: usize,
    /// The AAC-LC audio.
    pub audio: Option<usize>,
    /// Whether an IDR picture with a buffering period right after another IDR
    /// picture gets the parameter sets again, as FFmpeg writes them with
    /// `-bsf:v h264_mp4toannexb` and not without.
    pub repeats_sets: bool,
    /// Whom the audio is for.
    pub audio_type: AudioType,
}

/// What an ISO 639 language descriptor says of an audio (H.222.0 2.6.19).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioType {
    /// Nothing.
    #[default]
    Undefined = 0,
    /// It is for people who are hard of hearing.
    HearingImpaired = 2,
    /// It has a commentary for people who see little or nothing.
    VisualImpaired = 3,
}

/// Copies `streams` of the ISO base media file `source` into an MPEG
/// transport stream with this `service`. The decoder buffer model of H.222.0
/// 2.4.2 is not checked.
///
/// # Errors
/// Fails if the source cannot be read or written as a transport stream, also
/// after a part of the output has been written.
pub fn copy<S: Source, W: Write>(
    source: S,
    streams: Streams,
    service: &Service,
    limits: &Limits,
    out: W,
) -> Result<(), ExtractError> {
    let whole: Option<Cuts<'_, W>> = None;
    write(source, streams, service, false, limits, out, whole).map(|_| ())
}

/// How [`segments`] cuts a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cutting {
    /// The shortest time between two cuts on average, in microseconds: the
    /// `n`th cut is at the first keyframe at `n` times this or later, counted
    /// from the first frame of either stream.
    pub every: u64,
    /// Whether an encoder wrote the video for this output. Its parameter sets
    /// then come first in a keyframe, as FFmpeg has them from libx264.
    pub encoded: bool,
}

/// As [`copy`], cut at keyframes of the video, each with its parameter sets.
/// `open` gives the output of each segment by its number from 0, once the one
/// before it is written. Returns how long each segment lasts, in seconds: from
/// its first frame of the video to the next segment's. The last segment lasts
/// the sum of its frames' durations, with that of the file's first frame in
/// place of its own first frame's. That is what FFmpeg states, added up in the
/// same order so that a half rounds alike.
///
/// # Errors
/// As [`copy`], and if `open` fails.
pub fn segments<S: Source, W: Write>(
    source: S,
    streams: Streams,
    service: &Service,
    cutting: Cutting,
    limits: &Limits,
    mut open: impl FnMut(usize) -> std::io::Result<W>,
) -> Result<Vec<f64>, ExtractError> {
    let first = open(0)?;
    let cuts = Cuts {
        every: cutting.every,
        open: &mut open,
        origin: None,
        start: 0,
        first: 0.0,
        lengths: Vec::new(),
    };
    let encoded = cutting.encoded;
    write(source, streams, service, encoded, limits, first, Some(cuts))
}

/// The cuts of an output so far.
struct Cuts<'a, W> {
    every: u64,
    open: &'a mut dyn FnMut(usize) -> std::io::Result<W>,
    /// The presentation time of the first frame written, of either stream.
    /// The times of the cuts count from it.
    origin: Option<i64>,
    /// The first frame of the video in the current segment.
    start: i64,
    /// How long the first frame of the video lasts, in seconds.
    first: f64,
    /// How long each segment lasts, in seconds.
    lengths: Vec<f64>,
}

impl<W> Cuts<'_, W> {
    /// Counts a frame of the video, and gives the number of a segment that
    /// starts there, after the first.
    fn take(&mut self, sample: &Sample, keyframe: bool) -> Result<Option<usize>, ExtractError> {
        let origin = *self.origin.get_or_insert(sample.pts);
        let since = |start: i64| sample.pts.saturating_sub(start);
        let duration = sample.duration as f64 / CLOCK;
        let count = self.lengths.len();
        let mut started = None;
        if let Some(last) = self.lengths.last_mut() {
            let due = i128::from(self.every) * count as i128;
            if !keyframe || i128::from(since(origin)) * 1_000_000 < due * 90_000 {
                *last += duration;
                return Ok(None);
            }
            *last = since(self.start) as f64 / CLOCK;
            started = Some(count);
        } else {
            // FFmpeg leaves out what comes before the first keyframe.
            if !keyframe {
                return Err(unsupported("a start without a keyframe into segments"));
            }
            self.first = duration;
        }
        self.start = sample.pts;
        self.lengths.push(self.first);
        Ok(started)
    }
}

fn write<S: Source, W: Write>(
    mut source: S,
    streams: Streams,
    service: &Service,
    encoded: bool,
    limits: &Limits,
    out: W,
    mut cuts: Option<Cuts<'_, W>>,
) -> Result<Vec<f64>, ExtractError> {
    let movie = coreav_isobmff::probe(&mut source, limits, &Allowlist::default())?;
    if movie.fragmented {
        return Err(unsupported("a fragmented file into MPEG-TS"));
    }
    let shared = RefCell::new(source);
    let video = track(&movie, streams.video, TrackKind::Video, Codec::H264)?;
    let config = config(video, b"avcC")?;
    let mut converter = avc::Converter::read(config, streams.repeats_sets, encoded)?;
    let mut scanned = Budget::new(limits);
    starts_at_a_frame(&movie, video, &shared, limits, &mut scanned)?;
    let described = timing(&movie, video, config, &shared, limits, &mut scanned)?;
    let limits = &Limits {
        max_sample_work: limits.max_sample_work.saturating_sub(scanned.used()),
        ..*limits
    };
    let (mut video_budget, mut audio_budget) = (Budget::new(limits), Budget::new(limits));
    let access = movie.access_format(video.index);
    let single = movie.max_num_ref_frames(video.index);
    let single = single.is_some_and(|frames| frames <= 1);
    let mut video = Listing::new(&movie, video, &shared, limits, &mut video_budget)?;
    let audio = match streams.audio {
        Some(index) => {
            let track = track(&movie, index, TrackKind::Audio, Codec::Aac)?;
            let info = coreav_isobmff::esds_decoder_specific_info(self::config(track, b"esds")?);
            // MPEG-4 audio (ISO/IEC 14496-1, table 5).
            let Some((0x40, Some(info))) = info else {
                return Err(unsupported("AAC without a configuration into MPEG-TS"));
            };
            let header = adts(info)?;
            let listing = Listing::new(&movie, track, &shared, limits, &mut audio_budget)?;
            Some((listing, header, language(track)?))
        }
        None => None,
    };
    // A video that starts after an audio left out stays late, as with FFmpeg.
    let mut earliest = 0;
    for listing in [Some(&video), audio.as_ref().map(|(listing, ..)| listing)]
        .into_iter()
        .flatten()
    {
        let first = listing.next.as_ref();
        let first = first.ok_or_else(|| unsupported("a stream without frames into MPEG-TS"))?;
        earliest = earliest.min(first.dts);
    }
    let sound = audio
        .as_ref()
        .map(|(_, _, language)| match (*language, streams.audio_type) {
            (None, AudioType::Undefined) => None,
            (language, kind) => Some((language.unwrap_or(*b"und"), kind as u8)),
        });
    let mut writer = wire::Writer::new(out, described, sound, service.clone(), cuts.is_none());
    let mut audio = audio.map(|(listing, header, _)| (listing, header));
    let shift = START.checked_sub(earliest).ok_or_else(range)?;
    let mut window = Window::new(READ);
    let (mut sample, mut converted) = (Vec::new(), Vec::new());
    let mut group = Group::default();
    loop {
        let audio_dts = audio
            .as_ref()
            .and_then(|(listing, _)| listing.next.as_ref().map(|next| next.dts));
        let video_dts = video.next.as_ref().map(|next| next.dts);
        let takes_video = match (video_dts, audio_dts) {
            (Some(video), Some(audio)) => video <= audio,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        sample.clear();
        if takes_video {
            let next = video.take()?;
            window.copy(&mut Shared(&shared), next.offset, next.size, &mut sample)?;
            let keyframe = match access {
                Some(format) => is_keyframe(format, &sample, single)?,
                None => next.keyframe,
            };
            let dts = ticks(next.dts, shift)?;
            let mut starts = cuts.as_ref().is_some_and(|cuts| cuts.lengths.is_empty());
            let segment = match cuts.as_mut() {
                Some(cuts) => {
                    let number = cuts.take(&next, keyframe)?;
                    number.map(|number| (number, &mut cuts.open))
                }
                None => None,
            };
            starts |= segment.is_some();
            converter.convert(&sample, starts, &mut converted)?;
            if let Some((number, open)) = segment {
                if !group.data.is_empty() {
                    writer.audio(group.start, group.last, &group.data)?;
                    group.data.clear();
                }
                writer.cut(dts, || open(number))?;
            }
            // The last frames wait for the end of the video, and those before
            // a gap for the end of the gap, unless they would be late then.
            let following = video.next.as_ref().map(|after| ticks(after.dts, shift));
            let following = following.transpose()?;
            // The clock of the last frame of both streams is the last one.
            let following = following.or(audio_dts.is_none().then_some(dts));
            if !group.data.is_empty() && wire::next_clock(dts, following)? >= group.start {
                writer.audio(group.start, group.last, &group.data)?;
                group.data.clear();
            }
            writer.video(ticks(next.pts, shift)?, dts, keyframe, &converted)?;
        } else if let Some((listing, header)) = audio.as_mut() {
            let next = listing.take()?;
            if next.pts != next.dts {
                return Err(unsupported("reordered audio into MPEG-TS"));
            }
            if let Some(cuts) = cuts.as_mut() {
                cuts.origin.get_or_insert(next.pts);
            }
            window.copy(&mut Shared(&shared), next.offset, next.size, &mut sample)?;
            let time = ticks(next.dts, shift)?;
            let gap = group.precedes_a_gap(time, header.hertz(), listing.clock.timescale);
            let header = header.of(sample.len())?;
            if gap || group.is_full(time, header.len().saturating_add(sample.len())) {
                let now = if gap { group.last } else { time };
                writer.audio(group.start, now, &group.data)?;
                group.data.clear();
            }
            group.push(time, &header, &sample);
        }
    }
    if !group.data.is_empty() {
        writer.audio(group.start, group.last, &group.data)?;
    }
    writer.finish()?;
    Ok(cuts.map(|cuts| cuts.lengths).unwrap_or_default())
}

/// Whether FFmpeg takes `sample` for a keyframe, whatever the list of sync
/// samples says (`tools/oracle/SPEC.md`, "Keyframes"). `single` is whether the
/// stream keeps at most one reference frame.
fn is_keyframe(format: AccessFormat, sample: &[u8], single: bool) -> Result<bool, ExtractError> {
    let mut source = SliceSource::new(sample);
    let size = sample.len() as u64;
    let frame = read_frame_access(format, &mut source, 0, size, &mut || Ok(()))?;
    Ok(frame
        .is_some_and(|frame| frame.idr || frame.recovery_frames.is_some() || frame.intra && single))
}

/// The frames of the audio PES packet not yet written.
#[derive(Default)]
struct Group {
    start: u64,
    last: u64,
    frames: u64,
    data: Vec<u8>,
}

impl Group {
    fn is_full(&self, time: u64, bytes: usize) -> bool {
        !self.data.is_empty()
            && (self.data.len().saturating_add(bytes) > AUDIO_BYTES
                || time.saturating_sub(self.start) >= AUDIO_TICKS)
    }

    /// Whether a frame at `time` is later than a reader would place it, by
    /// more than rounding to ticks of the file's clock and of 90 kHz explains.
    /// It then needs a time of its own (H.222.0 2.7.5).
    fn precedes_a_gap(&self, time: u64, hertz: u32, timescale: u32) -> bool {
        let second = 90_000u64;
        let length = self.frames.saturating_mul(AUDIO_SAMPLES * second);
        let length = length.checked_div(hertz.into()).unwrap_or(0);
        let rounding = second.checked_div(timescale.into()).unwrap_or(0) + 2;
        !self.data.is_empty() && time.saturating_sub(self.start) > length.saturating_add(rounding)
    }

    fn push(&mut self, time: u64, header: &[u8], frame: &[u8]) {
        if self.data.is_empty() {
            (self.start, self.frames) = (time, 0);
        }
        self.frames += 1;
        self.last = time;
        self.data.extend_from_slice(header);
        self.data.extend_from_slice(frame);
    }
}

/// A sample, with its times on the 90 kHz clock.
struct Sample {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    end: i64,
    duration: i64,
    keyframe: bool,
    presented: bool,
}

/// Turns the media times of a track into ticks of 90 kHz after the start of
/// the file. As FFmpeg does, it first rounds an empty edit and the start, which
/// it takes in microseconds, to ticks of the track.
#[derive(Clone, Copy)]
struct Clock {
    timescale: u32,
    offset: i64,
    /// The media time that the edit list starts at.
    first: i64,
}

impl Clock {
    fn new(movie: &Movie, track: &Track) -> Result<Self, ExtractError> {
        let first = match track.edit_list {
            EditList::Simple { media_time, .. } => media_time,
            _ => 0,
        };
        let start = movie.ffprobe_format_start_micros().ok_or_else(range)?;
        let start = start.checked_mul(track.timescale.into());
        let start = start.and_then(|start| Rational::new(start, 1_000_000));
        let offset = track.rounded_presentation_offset(movie.timescale);
        let offset = offset.zip(start).and_then(|(offset, start)| {
            offset
                .checked_sub(start.round())?
                .checked_sub(i128::from(first))
        });
        Ok(Self {
            timescale: track.timescale,
            offset: offset
                .and_then(|offset| i64::try_from(offset).ok())
                .ok_or_else(range)?,
            first,
        })
    }

    fn ticks(self, media: i64) -> Result<i64, ExtractError> {
        rounded(
            media.checked_add(self.offset).ok_or_else(range)?,
            self.timescale,
        )
    }

    /// When the presentation of the track starts.
    fn start(self) -> Result<i64, ExtractError> {
        self.ticks(self.first)
    }

    fn sample(self, packet: Packet) -> Result<Sample, ExtractError> {
        let end = packet.cts.checked_add(packet.duration.into());
        let (dts, pts) = (self.ticks(packet.dts)?, self.ticks(packet.cts)?);
        if pts < dts {
            return Err(unsupported(
                "a frame shown before its decode time into MPEG-TS",
            ));
        }
        Ok(Sample {
            offset: packet.offset,
            size: packet.size,
            dts,
            pts,
            end: self.ticks(end.ok_or_else(range)?)?,
            duration: rounded(packet.duration.into(), self.timescale)?,
            keyframe: packet.keyframe,
            presented: packet.presented,
        })
    }
}

/// The samples of a track in decode order, one ahead.
struct Listing<'a, S> {
    packets: Packets<'a, Shared<'a, S>>,
    clock: Clock,
    /// When the presentation of the track starts.
    start: i64,
    next: Option<Sample>,
}

impl<'a, S: Source> Listing<'a, S> {
    fn new(
        movie: &'a Movie,
        track: &'a Track,
        shared: &'a RefCell<S>,
        limits: &Limits,
        budget: &'a mut Budget,
    ) -> Result<Self, ExtractError> {
        let mut packets = movie.packets(track.index, Shared(shared), limits, budget)?;
        let clock = Clock::new(movie, track)?;
        let start = clock.start()?;
        let mut next = None;
        for packet in packets.by_ref() {
            let sample = clock.sample(packet?)?;
            let begins =
                track.kind != TrackKind::Audio || sample.end > start.saturating_sub(PREROLL);
            // The last frame stands for an audio that ends before.
            next = Some(sample);
            if begins {
                break;
            }
        }
        Ok(Self {
            packets,
            clock,
            start,
            next,
        })
    }

    fn take(&mut self) -> Result<Sample, ExtractError> {
        let next = self.packets.next().transpose()?;
        let next = next.map(|next| self.clock.sample(next)).transpose()?;
        let taken = core::mem::replace(&mut self.next, next);
        let taken = taken.ok_or(ExtractError::SourceChanged)?;
        if !taken.presented && taken.pts >= self.start {
            return Err(unsupported("an edit list that cuts the end into MPEG-TS"));
        }
        if self.next.as_ref().is_some_and(|next| next.dts <= taken.dts) {
            return Err(unsupported(
                "decode times that do not increase into MPEG-TS",
            ));
        }
        Ok(taken)
    }
}

/// Checks that an edit list of the video starts at a frame, and that no
/// keyframe after the first comes before it. FFmpeg moves other video, or
/// starts it later.
fn starts_at_a_frame<S: Source>(
    movie: &Movie,
    track: &Track,
    shared: &RefCell<S>,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<(), ExtractError> {
    if track.edit_list == EditList::None {
        return Ok(());
    }
    let clock = Clock::new(movie, track)?;
    let start = clock.start()?;
    let mut first = None;
    for (index, packet) in movie
        .packets(track.index, Shared(shared), limits, budget)?
        .enumerate()
    {
        let sample = clock.sample(packet?)?;
        if sample.keyframe && index > 0 && sample.pts <= start {
            return Err(unsupported("an edit list past a keyframe into MPEG-TS"));
        }
        if sample.pts >= start {
            first = Some(first.map_or(sample.pts, |first: i64| first.min(sample.pts)));
        }
        if sample.dts >= start {
            break;
        }
    }
    if first != Some(start) {
        return Err(unsupported(
            "an edit list that starts between frames into MPEG-TS",
        ));
    }
    Ok(())
}

/// The AVC timing and HRD descriptor (H.222.0 2.6.66), which a video needs
/// whose SPS states no timing, or else nothing. It states a clock only where
/// every frame lasts equally long, two ticks as H.264 E.2.1 counts them, and
/// where no message of the stream counts in ticks of another one.
fn timing<S: Source>(
    movie: &Movie,
    track: &Track,
    config: &[u8],
    shared: &RefCell<S>,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<Vec<u8>, ExtractError> {
    let Some(AvcClock::Unstated { picture_timing }) = coreav_isobmff::avc_clock(config) else {
        return Ok(Vec::new());
    };
    let units = if picture_timing {
        None
    } else {
        frame_duration(movie.packets(track.index, Shared(shared), limits, budget)?)?
    };
    let scale = track.timescale.checked_mul(2);
    let scale = scale.filter(|scale| *scale <= SYSTEM_CLOCK);
    let display = if picture_timing { 0x3f } else { 0x1f };
    let Some((units, scale)) = units.zip(scale) else {
        return Ok(vec![0x2a, 2, 0x7e, display]);
    };
    let [clock, scale, units] = [SYSTEM_CLOCK, scale, units].map(u32::to_be_bytes);
    Ok([
        &[0x2a, 15, 0x7f, 0x7f][..],
        &scale,
        &clock,
        &units,
        &[display],
    ]
    .concat())
}

/// How long each frame lasts, in ticks of the track, if all but the last are
/// alike.
fn frame_duration<S: Source>(
    packets: Packets<'_, Shared<'_, S>>,
) -> Result<Option<u32>, ExtractError> {
    let (mut all, mut last) = (None, None);
    for packet in packets {
        if let Some(duration) = last.replace(packet?.duration)
            && *all.get_or_insert(duration) != duration
        {
            return Ok(None);
        }
    }
    Ok(all.or(last).filter(|duration| *duration > 0))
}

/// `time`, in ticks of `timescale`, as ticks of the 90 kHz clock, halves away
/// from zero.
fn rounded(time: i64, timescale: u32) -> Result<i64, ExtractError> {
    let time = i128::from(time).checked_mul(90_000).ok_or_else(range)?;
    let time = Rational::new(time, timescale.into()).ok_or_else(range)?;
    i64::try_from(time.round()).map_err(|_| range())
}

fn ticks(time: i64, shift: i64) -> Result<u64, ExtractError> {
    time.checked_add(shift)
        .and_then(|time| u64::try_from(time).ok())
        .filter(|time| *time < 1 << 33)
        .ok_or_else(range)
}

fn track(
    movie: &Movie,
    stream: usize,
    kind: TrackKind,
    codec: Codec,
) -> Result<&Track, ExtractError> {
    let track = movie
        .tracks
        .iter()
        .find(|track| track.stream_index == stream)
        .ok_or(coreav_isobmff::Error::NoSuchTrack)?;
    let entry = match kind {
        TrackKind::Video => FourCc(*b"avc1"),
        _ => FourCc(*b"mp4a"),
    };
    if track.kind != kind || track.description.codec != codec || track.description.fourcc != entry {
        return Err(unsupported("a codec other than H.264 and AAC into MPEG-TS"));
    }
    if !track.tables_valid
        || track.external_data
        || track.descriptions != 1
        || !matches!(track.edit_list, EditList::None | EditList::Simple { .. })
    {
        return Err(unsupported("these sample tables into MPEG-TS"));
    }
    Ok(track)
}

fn config<'a>(track: &'a Track, kind: &[u8; 4]) -> Result<&'a [u8], ExtractError> {
    track
        .description
        .codec_config
        .as_ref()
        .filter(|config| config.kind == FourCc(*kind))
        .map(|config| config.data.as_slice())
        .ok_or_else(|| unsupported("a stream without its configuration into MPEG-TS"))
}

/// The language of a track, `None` where a QuickTime file leaves it open.
fn language(track: &Track) -> Result<Option<[u8; 3]>, ExtractError> {
    match track.language {
        Some([0x7f, 0x7f, 0x7f]) => Ok(None),
        Some(code) if code.iter().all(u8::is_ascii_lowercase) => Ok(Some(code)),
        _ => Err(unsupported("a Macintosh language code into MPEG-TS")),
    }
}

/// The ADTS header of a stream's frames (ISO/IEC 14496-3 1.A.3.2) but for the
/// frame's length.
#[derive(Clone, Copy)]
struct Adts {
    rate: u8,
    channels: u8,
}

impl Adts {
    fn hertz(self) -> u32 {
        AAC_RATES.get(usize::from(self.rate)).copied().unwrap_or(0)
    }

    fn of(self, frame: usize) -> Result<[u8; 7], ExtractError> {
        let len = u16::try_from(frame)
            .ok()
            .and_then(|len| len.checked_add(7))
            .filter(|len| *len < 1 << 13)
            .ok_or_else(|| unsupported("an AAC frame too long for ADTS"))?;
        let [high, low] = len.to_be_bytes();
        Ok([
            0xff,
            0xf1,
            0x40 | self.rate << 2,
            self.channels << 6 | high >> 3,
            high << 5 | low >> 3,
            low << 5 | 0x1f,
            0xfc,
        ])
    }
}

/// The ADTS header for an `AudioSpecificConfig` (ISO/IEC 14496-3 1.6.2.1) of
/// AAC-LC with frames of 1,024 samples and one or two channels, and no SBR.
fn adts(config: &[u8]) -> Result<Adts, ExtractError> {
    let (head, rest) = match config {
        [a, b, rest @ ..] => (u16::from_be_bytes([*a, *b]), rest),
        _ => return Err(unsupported("AAC without a configuration into MPEG-TS")),
    };
    let rate = u8::try_from(head >> 7 & 15).unwrap_or(15);
    let channels = u8::try_from(head >> 3 & 15).unwrap_or(15);
    let no_sbr = matches!(rest, [] | [0x56, 0xe5, 0x00]);
    if head >> 11 != 2 || rate > 12 || !matches!(channels, 1 | 2) || head & 7 != 0 || !no_sbr {
        return Err(unsupported(
            "AAC other than AAC-LC with one or two channels into MPEG-TS",
        ));
    }
    Ok(Adts { rate, channels })
}

fn range() -> ExtractError {
    unsupported("times outside the MPEG-TS clock")
}

fn unsupported(reason: &'static str) -> ExtractError {
    coreav_isobmff::Error::Unsupported { reason }.into()
}
