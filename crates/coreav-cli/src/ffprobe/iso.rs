//! Sections of an ISO base media file (MP4, MOV, M4A, 3GP) from
//! `coreav-isobmff`'s `Movie`.
//!
//! # Packet durations
//!
//! Checked against the pinned `ffprobe` as a black box, with copies of real files
//! whose boxes or parameter sets were edited one at a time:
//!
//! - A sample keeps its stored decode duration (`stts` or `trun`),
//!   including with composition offsets or in a fragmented movie.
//! - A packet that keeps no sample duration gets one frame:
//!   - video: the frame rate H.264 parameter sets state (VUI timing,
//!     `time_scale / (2 × num_units_in_tick)`), rounded down to ticks, none
//!     (N/A) when that rate is 1,000 frames a second or more, and one tick
//!     in a time base coarser than 1/1,000 s; without one (H.265 included),
//!     the base rate `r_frame_rate`, which is one step when every sample
//!     lasts one. In fragments that rate is guessed from the first 20
//!     frames (40 in a time base coarser than 1/2,000 s), so the first 21
//!     (41) get the rate H.265 parameter sets state, else none (one tick
//!     in a time base coarser than 1/1,000 s);
//!   - audio: the decode step most of the first samples take, in whole
//!     audio samples at the configured rate, rounded down to ticks; none
//!     for any packet of a codec `ffprobe` cannot decode (AC-4, MPEG-H) or
//!     of an encrypted (`enca`) track, nor for the first AAC packet when no
//!     video track comes first, when 21 video packets or more are listed
//!     before it, or when it is a movie box sample of a movie with
//!     fragments (measured on crafted files; the cause is not established);
//!   - data and other text streams: none.
//! - A sample of duration 0 gets the fallback duration of its codec.
//! - In a listing of several edits, or of one at another rate, a packet of
//!   a track without composition offsets keeps the duration of the sample
//!   whose place in the tables it has in the listing, not its own sample's.
//! - The last sample of the tables keeps its stored duration too (an AC-3,
//!   E-AC-3 or MPEG audio one gets a frame). One of duration 0, or the last
//!   packet of a listing longer than the tables, when it is presented, lasts
//!   until the stream's duration as `ffprobe` reports it (the smallest of the media header's,
//!   the `stts` sum and the edits' durations added up; for a data or text
//!   stream other than a timecode without an edit list, at least the
//!   longest audio or video stream's, else the movie's), counted from its
//!   presentation time, edits included; one that starts at or after that
//!   end gets a frame (raw audio grouped into packets keeps its group's
//!   duration).
//! - The last packet of an audio track whose presentation ends inside it
//!   carries Skip Samples side data: the samples its frame decodes past
//!   that end (ISO/IEC 14496-12 8.6.6) as `discard_padding`. The end is the
//!   media edit's; without an edit list the iTunes gapless item's (its
//!   delay and samples), else the media header's duration; never past the
//!   samples' end. A frame is what the codec decodes one packet to, from
//!   its configuration or its first frame's header, never from the
//!   samples' timing (AAC, MPEG audio, AC-3, E-AC-3), or the sample's
//!   duration when that is longer; the padding and the first packet's
//!   skip are counted at the decoder's output rate (twice the core's with
//!   SBR). A listing of several edits counts the rest of the
//!   frame its last presented packet is cut to. With a leading empty edit,
//!   `ffprobe` moves the packet later by the empty edit but not the end
//!   (`KD-FF9-EMPTY-EDIT-PADDING`); CoreAV moves neither.
//! - A track whose samples all last 0 ticks lists no packet.
//!
//! # Edit lists
//!
//! A track with one media edit (and at most a leading empty one) is
//! listed as `ffprobe` applies the edit (`docs/design/edit-lists.md`, "What
//! `ffprobe` lists", whose rules hold for these lists too):
//!
//! - video and other non-audio tracks: from the last sync sample at or
//!   before the first sample that lasts past the media time; times are
//!   moved so that the smallest composition time at or after the media
//!   time (else that sample's), not the media time, starts the
//!   presentation (`KD-EDIT-SNAP`); a sample whose composition time is
//!   outside the edit's window is marked discarded; a track with no sample
//!   past the media time lists nothing;
//! - audio: from the first sample that lasts past one second before the
//!   media time, or starts at or after it; the first packet's skip side
//!   data, and the stream's `initial_padding`, count the samples from its
//!   start to the media time, or are the iTunes gapless delay when the file
//!   has one;
//! - an edit that ends before the media ends the listing at the first sync
//!   sample at or after its last presented sample (the second with a `ctts`
//!   box).
//!
//! A track whose samples are all in movie fragments keeps its decode times
//! (no snap), and its samples are never marked discarded.
//!
//! A track with several edits, or one at another rate than 1, which `ffprobe`
//! ignores, in a movie without fragments is listed by that note's model,
//! rules 1 to 9: each media edit in turn, from its preroll sample to the
//! sync sample shown after its last presented one, its times anchored on
//! the first edit's snap and on each later edit's first sample's decode
//! time, so that a sample can be listed several times.
//!
//! Composition offsets of a version 0 `ctts` are read signed, as `ffprobe`
//! reads them (`KD-CTTS-UNSIGNED`): a negative one moves its sample's times
//! 2^32 ticks back and, as any negative offset, every decode time back.
//!
//! # Packet order and flags
//!
//! - Interleaving: each track's next packet is taken in turn, in stream
//!   order, against the best so far; within a second of each other (by
//!   decode times as listed, moved back by the smallest negative
//!   composition offset) the one stored first wins, else the one due
//!   first. The comparison is pairwise, so the result depends on the
//!   stream order, as `ffprobe`'s does.
//! - An AC-3 or E-AC-3 packet is listed when the next one of its track has
//!   been taken, after any packet of another track taken in between; the
//!   last ones at the end.
//! - Audio of constant-size samples is grouped into packets of up to 1,024
//!   ticks of one chunk, as raw audio; a coded format's frames (AAC, AC-3
//!   and the like) are listed one by one even when all have one size.
//! - Every packet of a data track is a key packet; an empty sync sample
//!   table counts as none, every sample a sync sample.
//! - A packet of a sample whose sample description is encrypted (`encv`,
//!   `enca`) carries `Encryption info` side data. Only the first
//!   description's type is known; a fragment naming another (the clear
//!   lead-in of a DRM stream) is taken as clear.
//! - QuickTime compressed audio stored one sample per audio sample (IMA
//!   4:1, MACE, QDesign) is grouped in whole frames (the version 1 sound
//!   description's `samplesPerPacket` and `bytesPerFrame`, or the format's
//!   own), as many as fit in 1,024 samples, at least one.

use super::mkv::image;
use super::model::{Unit, Value, s, time};
use super::names;
use super::video::{self, VideoInfo};
use super::{Entries, Packet, PacketSource, Report, SideData, Stream, StreamKind};
use crate::compat::{self, ratio};
use crate::error::Failure;
use crate::names as cnames;
use coreav_isobmff::{Allowlist, Budget, Codec, Limits, Movie, Source, Track, TrackKind};
use std::cell::RefCell;
use std::collections::VecDeque;

/// How many packets of each track are read ahead of the listing.
const LOOKAHEAD: usize = 16;

/// How long, in ticks, the packets `ffprobe` groups samples of constant
/// size into last at most.
const GROUP_TICKS: u32 = 1024;

/// For an audio track of constant-size samples (linear PCM, and codecs such
/// as IMA ADPCM that QuickTime stores the same way) with no edit list or one
/// simple edit: how many samples make one packet, as `ffprobe` groups them
/// (up to [`GROUP_TICKS`] of one chunk; `KD-PCM`), and how far its
/// presentation and decode times lie from the media's, in its ticks.
/// `None` for every other track, listed sample by sample.
fn grouping(movie: &Movie, track: &Track, step: Option<i64>) -> Option<Group> {
    let samples = group_samples(track, step)?;
    let (pts, dts) = shifts_of(movie, track)?;
    Some(Group {
        samples,
        pts,
        dts,
        frame: sound_frame(track),
    })
}

/// How many samples of an audio track of constant-size samples make one
/// packet, whatever its edit list; `step` is what one of them lasts.
fn group_samples(track: &Track, step: Option<i64>) -> Option<u32> {
    if track.kind != TrackKind::Audio || framed(track) {
        return None;
    }
    track.constant_sample_size()?;
    let step = u32::try_from(step?).ok().filter(|s| *s > 0)?;
    // Whole compressed frames, at least one.
    Some(match sound_frame(track) {
        Some((per_frame, _)) => (GROUP_TICKS / step / per_frame)
            .max(1)
            .saturating_mul(per_frame),
        None => (GROUP_TICKS / step).max(1),
    })
}

/// How [`grouping`] lists a track.
#[derive(Clone, Copy, Debug)]
struct Group {
    /// Samples per packet.
    samples: u32,
    /// Presentation time shift, in the track's ticks.
    pts: i64,
    /// Decode time shift.
    dts: i64,
    /// Samples and bytes of one compressed frame, when the samples are
    /// audio samples of a compressed QuickTime format.
    frame: Option<(u32, u32)>,
}

/// For QuickTime compressed audio whose samples are single audio samples
/// (`stsz` of 1): the samples and bytes of one compressed frame, from a
/// version 1 sound description, else the format's own (IMA 4:1, 64
/// samples in 34 bytes a channel; MACE 3:1 and 6:1, 6 samples in 2 and 1).
fn sound_frame(track: &Track) -> Option<(u32, u32)> {
    if track.constant_sample_size() != Some(1) {
        return None;
    }
    let d = &track.description;
    d.sound_packet.or_else(|| {
        let channels = d.channels.filter(|c| *c > 0)?;
        let (samples, bytes) = match &d.fourcc.0 {
            b"ima4" => (64, 34),
            b"MAC3" => (6, 2),
            b"MAC6" => (6, 1),
            _ => return None,
        };
        Some((samples, channels.checked_mul(bytes)?))
    })
}

/// A run of [`grouping`]'s compressed frames as one packet: where its
/// bytes are and how many, from the samples the run starts into its chunk
/// (`chunk`: the run offset the chunk starts at, as the tables count one
/// byte a sample, and where the previous run ended in those units).
fn frame_packet(
    run: &coreav_isobmff::SampleRun,
    (per_frame, frame_bytes): (u32, u32),
    chunk: &mut (u64, u64),
) -> Option<(u64, u32)> {
    // A run that does not continue the previous one starts a chunk.
    if run.offset != chunk.1 {
        chunk.0 = run.offset;
    }
    chunk.1 = run.offset.checked_add(u64::from(run.count))?;
    let into = run.offset.checked_sub(chunk.0)?;
    let per_frame = u64::from(per_frame.max(1));
    let offset = chunk
        .0
        .checked_add((into / per_frame).checked_mul(u64::from(frame_bytes))?)?;
    let frames = u64::from(run.count).div_ceil(per_frame);
    let size = u32::try_from(frames.checked_mul(u64::from(frame_bytes))?).ok()?;
    Some((offset, size))
}

/// Whether a track's samples are whole frames of a coded audio format,
/// which `ffprobe` lists one by one even when every frame has the same size
/// (an AAC track of silence, constant-rate AC-3).
fn framed(track: &Track) -> bool {
    matches!(
        track.description.codec,
        Codec::Aac | Codec::Mp3 | Codec::Opus | Codec::Flac
    ) || matches!(
        &track.description.fourcc.0,
        b"mp4a"
            | b"enca"
            | b"ac-3"
            | b"ec-3"
            | b"ac-4"
            | b"alac"
            | b"dtsc"
            | b"dtse"
            | b"dtsh"
            | b"dtsl"
            | b"samr"
            | b"sawb"
            | b"mha1"
            | b"mhm1"
            | b"Opus"
            | b"fLaC"
            | b".mp3"
    )
}

fn shifts_of(movie: &Movie, track: &Track) -> Option<(i64, i64)> {
    match track.edit_list {
        coreav_isobmff::EditList::None => Some((0, 0)),
        coreav_isobmff::EditList::Simple {
            empty, media_time, ..
        } => {
            let den = u128::from(movie.timescale.max(1));
            let ticks = u128::from(empty) * u128::from(track.timescale);
            let lead = i64::try_from((ticks + den / 2) / den).ok()?;
            let shift = lead.checked_sub(media_time.max(0))?;
            Some((shift, shift))
        }
        _ => None,
    }
}

/// A group of audio samples as one packet.
fn pcm_packet(
    run: &coreav_isobmff::SampleRun,
    pts_shift: i64,
    dts_shift: i64,
) -> coreav_isobmff::Packet {
    let count = run.count.max(1);
    let cts = run.dts.saturating_add(run.composition_offset);
    let pts = cts.saturating_add(pts_shift);
    coreav_isobmff::Packet {
        sample: run.first_sample,
        offset: run.offset,
        size: run.sample_size.saturating_mul(count),
        dts: run.dts,
        cts,
        duration: run.sample_duration.saturating_mul(count),
        keyframe: run.keyframe,
        pts: Some(coreav_isobmff::Rational::from_int(i128::from(pts))),
        presentation_dts: Some(coreav_isobmff::Rational::from_int(i128::from(
            run.dts.saturating_add(dts_shift),
        ))),
        presented: true,
    }
}

/// `ffprobe`'s format name and long name for every ISO base media file.
const FORMAT_NAME: &str = "mov,mp4,m4a,3gp,3g2,mj2";
const FORMAT_LONG_NAME: &str = "QuickTime / MOV";

/// The most packets of a video that are read to count those before the start of
/// the last track, 4.75 seconds at 240 frames a second.
const BEFORE_LAST: usize = 1_140;

/// How many packets of each track are read for its start time: enough for
/// any reordering depth a stream declares.
const START_PACKETS: usize = 64;

/// A probed ISO base media file.
pub struct IsoProbed {
    /// Everything but the packets.
    pub report: Report,
    /// The movie the packets are listed from.
    pub movie: Movie,
    /// Per track, the samples the first packet skips.
    pub priming: Vec<i64>,
    /// Per track, what the packet listing takes from its stream's entries.
    pub ends: Vec<Listed>,
    /// Per track, how far decode times are moved back so that no
    /// composition offset is negative. A source I/O or limit error is
    /// returned by the packet listing, not the report.
    pub shifts: Result<Vec<i64>, coreav_isobmff::Error>,
    /// Per track, the decode step of its first samples.
    pub steps: Vec<Option<i64>>,
    /// The cover pictures' streams: index, position and size of the one
    /// packet each, which `ffprobe` lists before every other. No position
    /// for a compressed movie box, whose offsets are in the inflated box,
    /// not in the file.
    pub covers: Vec<(usize, Option<u64>, u64)>,
    /// The chapter picture tracks ([`super::iso_meta::IsoMeta::chapter_pictures]`), by
    /// index.
    pub pictures: Vec<usize>,
}

/// What the packet listing takes from a stream's entries.
#[derive(Clone, Copy, Debug, Default)]
pub struct Listed {
    /// `duration_ts`.
    pub duration: Option<i64>,
    /// `r_frame_rate`, a nonzero fraction.
    pub rate: Option<(u64, u64)>,
    /// `sample_rate`, when known.
    pub sample_rate: Option<i64>,
}

impl Listed {
    fn of(stream: &Stream, duration: Option<i64>) -> Self {
        let sample_rate = stream.entries.iter().find_map(|(k, v)| match (k, v) {
            (&"sample_rate", Value::Unit(r, Unit::Hertz)) if *r > 0 => Some(*r),
            _ => None,
        });
        Self {
            duration,
            rate: stream.r_frame_rate(),
            sample_rate,
        }
    }
}

/// Keeps malformed-input scan termination distinct from a source or limit failure.
fn quiet(error: coreav_isobmff::Error) -> Result<(), coreav_isobmff::Error> {
    match error {
        error @ (coreav_isobmff::Error::Io(_) | coreav_isobmff::Error::LimitExceeded { .. }) => {
            Err(error)
        }
        _ => Ok(()),
    }
}

/// How far `ffprobe` moves a track's decode times back: the most negative
/// composition offset of a `ctts` (ISO/IEC 14496-12 8.6.1.3), read signed
/// whatever its version (`KD-CTTS`, `KD-CTTS-UNSIGNED`), so that no packet
/// is presented before it is decoded; 0 when no offset is negative.
/// Source I/O and limit errors fail the listing instead of using a partial shift.
fn dts_shift<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Result<i64, coreav_isobmff::Error> {
    if track.ctts_signed().is_none() {
        return Ok(0);
    }
    let mut budget = Budget::new(limits);
    let mut shift = 0;
    let scan = movie
        .packets(track.index, &mut *source, limits, &mut budget)
        .and_then(|packets| {
            for packet in packets {
                let packet = signed_offsets(track, packet?);
                shift = shift.max(packet.dts.saturating_sub(packet.cts));
            }
            Ok(())
        });
    if let Err(error) = scan {
        quiet(error)?;
    }
    Ok(shift)
}

/// A sample of a version 0 `ctts` read unsigned whose offset, read signed
/// as `ffprobe` reads it, is negative: its composition and presentation
/// times 2^32 ticks earlier (`KD-CTTS-UNSIGNED`).
fn signed_offsets(track: &Track, mut p: coreav_isobmff::Packet) -> coreav_isobmff::Packet {
    const WRAP: i64 = 1 << 32;
    if track.ctts_signed() == Some(false) && p.cts.saturating_sub(p.dts) >= WRAP / 2 {
        p.cts = p.cts.saturating_sub(WRAP);
        let by = coreav_isobmff::Rational::from_int(-i128::from(WRAP));
        p.pts = p.pts.and_then(|t| t.checked_add(by));
    }
    p
}

/// Reads video rates without building reports or scanning all samples for DTS shifts.
#[cfg(feature = "transcode")]
pub(super) fn frame_rates<S: Source>(source: &mut S) -> Result<Vec<(usize, String)>, Failure> {
    let limits = Limits::default();
    let movie = coreav_isobmff::probe(&mut *source, &limits, &Allowlist::listing())
        .map_err(Failure::library)?;
    movie
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video)
        .map(|track| {
            let head = head(&movie, track, &mut *source, &limits).map_err(Failure::library)?;
            let info = video_info(track, &head, &mut *source).unwrap_or_default();
            let (real, _) = video_rates(&movie, track, &head, &info, None);
            Ok((track.stream_index, real))
        })
        .collect()
}

/// Whether the movie has fragments or announces them.
#[cfg(feature = "transcode")]
pub(super) fn is_fragmented<S: Source>(source: &mut S) -> Result<bool, Failure> {
    let limits = Limits::default();
    let movie = coreav_isobmff::probe(source, &limits, &Allowlist::listing());
    Ok(movie.map_err(Failure::library)?.fragmented)
}

/// Whether FFmpeg stops looking for the starts of the tracks before it has read
/// any sound of one that states its start by its first packet alone, without an
/// edit list. It stops once three or more packets of a video span five seconds,
/// each counted with the average duration of the whole track. A long pause makes
/// a few packets enough, wherever it is.
#[cfg(feature = "transcode")]
pub(super) fn sound_is_read_late<S: Source>(
    source: &mut S,
    stream_index: usize,
) -> Result<bool, Failure> {
    let limits = Limits::default();
    let movie = coreav_isobmff::probe(&mut *source, &limits, &Allowlist::listing())
        .map_err(Failure::library)?;
    let mut sounds = Vec::new();
    for track in &movie.tracks {
        if track.kind != TrackKind::Audio || track.edit_list != coreav_isobmff::EditList::None {
            continue;
        }
        // The start of AC-3 is known from the second packet on.
        let known = usize::from(matches!(track.description.codec, Codec::Ac3 | Codec::Eac3));
        let mut budget = Budget::new(&limits);
        let packets = movie.packets(track.index, &mut *source, &limits, &mut budget);
        if let Some(Ok(packet)) = packets.ok().and_then(|mut packets| packets.nth(known)) {
            sounds.push((listed_micros(Some(track), &packet, 0), packet.offset));
        }
    }
    let mut videos = movie.tracks.iter();
    let video = videos.find(|track| track.stream_index == stream_index);
    let (Some(video), false) = (video, sounds.is_empty()) else {
        return Ok(false);
    };
    let mut budget = Budget::new(&limits);
    let packets = movie.packets(video.index, &mut *source, &limits, &mut budget);
    let mut count = 0_i128;
    let mut before = vec![0_i128; sounds.len()];
    let mut span: Option<(i64, i64)> = None;
    for packet in packets.map_err(Failure::library)?.map_while(Result::ok) {
        count += 1;
        let due = (listed_micros(Some(video), &packet, 0), packet.offset);
        for (sound, before) in sounds.iter().zip(&mut before) {
            if *before + 1 == count && listed_first(due, *sound) {
                *before = count;
            }
        }
        let end = packet.dts.saturating_add(packet.duration.into());
        let (_, last) = span.get_or_insert((packet.dts, end));
        *last = (*last).max(end);
    }
    let lasts = span.map_or(0, |(first, end)| i128::from(end) - i128::from(first));
    let enough = 5 * i128::from(video.timescale) * count;
    Ok(before
        .iter()
        .any(|read| *read > 2 && (read - 1) * lasts >= enough))
}

/// Whether the rate that `ffprobe` lists for the video at `stream_index` is
/// clear: it stays the same with the limits of [`Listing`], which are fitted to
/// FFmpeg's answers, moved to either side, and with a few packets more or fewer
/// before the last track. Another video moves the number of packets in ways
/// that are not known. FFmpeg's rate for a movie with fragments is not known
/// well enough, nor is its start for one that only announces them.
#[cfg(feature = "thumbnail")]
pub(super) fn rate_is_clear<S: Source>(
    source: &mut S,
    stream_index: usize,
) -> Result<bool, Failure> {
    const MORE: usize = 3;
    let limits = Limits::default();
    let movie = coreav_isobmff::probe(&mut *source, &limits, &Allowlist::listing())
        .map_err(Failure::library)?;
    let mut videos = movie.tracks.iter().filter(|t| t.kind == TrackKind::Video);
    let (Some(track), None) = (videos.next(), videos.next()) else {
        return Ok(false);
    };
    if track.stream_index != stream_index || movie.fragmented {
        return Ok(false);
    }
    let head = head(&movie, track, &mut *source, &limits).map_err(Failure::library)?;
    let info = video_info(track, &head, &mut *source).unwrap_or_default();
    let Some(before) = times_before_last(&movie, track, &head, &mut None, source, &limits) else {
        return Ok(true);
    };
    let mut budget = Budget::new(&limits);
    let packets = movie.packets(track.index, &mut *source, &limits, &mut budget);
    let (times, mut shown): (Vec<i64>, Vec<i64>) =
        (packets.map_err(Failure::library)?.map_while(Result::ok))
            .map(|packet| (packet.dts, packet.cts))
            .unzip();
    shown.sort_unstable();
    let more = times.get(..before.len() + MORE).unwrap_or(&times);
    let fewer = before.get(..before.len().saturating_sub(MORE));
    let usual = Listing::new(&before);
    let rate = |listing| video_rates(&movie, track, &head, &info, Some(listing)).0;
    let listed = rate(usual);
    // FFmpeg lists the timescale for some videos whose common step gives this.
    let average = super::parse_rate(&video_rates(&movie, track, &head, &info, None).1);
    if super::parse_rate(&listed).is_none_or(|(frames, seconds)| frames < seconds)
        || !pauses_leave_rate(&times, &shown, track.timescale, average, usual)
    {
        return Ok(false);
    }
    Ok([
        Listing {
            most: 0.03,
            ..usual
        },
        Listing {
            most: 0.08,
            ..usual
        },
        Listing {
            fits: 0.014,
            ..usual
        },
        Listing {
            faster: true,
            ..usual
        },
        Listing::new(more),
        Listing::new(fewer.unwrap_or_default()),
    ]
    .into_iter()
    .all(|listing| rate(listing) == listed))
}

/// Whether pauses between the packets at `times`, those of the whole track,
/// leave no doubt about the rate that [`real_rate`] finds. FFmpeg seems to stop
/// reading for the rate about 5 seconds after the third packet, by no rule that
/// is known in full. That matters only where [`RATE_TIMES`] fit no standard
/// rate. The packets that count then may reach 1.8 seconds past the third, or
/// 3.2 where they fit none either, and one to three fewer must give the same
/// rate. The limits are chosen from recordings that match FFmpeg, whose packets
/// reach 1.35 and 3.12 seconds.
///
/// Where they fit none, or one above [`super::FASTEST_LISTED`], an encode takes an
/// `average` below 70 frames a second ([`super::Stream::decoded_rate`]). Pauses
/// can pull that so low that packets at the usual distance share a frame. No
/// slower standard rate may then fit the first eight or more packets: FFmpeg
/// could have stopped there and would encode at that rate. In the two recordings
/// with such an average none fits more than six. Packets without a pause between
/// the frames they show, at the times `shown` in order, are all read: a change to
/// or from slow motion is not one, nor is a decode time moved by reordering.
#[cfg(feature = "thumbnail")]
fn pauses_leave_rate(
    times: &[i64],
    shown: &[i64],
    timescale: u32,
    average: Option<(u64, u64)>,
    listing: Listing<'_>,
) -> bool {
    const FEWEST: usize = 8;
    // A pause is longer than one part in this many of a second: 99 frames that far
    // apart reach 4.9 seconds.
    const PAUSE: i128 = 20;
    let tb = (1, i64::from(timescale.max(1)));
    let slowest = listing.slowest.first().copied().unwrap_or(0.0);
    let found = |times: &[i64]| {
        let estimate = super::mkv::estimate_rate_on(times, tb, listing.fit(slowest));
        match estimate? {
            super::mkv::Estimate::Standard(n, d) | super::mkv::Estimate::Base(n, d, true) => {
                Some((n, d))
            }
            super::mkv::Estimate::Base(_, _, false) => None,
        }
    };
    let encoded = |(frames, seconds)| frames <= super::FASTEST_LISTED * seconds;
    let merged = || {
        let mut gaps: Vec<_> = times
            .windows(2)
            .filter_map(|w| match w {
                [a, b] => b.checked_sub(*a),
                _ => None,
            })
            .collect();
        gaps.sort_unstable();
        let gap = gaps.get(gaps.len() / 2).map_or(0, |gap| i128::from(*gap));
        average.is_some_and(|(frames, seconds)| {
            let (frames, seconds) = (i128::from(frames), i128::from(seconds));
            frames < 70 * seconds && 2 * gap * frames < i128::from(tb.1) * seconds
        })
    };
    let all = times.get(..RATE_TIMES.end).unwrap_or(times);
    let shown = shown.get(..RATE_TIMES.end).unwrap_or(shown);
    let paused = shown.windows(2).any(|w| match w {
        [a, b] => i128::from(b.saturating_sub(*a)) * PAUSE > i128::from(tb.1),
        _ => false,
    });
    // Whether an encode at the `rate` of `read` keeps the frames apart, or FFmpeg
    // could not have found a slower one with fewer packets.
    let apart = |rate: Option<_>, read: &[i64]| {
        let slower = |count| (read.get(..count).and_then(found)).is_some_and(encoded);
        rate.is_some_and(encoded) || !merged() || !paused || !(FEWEST..read.len()).any(slower)
    };
    let rate = found(all);
    if rate.is_some() {
        return apart(rate, all);
    }
    let usual = times
        .get(..super::mkv::rate_window(times, tb))
        .unwrap_or(times);
    let read = Some(listing.before)
        .filter(|before| before.len() > usual.len())
        .unwrap_or(usual);
    let (Some(third), Some(last)) = (read.get(2), read.last()) else {
        return true;
    };
    let rate = found(read);
    let tenths = if rate.is_some() { 18 } else { 32 };
    let reach = i128::from(last.saturating_sub(*third)) * 10;
    let same = |count| read.get(..count).is_none_or(|read| found(read) == rate);
    if reach >= i128::from(tb.1) * tenths
        || !(1..=3).all(|fewer| same(read.len().saturating_sub(fewer)))
    {
        return false;
    }
    apart(rate, usual)
}

/// Probes `source` as ISO base media.
pub(super) fn probe<S: Source>(
    source: &mut S,
    size: u64,
    name: &str,
    limits: &Limits,
    purpose: super::Purpose,
) -> Result<IsoProbed, Failure> {
    let probed = crate::probe::run_source_limited(
        &mut *source,
        size,
        &Allowlist::listing(),
        true,
        false,
        limits,
    )?;
    let movie = &probed.movie;
    let mut report = Report {
        iso_clean_aperture: movie.tracks.iter().any(|track| {
            std::iter::once(&track.description)
                .chain(&track.later_descriptions)
                .any(|description| {
                    !description.visual_children_complete
                        || description
                            .entry_boxes
                            .iter()
                            .any(|entry| entry.kind.0 == *b"clap")
                })
        }),
        ..Report::default()
    };
    let mut aac_qualified = true;
    let mut summary_complete = !movie.has_fragments();
    // The iTunes gapless tag gives the AAC priming of a file without an
    // edit list, which `ffprobe` skips as the edit list's (ISO/IEC 14496-12
    // 8.6.6 does it for files with one).
    let gapless = movie
        .itunes_gapless(&mut *source)
        .map_err(Failure::library)?
        .map(|g| i64::from(g.encoder_delay))
        .filter(|d| *d > 0);
    let mut priming = Vec::with_capacity(movie.tracks.len());
    let mut shifts = Vec::with_capacity(movie.tracks.len());
    let mut steps = Vec::with_capacity(movie.tracks.len());
    // Tags, dispositions, extradata sizes, chapters and protected entries,
    // as `ffprobe` reads them from the boxes (`iso_meta`).
    let meta = super::iso_meta::read(movie, &mut *source, limits)?;
    report.iso_names_supported = Some(meta.names_supported);
    report.tags_incomplete = !meta.tags_complete;
    report.iso_track_names.clone_from(&meta.track_names);
    report.iso_tags_unread = meta.tags_unread;
    report.iso_boxed_tags_unread = meta.boxed_tags_unread;
    report.replaced_texts.clone_from(&meta.replaced_texts);
    report
        .iso_track_tags_unread
        .clone_from(&meta.track_tags_unread);
    report.chapters_incomplete = meta.chapters_incomplete;
    report.chapters_converted = meta.chapters_converted;
    // `ffprobe` reads an edit's duration as signed and does not open a file
    // where one is negative. A start past the signed range wraps there.
    let signed_edits = movie.tracks.iter().all(|t| {
        let mut durations = t.edits.iter().map(|e| e.segment_duration);
        durations.all(|d| i64::try_from(d).is_ok())
            && t.rounded_presentation_offset(movie.timescale)
                .is_some_and(|start| i64::try_from(start).is_ok())
    });
    let mut copy_starts = Vec::new();
    let mut shown_starts = Vec::new();
    let mut first_starts = Vec::new();
    let mut last = None;
    for (i, original) in movie.tracks.iter().enumerate() {
        // A protected entry is described by the format it wraps, as
        // `ffprobe` reports it.
        let unwrapped = meta
            .protected
            .get(i)
            .and_then(Option::as_ref)
            .map(|p| unprotected(original, p));
        let track = unwrapped.as_ref().unwrap_or(original);
        summary_complete &= track.descriptions == 1
            && !track.external_data
            && unwrapped.is_none()
            && !matches!(&track.description.fourcc.0, b"avc3" | b"MAC3" | b"MAC6")
            && (track.description.fourcc.0 != *b"hev1" || track.kind == TrackKind::Video)
            && track.description.codec != Codec::Av1
            && !track
                .description
                .entry_boxes
                .iter()
                .any(|config| config.kind.0 == *b"clap")
            && (track.description.codec != Codec::Pcm
                || matches!(&track.description.fourcc.0, b"ipcm" | b"fpcm"));
        if track.description.codec == Codec::Aac {
            aac_qualified &= matches!(
                track.description.profile,
                Some(coreav_isobmff::Profile::Aac {
                    object_type: 2,
                    sbr: false,
                    ps: false,
                })
            ) && track
                .description
                .codec_config
                .as_ref()
                .filter(|config| config.kind.0 == *b"esds")
                .and_then(|config| esds_config(&config.data))
                .is_some_and(coreav_isobmff::aac_has_explicit_no_sbr);
        }
        let mut head = head(movie, track, &mut *source, limits).map_err(Failure::library)?;
        let before = times_before_last(movie, track, &head, &mut last, source, limits);
        let skip = if track.kind != TrackKind::Audio {
            0
        } else if let Some(first) = head.first_pts.filter(|p| *p < 0) {
            first.checked_neg().unwrap_or(0)
        } else if track.edit_list == coreav_isobmff::EditList::None {
            gapless.unwrap_or(0)
        } else {
            0
        };
        if skip > 0 {
            head.start = head.first_pts.and_then(|p| p.checked_add(skip));
        }
        // Presentation starts after the leading empty edits, in the track's
        // ticks, whatever media edits follow. For lists beyond the simple
        // model `ffprobe` states other starts in a movie with fragments, and
        // none of a track without samples or where it does not open the file.
        let simple = matches!(track.edit_list, coreav_isobmff::EditList::Simple { .. });
        let from_packets = head.start;
        if track.edit_list != coreav_isobmff::EditList::None
            && (simple || (!movie.has_fragments() && signed_edits && head.first.is_some()))
            && movie.timescale > 0
        {
            let start = track
                .rounded_presentation_offset(movie.timescale)
                .and_then(|start| i64::try_from(start).ok());
            if simple {
                summary_complete &=
                    track.kind != TrackKind::Video || (head.start.is_some() && head.start == start);
            }
            head.start = start;
        }
        copy_starts.push(if simple { head.start } else { from_packets });
        let shown = shown_start(movie, track, from_packets, &mut *source, limits);
        shown_starts.push(shown.map_err(Failure::library)?);
        first_starts.push(head.first_pts.filter(|_| !head.moved));
        shifts.push(dts_shift(movie, track, &mut *source, limits));
        steps.push(head.steps.first().copied());
        let undecoded = undecoded(movie, track);
        let mut info = if undecoded.is_some() && track.description.codec == Codec::H264 {
            Some(VideoInfo {
                has_b_frames: Some(0),
                ..VideoInfo::default()
            })
        } else {
            video_info(track, &head, &mut *source)
        };
        // A `fiel` box, applied below, overrules the pictures.
        let boxed = meta.field_orders.get(i).copied().flatten();
        if let Some(info) = info
            .as_mut()
            .filter(|_| boxed.is_none() && undecoded.is_none())
        {
            if track.description.codec == Codec::H264 && info.field_order.is_none() {
                info.field_order = first_field_order(movie, track, &head, &mut *source, limits);
            }
        }
        if track.kind == TrackKind::Video {
            let mut intervals = head.decode_times.windows(2).map(|pair| {
                pair.first()
                    .zip(pair.get(1))
                    .and_then(|(a, b)| b.checked_sub(*a))
            });
            let first = intervals.next().flatten();
            summary_complete &= (head.decode_times.len() < 2
                || first.is_some_and(|first| first > 0))
                && intervals.all(|interval| interval.is_some() && interval == first);
            if track.description.codec == Codec::H264 {
                summary_complete =
                    summary_complete && avc_summary_authority(track, &head, &mut *source, limits);
                let entry = track
                    .description
                    .width
                    .zip(track.description.height)
                    .map(|(w, h)| (u32::from(w), u32::from(h)));
                summary_complete &= info
                    .as_ref()
                    .is_some_and(|v| v.coded_size.is_some() && v.coded_size == entry);
            }
            if track.description.fourcc.0 == *b"hev1" {
                let entry = track
                    .description
                    .width
                    .zip(track.description.height)
                    .map(|(width, height)| (u32::from(width), u32::from(height)));
                summary_complete &= purpose == super::Purpose::Summary
                    && movie.tracks.len() == 1
                    && meta.covers.is_empty()
                    && track.description.parameter_set_size == entry
                    && info
                        .as_ref()
                        .is_some_and(|info| info.coded_size.is_some() && info.coded_size == entry);
                if summary_complete {
                    summary_complete = hevc_summary_authority(movie, track, &mut *source, limits)
                        .map_err(Failure::library)?;
                }
            }
        }
        let aspect = match track.description.codec {
            Codec::Av1 => super::SummaryAspect::Complete {
                codec: Some((1, 1)),
            },
            Codec::Vp9 => super::SummaryAspect::Complete { codec: None },
            _ if matches!(
                codec_name(movie, track).as_deref(),
                Some("h264" | "hevc" | "mpeg1video" | "mpeg2video" | "mpeg4")
            ) =>
            {
                info.as_ref()
                    .map_or(super::SummaryAspect::Unverified, |v| match v.sar {
                        video::Aspect::Ratio(num, den) => super::SummaryAspect::Complete {
                            codec: Some((num, den)),
                        },
                        video::Aspect::Unspecified => {
                            super::SummaryAspect::Complete { codec: None }
                        }
                        video::Aspect::Unverified => super::SummaryAspect::Unverified,
                    })
            }
            _ => super::SummaryAspect::Unverified,
        };
        report.summary_aspects.push(aspect);
        if let (Codec::H264 | Codec::Hevc, Some(w), Some(h)) = (
            track.description.codec,
            track.description.width,
            track.description.height,
        ) {
            let index = report.streams.len();
            let size = (w.into(), h.into());
            let coded = info
                .as_ref()
                .and_then(|info| match track.description.codec {
                    Codec::H264 => info.h264_whole,
                    _ => info.coded_size,
                });
            report.other_sizes.push((index, size, coded == Some(size)));
        }
        let mut audio_header = Vec::new();
        if matches!(&track.description.fourcc.0, b"ac-3" | b"ec-3") {
            if let Some((offset, size)) = head.first {
                audio_header.resize(usize::try_from(size.min(256)).unwrap_or(0), 0);
                if source.read_exact_at(offset, &mut audio_header).is_err() {
                    audio_header.clear();
                }
            }
        }
        report
            .time_bases
            .push((1, i64::from(track.timescale.max(1))));
        if let Some(depth) = info.as_mut().and_then(|info| info.has_b_frames.as_mut()) {
            if *depth > 0 && track.description.codec == Codec::H264 && replayed(movie, track) {
                let replay = replay_depth(movie, track, &mut *source, limits);
                *depth = match (replay, track.edit_list) {
                    (Some(replay), _) => replay.max(*depth),
                    // A guess: the most common value.
                    (None, coreav_isobmff::EditList::Multiple) => MAX_REORDER,
                    (None, _) => *depth,
                };
            }
        }
        let frame_bit_rate = eac3_frame_bit_rate(track, &audio_header);
        let described = undecoded.as_ref().unwrap_or(track);
        let printed = info.as_ref().zip(before.as_deref()).map(|(info, before)| {
            let usual = Listing::new(before);
            let slowest = if movie.has_fragments() {
                &[0.0][..]
            } else {
                usual.slowest
            };
            let listing = Listing { slowest, ..usual };
            video_rates(movie, described, &head, info, Some(listing)).0
        });
        let mut stream = stream(movie, described, &head, info, frame_bit_rate);
        if track.kind == TrackKind::Video {
            let get =
                |key| {
                    stream.entries.iter().find(|(k, _)| *k == key).and_then(
                        |(_, value)| match value {
                            Value::Str(value) => Some(value.as_str()),
                            _ => None,
                        },
                    )
                };
            let real = get("r_frame_rate");
            summary_complete &= real.is_some()
                && real == get("avg_frame_rate")
                && !matches!(real, Some("0/0" | "1/0"));
        }
        super::metadata::downmix(&mut stream.entries, &audio_header);
        // The samples the first packet's side data skips; with a media
        // edit, counted from the first sample listed, not the first stored.
        let edited = track.edit_list != coreav_isobmff::EditList::None;
        let known = if edited && track.kind == TrackKind::Audio {
            edit_skip(movie, track, &head, gapless, &mut *source, limits)
                .map_err(Failure::library)?
        } else {
            Some(skip)
        };
        let initial = known.unwrap_or(if simple { 0 } else { skip });
        let stated = known.is_some() && edited && !movie.has_fragments();
        priming.push(if movie.has_fragments() { skip } else { initial });
        if initial > 0 || stated {
            if let Some((_, padding)) = stream
                .entries
                .iter_mut()
                .find(|(k, _)| *k == "initial_padding")
            {
                *padding = Value::Int(initial);
            }
        }
        if unwrapped.is_some() && meta.protection_headers {
            stream.side_data.push(SideData {
                typ: "encryption_initialization_data",
                entries: vec![("side_data_type", s("Encryption initialization data"))],
            });
        }
        if track.kind == TrackKind::Video
            && movie.has_fragments()
            && head.decode_times.len() < RATE_SKIP_FROM
        {
            report.guessed_rates.push(report.streams.len());
        }
        if let Some(rate) = printed {
            report.printed_rates.push((report.streams.len(), rate));
        }
        report.streams.push(stream);
    }
    report.format_tags = meta.format_tags;
    for (i, stream) in report.streams.iter_mut().enumerate() {
        if let Some(tags) = meta.stream_tags.get(i) {
            stream.tags.clone_from(tags);
        }
        if let Some(disposition) = meta.dispositions.get(i) {
            stream.disposition.clone_from(disposition);
        }
        if let Some(Some((scale, frame))) = meta.timecode_rates.get(i) {
            for (k, v) in &mut stream.entries {
                if *k == "avg_frame_rate" {
                    *v = s(format!("{scale}/{frame}"));
                }
            }
        }
        // A `fiel` box names the field order where the codec's own
        // configuration does not (H.265 written by `ffmpeg`, which adds
        // the box for an encoder that reports its order).
        if let Some(Some(order)) = meta.field_orders.get(i) {
            for (k, v) in &mut stream.entries {
                if *k == "field_order" && matches!(v, Value::Unset(_)) {
                    *v = s(*order);
                }
            }
        }
        if let Some(Some(layout)) = meta.pcm_layouts.get(i) {
            for (k, v) in &mut stream.entries {
                if *k == "channel_layout" {
                    *v = layout.clone().map_or(Value::Unset("unknown"), s);
                }
            }
        }
        stream.entries.retain(|(k, _)| *k != "extradata_size");
        if let Some(Some(n)) = meta.extradata_sizes.get(i) {
            let at = stream
                .entries
                .iter()
                .position(|(k, _)| *k == "nb_read_packets")
                .map_or(stream.entries.len(), |p| p + 1);
            stream.entries.insert(at, ("extradata_size", int(*n)));
        }
    }
    let mut spans: Vec<Span> = report
        .streams
        .iter()
        .zip(&report.time_bases)
        .map(|(st, (_, ts))| {
            let get = |k: &str| {
                st.entries
                    .iter()
                    .find(|(key, _)| *key == k)
                    .and_then(|(_, v)| match v {
                        Value::Int(n) => Some(*n),
                        _ => None,
                    })
            };
            (st.kind, *ts, get("start_pts"), get("duration_ts"))
        })
        .collect();
    let mut unread = unread_text(movie, &spans, &shifts, &mut *source, limits);
    if !movie.fragmented && gapless.is_some() {
        // `ffprobe` then states a start of 0 for the audio too, which is not
        // done here.
        unread.clear();
    }
    let file_end = output_span(&spans);
    let lasting = without_unread(&mut spans, &unread);
    let [printed, listed] = printed_spans(movie, &spans, &first_starts, &mut *source, limits)
        .map_err(Failure::library)?;
    let (start, duration) = span(&spans);
    let mut decoded = spans.clone();
    let starts = movie.tracks.iter().zip(shown_starts);
    for ((track, shown), (.., start, _)) in starts.zip(&mut decoded) {
        if start_lost(movie, track, &mut *source, limits).map_err(Failure::library)? {
            *start = None;
        } else if shown.is_some() {
            *start = shown;
        }
    }
    report.decoded_start = span(&decoded).0.filter(|us| Some(*us) != start);
    let output_timing = lasting_span(&spans, lasting);
    for &i in &unread {
        if let (Some(stream), Some(&(_, timescale, ..))) = (report.streams.get_mut(i), spans.get(i))
        {
            state_times(stream, in_ticks(output_timing, timescale), timescale);
        }
    }
    report.format = format(
        movie,
        &probed,
        name,
        (start, duration),
        meta.stream_group_count,
    );
    report.iso_format_output = Some(format_timing(probed.size, output_timing));
    report.chapters = super::iso_meta::with_ends(file_end, meta.chapters);
    report.long_tags_differ = meta
        .long_tags_plain
        .is_some_and(|plain| !(plain && report.tags_are_plain()));
    let copied: Vec<_> = spans
        .iter()
        .zip(copy_starts)
        .zip(&movie.tracks)
        .map(|((&(kind, timescale, _, duration), start), track)| {
            // The start of an unread chapter track counts for no command.
            let start = start.filter(|_| !unread_chapters(movie, track));
            (kind, timescale, start, duration)
        })
        .collect();
    if copied != spans {
        report.copy_timing = Some(super::CopyTiming {
            format: format(movie, &probed, name, span(&copied), meta.stream_group_count),
            output: format_timing(probed.size, output_span(&copied)),
        });
    }
    summary_complete &= (start, duration) == output_timing
        && duration
            == movie
                .ffprobe_format_duration_micros()
                .and_then(|value| i64::try_from(value).ok());
    report.summary = if report.iso_clean_aperture {
        super::SummaryEvidence::Unsupported(
            "ISO clean-aperture metadata or visual layout is unqualified",
        )
    } else if !aac_qualified {
        super::SummaryEvidence::Unsupported(
            "AAC decoder extensions are not explicitly ruled out by the configuration",
        )
    } else if !summary_complete {
        super::SummaryEvidence::Unsupported(
            "ISO decoder properties or timing do not have a qualified summary model",
        )
    } else if !meta.summary_complete {
        super::SummaryEvidence::Unsupported("some ISO metadata cannot be summarized natively")
    } else if movie
        .tracks
        .iter()
        .any(|t| !t.warnings.is_empty() || hdr_boxes(&t.description.entry_boxes).is_none())
        || !movie.dropped.is_empty()
    {
        super::SummaryEvidence::Unsupported(
            "a damaged or unsupported ISO stream cannot be summarized natively",
        )
    } else {
        super::SummaryEvidence::Complete { start, duration }
    };
    let ends: Vec<Listed> = report
        .streams
        .iter()
        .zip(&spans)
        .map(|(st, (_, _, _, duration))| Listed::of(st, *duration))
        .collect();
    let in_file = !probed.movie.compressed;
    let covers = cover_streams(&mut report, &spans, &meta.covers, in_file);
    if printed != spans || listed != spans {
        let times = |&(.., start, duration): &Span| (start, duration);
        let tracks = printed
            .iter()
            .map(times)
            .zip(0..)
            .map(|(times, i)| (i, times));
        let covers = covers
            .iter()
            .map(|(i, _)| (*i, in_ticks(span(&printed), COVER_TIME_BASE)));
        let later = listed.iter().zip(&printed).zip(0..);
        let later = later.filter(|((listed, printed), _)| listed != printed);
        report.printed = Some(super::PrintedTiming {
            streams: tracks.chain(covers).collect(),
            listed: later.map(|((listed, _), i)| (i, times(listed))).collect(),
            format: format_timing(probed.size, output_span(&printed)),
        });
    }
    report.covers.clone_from(&covers);
    report.unlisted_covers.extend(&meta.unlisted_covers);
    let covers = covers
        .into_iter()
        .map(|(index, cover)| (index, in_file.then_some(cover.offset), cover.size))
        .collect();
    let pictures = probed
        .movie
        .tracks
        .iter()
        .filter(|t| meta.chapter_pictures.contains(&t.track_id))
        .map(|t| t.index)
        .collect();
    Ok(IsoProbed {
        report,
        movie: probed.movie,
        priming,
        ends,
        shifts: shifts.into_iter().collect(),
        steps,
        covers,
        pictures,
    })
}

/// The time base of a cover picture's stream.
const COVER_TIME_BASE: i64 = 90_000;

/// Appends the cover pictures as `ffprobe` lists them, those with a JPEG or PNG
/// header that can be read, and returns their streams.
fn cover_streams(
    report: &mut Report,
    spans: &[Span],
    covers: &[super::iso_meta::Cover],
    in_file: bool,
) -> Vec<(usize, super::CoverPlace)> {
    let times = in_ticks(span(spans), COVER_TIME_BASE);
    let mut out = Vec::new();
    for cover in covers {
        let place = super::CoverPlace {
            offset: cover.offset,
            size: u64::try_from(cover.data.len()).unwrap_or(u64::MAX),
            in_file,
            listed: true,
            readable: true,
            srgb: false,
        };
        match picture(&cover.data) {
            Some(picture) => out.push(cover_stream(report, &picture, place, times)),
            None => report.unlisted_covers.push(super::CoverPlace {
                listed: false,
                ..place
            }),
        }
    }
    out
}

fn picture(head: &[u8]) -> Option<image::Picture> {
    match head.get(..4)? {
        [0xff, 0xd8, ..] => image::jpeg(head),
        [0x89, b'P', b'N', b'G'] => image::png(head),
        _ => None,
    }
}

/// Appends one cover picture.
fn cover_stream(
    report: &mut Report,
    picture: &image::Picture,
    place: super::CoverPlace,
    (start, duration): super::Times,
) -> (usize, super::CoverPlace) {
    let index = report.streams.len();
    let mut stream = super::mkv::picture_stream(picture, index, start, duration, Vec::new());
    for (key, value) in &mut stream.entries {
        if *key == "id" {
            *value = s("0x0");
        }
    }
    report.streams.push(stream);
    report.time_bases.push((1, COVER_TIME_BASE));
    let streams = int(report.streams.len());
    for (key, value) in &mut report.format {
        if *key == "nb_streams" {
            *value = streams.clone();
        }
    }
    let srgb = picture.srgb;
    (index, super::CoverPlace { srgb, ..place })
}

/// Lists the unlisted cover pictures with the others in file order, as `ffmpeg`
/// does, also one that cannot be read ([`super::CoverPlace::readable`]).
pub fn list_all_covers<S: Source>(
    report: &mut Report,
    source: &mut S,
) -> Result<(), coreav_isobmff::Error> {
    let first = report
        .covers
        .first()
        .map_or(report.streams.len(), |(i, _)| *i);
    let mut listed = report.streams.split_off(first).into_iter();
    report.time_bases.truncate(first);
    let mut covers: Vec<_> = std::mem::take(&mut report.covers)
        .into_iter()
        .map(|(_, place)| (place, listed.next()))
        .chain(report.unlisted_covers.drain(..).map(|place| (place, None)))
        .collect();
    covers.sort_by_key(|(place, _)| place.offset);
    let len = source.len()?;
    let mut reads = image::HEADER_READS;
    for (place, listed) in covers {
        let index = report.streams.len();
        if let Some(mut stream) = listed {
            for (key, value) in &mut stream.entries {
                if *key == "index" {
                    *value = int(index);
                }
            }
            report.streams.push(stream);
            report.time_bases.push((1, COVER_TIME_BASE));
            report.covers.push((index, place));
            continue;
        }
        let end = place.offset.checked_add(place.size);
        let mut head = Vec::new();
        if place.in_file && end.is_some_and(|end| end <= len) {
            head = image::header(source, place.offset, place.size, &mut reads)?;
        }
        let picture = picture(&head).filter(|picture| picture.width > 0 && picture.height > 0);
        let readable = picture.is_some();
        let picture = picture.unwrap_or(image::Picture {
            codec: "mjpeg",
            width: 0,
            height: 0,
            pix_fmt: None,
            profile: None,
            bits: None,
            srgb: false,
            aspect: None,
        });
        let place = super::CoverPlace { readable, ..place };
        let cover = cover_stream(report, &picture, place, (None, None));
        report.covers.push(cover);
    }
    Ok(())
}

/// A track whose protected sample entry is described as the format it
/// wraps: the original sample entry type, its codec, and the codec
/// configuration box found in the entry.
fn unprotected(track: &Track, wrapped: &super::iso_meta::Protected) -> Track {
    let mut t = track.clone();
    let d = &mut t.description;
    d.fourcc = coreav_isobmff::FourCc(wrapped.original);
    let config = wrapped.config.as_ref();
    let oti = config
        .filter(|(kind, _)| kind == b"esds")
        .and_then(|(_, data)| object_type(data));
    d.codec = match &wrapped.original {
        b"avc1" | b"avc3" => Codec::H264,
        b"hvc1" | b"hev1" => Codec::Hevc,
        b"av01" => Codec::Av1,
        b"vp09" => Codec::Vp9,
        b"vp08" => Codec::Vp8,
        b"Opus" => Codec::Opus,
        b"fLaC" => Codec::Flac,
        b"mp4a" if matches!(oti, Some(0x69 | 0x6b)) => Codec::Mp3,
        b"mp4a" if matches!(oti, None | Some(0x40 | 0x66..=0x68)) => Codec::Aac,
        _ => Codec::Other,
    };
    if let Some((kind, data)) = config {
        d.codec_config = Some(coreav_isobmff::CodecConfig {
            kind: coreav_isobmff::FourCc(*kind),
            data: data.clone(),
        });
        if let Some(record) =
            coreav_isobmff::describe_config_record(coreav_isobmff::FourCc(*kind), data)
        {
            d.profile = record.profile;
            if record.parameter_set {
                d.parameter_set_color = Some(record.color);
            }
        } else if kind == b"esds" {
            d.profile = esds_config(data).and_then(coreav_isobmff::describe_audio_specific_config);
        }
    }
    t
}

/// The channel layout `ffprobe` names for `channels` channels of a track
/// that states no more: Opus's by the mapping family in its `dOps` box
/// (Opus in ISOBMFF 4.3.2).
fn count_layout(d: &coreav_isobmff::SampleDescription, channels: u32) -> Option<&'static str> {
    match d.codec {
        Codec::Alac => names::alac_layout(channels),
        Codec::Opus => {
            let family = d
                .codec_config
                .as_ref()
                .filter(|c| c.kind.0 == *b"dOps")
                .and_then(|c| c.data.get(10))
                .copied();
            names::opus_layout(channels.into(), family)
        }
        _ => names::default_layout(channels),
    }
}

/// The channel layout `ffprobe` names for an AAC track, from its
/// `AudioSpecificConfig` (ISO/IEC 14496-3 1.6.2.1): its
/// `channelConfiguration`, or for 0 the program config element of its
/// `GASpecificConfig` (4.4.1.1). `ffprobe` names an element list only as
/// below, measured on every layout `ffmpeg` encodes with one: a front
/// channel pair with an LFE is `2.1`, with a back pair `quad`; lists with
/// a front centre after the pair (hexagonal, 3.1, 6.0 and the others) are
/// not named. `None` when the track is not AAC or its configuration
/// cannot be read.
fn aac_layout(d: &coreav_isobmff::SampleDescription) -> Option<Option<&'static str>> {
    if d.codec != Codec::Aac {
        return None;
    }
    let config = d
        .codec_config
        .as_ref()
        .filter(|c| c.kind.0 == *b"esds")
        .and_then(|c| esds_config(&c.data))?;
    let mut bits = video::Bits::new(config);
    let mut object_type = bits.bits(5)?;
    if object_type == 31 {
        object_type = 32 + bits.bits(6)?;
    }
    if bits.bits(4)? == 15 {
        bits.bits(24)?;
    }
    let config = bits.bits(4)?;
    // Parametric stereo (object type 29) makes a mono core stereo
    // (ISO/IEC 14496-3 8.6.4).
    if config == 1 && object_type == 29 {
        return Some(Some("stereo"));
    }
    if config != 0 {
        return Some(u8::try_from(config).ok().and_then(names::aac_layout));
    }
    // `GASpecificConfig` of the general audio object types.
    if !matches!(object_type, 1..=4 | 6 | 7 | 17 | 19..=23) {
        return Some(None);
    }
    bits.bits(1)?;
    if bits.bits(1)? == 1 {
        bits.bits(14)?;
    }
    bits.bits(1)?;
    // `program_config_element()`.
    bits.bits(4 + 2 + 4)?;
    let front = bits.bits(4)?;
    let side = bits.bits(4)?;
    let back = bits.bits(4)?;
    let lfe = bits.bits(2)?;
    bits.bits(3 + 4)?;
    for width in [4, 4, 3] {
        if bits.bits(1)? == 1 {
            bits.bits(width)?;
        }
    }
    let mut pairs = |n: u32| -> Option<Vec<bool>> {
        (0..n)
            .map(|_| {
                let pair = bits.bits(1)? == 1;
                bits.bits(4)?;
                Some(pair)
            })
            .collect()
    };
    let front = pairs(front)?;
    let side = pairs(side)?;
    let back = pairs(back)?;
    Some(
        match (front.as_slice(), side.as_slice(), back.as_slice(), lfe) {
            ([true], [], [], 1) => Some("2.1"),
            ([true], [], [true], 0) => Some("quad"),
            _ => None,
        },
    )
}

/// What an AC-3 (`dac3`) or E-AC-3 (`dec3`) specific box says (ETSI TS
/// 102 366 F.4 and F.6): `ffprobe`'s name for the layout of the (first
/// independent) stream's channels, which the sample description counts,
/// the bit rate and `bsmod`, the service type.
struct Ac3Config {
    layout: Option<&'static str>,
    bit_rate: Option<i64>,
    service: u32,
}

fn ac3_config(d: &coreav_isobmff::SampleDescription) -> Option<Ac3Config> {
    let config = d.codec_config.as_ref()?;
    let mut bits = video::Bits::new(&config.data);
    let (bit_rate, service, acmod, lfe, dependent) = match &config.kind.0 {
        b"dac3" => {
            bits.bits(2 + 5)?;
            let service = bits.bits(3)?;
            let acmod = bits.bits(3)?;
            let lfe = bits.bits(1)? == 1;
            const KBPS: [i64; 19] = [
                32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576,
                640,
            ];
            let code = usize::try_from(bits.bits(5)?).ok()?;
            (KBPS.get(code).map(|k| k * 1000), service, acmod, lfe, 0)
        }
        b"dec3" => {
            let kbps = i64::from(bits.bits(13)?);
            bits.bits(3)?;
            bits.bits(2 + 5 + 1 + 1)?;
            let service = bits.bits(3)?;
            let acmod = bits.bits(3)?;
            let lfe = bits.bits(1)? == 1;
            bits.bits(3)?;
            let dependent = bits.bits(4)?;
            (Some(kbps * 1000), service, acmod, lfe, dependent)
        }
        _ => return None,
    };
    let [plain, with_lfe]: [Option<&'static str>; 2] = match acmod {
        1 => [Some("mono"), None],
        2 => [Some("stereo"), Some("2.1")],
        3 => [Some("3.0"), Some("3.1")],
        4 => [Some("3.0(back)"), None],
        5 => [Some("4.0"), Some("4.1")],
        6 => [Some("quad(side)"), None],
        7 => [Some("5.0(side)"), Some("5.1(side)")],
        _ => [None, None],
    };
    Some(Ac3Config {
        layout: if dependent > 0 {
            None
        } else if lfe {
            with_lfe
        } else {
            plain
        },
        bit_rate: bit_rate.filter(|r| *r > 0),
        service: if service == 7 && acmod > 1 {
            8
        } else {
            service
        },
    })
}

/// `bits_per_raw_sample` of integer PCM of 24 and 32 bits, which
/// `ffprobe` states and does not for 16 bits or floating point.
fn pcm_raw_bits(track: &Track) -> Option<u32> {
    let pcm = track.description.pcm?;
    (!pcm.float && matches!(pcm.bits, 24 | 32)).then_some(u32::from(pcm.bits))
}

/// The `DecoderSpecificInfo` of an `esds` payload (ISO/IEC 14496-1
/// 7.2.6.7).
fn esds_config(esds: &[u8]) -> Option<&[u8]> {
    let mut at = 4;
    let descriptor = |at: &mut usize| -> Option<(u8, usize)> {
        let tag = *esds.get(*at)?;
        *at += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = *esds.get(*at)?;
            *at += 1;
            len = (len << 7) | usize::from(b & 0x7f);
            if b & 0x80 == 0 {
                break;
            }
        }
        Some((tag, len))
    };
    let (tag, _) = descriptor(&mut at)?;
    if tag != 3 {
        return None;
    }
    let flags = *esds.get(at + 2)?;
    at += 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*esds.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let (tag, _) = descriptor(&mut at)?;
    if tag != 4 {
        return None;
    }
    at += 13;
    let (tag, len) = descriptor(&mut at)?;
    (tag == 5).then(|| esds.get(at..at.checked_add(len)?))?
}

/// The `codec_name` of a track by its sample entry type alone, for the
/// codecs CoreAV does not identify.
fn codec_name_of(track: &Track) -> Option<String> {
    let d = &track.description;
    let oti = d
        .codec_config
        .as_ref()
        .filter(|c| c.kind.0 == *b"esds")
        .and_then(|c| object_type(&c.data));
    names::iso_codec(&d.fourcc.0, oti).map(str::to_owned)
}

/// What the first packets of a track show.
#[derive(Default)]
pub(super) struct Head {
    /// The smallest presentation time of the presented ones, in ticks.
    start: Option<i64>,
    /// How many packets at most come before one they are shown after: the
    /// reordering depth.
    pub(super) reorder: u32,
    /// Where the first packet is, and its size.
    pub(super) first: Option<(u64, u32)>,
    /// The decode time steps between the first packets, in ticks.
    steps: Vec<i64>,
    /// The presentation time of the first packet.
    first_pts: Option<i64>,
    /// The decode times of the first packets, in ticks.
    decode_times: Vec<i64>,
    first_duration: Option<u32>,
    /// One of the first packets has a negative composition offset.
    moved: bool,
}

/// Whether `ffmpeg` counts a track's start from the file's: it knows where
/// AC-3 and E-AC-3 start only from the second packet, and stops looking once
/// it has read five seconds of video. It reads packets by decode time, but
/// takes those stored earlier in the file first, up to one second ahead.
fn start_lost<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Result<bool, coreav_isobmff::Error> {
    if !matches!(track.description.codec, Codec::Ac3 | Codec::Eac3) {
        return Ok(false);
    }
    let mut budget = Budget::new(limits);
    let second = match movie
        .packets(track.index, &mut *source, limits, &mut budget)
        .and_then(|mut packets| packets.next().transpose()?.and(packets.next()).transpose())
    {
        Ok(packet) => packet.map(|p| (p.dts, p.offset)),
        Err(error) => return quiet(error).map(|()| false),
    };
    let ticks = |seconds: i64, track: &Track| seconds.checked_mul(track.timescale.into());
    // Before four seconds it is read in time wherever it is stored.
    if second.is_some_and(|(dts, _)| ticks(4, track).is_none_or(|early| dts < early)) {
        return Ok(false);
    }
    let read_before = |dts: i64, offset: u64, video: &Track| {
        let Some((second, stored)) = second else {
            return true;
        };
        let behind = i128::from(dts) * i128::from(track.timescale);
        let ahead = i128::from(second) + i128::from(track.timescale);
        offset < stored && behind <= ahead * i128::from(video.timescale)
    };
    for video in movie.tracks.iter().filter(|t| t.kind == TrackKind::Video) {
        let Some(enough) = ticks(5, video) else {
            continue;
        };
        let mut budget = Budget::new(limits);
        let packets = match movie.packets(video.index, &mut *source, limits, &mut budget) {
            Ok(packets) => packets,
            Err(error) => {
                quiet(error)?;
                continue;
            }
        };
        let mut first = None;
        for packet in packets {
            let packet = match packet {
                Ok(packet) => packet,
                Err(error) => {
                    quiet(error)?;
                    break;
                }
            };
            if packet.dts.saturating_sub(*first.get_or_insert(packet.dts)) >= enough {
                if read_before(packet.dts, packet.offset, video) {
                    return Ok(true);
                }
                break;
            }
        }
    }
    Ok(false)
}

/// When the first packet of a track is due, in microseconds, and where it is
/// stored.
type Due = (i128, u64);

/// The first packet of the video or sound track that comes last. A movie with
/// fragments is read otherwise ([`fragment_rate_times`]).
fn last_start<S: Source>(movie: &Movie, source: &mut S, limits: &Limits) -> Option<Due> {
    let mut last = None;
    if movie.has_fragments() {
        return last;
    }
    for track in &movie.tracks {
        if !matches!(track.kind, TrackKind::Video | TrackKind::Audio) {
            continue;
        }
        let mut budget = Budget::new(limits);
        let packets = movie.packets(track.index, &mut *source, limits, &mut budget);
        let Some(Ok(packet)) = packets.ok().and_then(|mut packets| packets.next()) else {
            continue;
        };
        let due = (listed_micros(Some(track), &packet, 0), packet.offset);
        if last.is_none_or(|last| listed_first(last, due)) {
            last = Some(due);
        }
    }
    last
}

/// The decode times of the packets of a video that `ffprobe` reads before it
/// has one of every video and sound track. There are none for evenly spaced
/// packets, as the first ones in `head` can be: they give the rate alone
/// ([`real_rate`]). `last` is what [`last_start`] gave for an earlier track of
/// the same movie. An error ends the reading and no more, because these packets
/// only serve the printed rate.
fn times_before_last<S: Source>(
    movie: &Movie,
    track: &Track,
    head: &Head,
    last: &mut Option<Option<Due>>,
    source: &mut S,
    limits: &Limits,
) -> Option<Vec<i64>> {
    let mut gaps = head.decode_times.windows(2).map(|w| match w {
        [a, b] => b.checked_sub(*a),
        _ => None,
    });
    let first = gaps.next();
    if track.kind != TrackKind::Video || gaps.all(|gap| Some(gap) == first) {
        return None;
    }
    let mut times = Vec::new();
    let Some(last) = *last.get_or_insert_with(|| last_start(movie, &mut *source, limits)) else {
        return Some(times);
    };
    let mut budget = Budget::new(limits);
    let Ok(packets) = movie.packets(track.index, &mut *source, limits, &mut budget) else {
        return Some(times);
    };
    for packet in packets.take(BEFORE_LAST).map_while(Result::ok) {
        let from = times.first().copied().unwrap_or(packet.dts);
        let early =
            i128::from(packet.dts.saturating_sub(from)) * 4 < i128::from(track.timescale) * 19;
        let due = (listed_micros(Some(track), &packet, 0), packet.offset);
        if !early || !listed_first(due, last) {
            break;
        }
        times.push(packet.dts);
    }
    Some(times)
}

pub(super) fn head<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Result<Head, coreav_isobmff::Error> {
    let mut budget = Budget::new(limits);
    let iter = match movie.packets(track.index, &mut *source, limits, &mut budget) {
        Ok(iter) => iter,
        Err(error) => {
            quiet(error)?;
            return Ok(Head::default());
        }
    };
    let limit = if track.kind == TrackKind::Video {
        START_PACKETS.max(RATE_TIMES.end)
    } else {
        START_PACKETS
    };
    let mut read = Vec::new();
    for packet in iter.take(limit) {
        match packet {
            Ok(packet) => read.push(packet),
            Err(error) => {
                quiet(error)?;
                break;
            }
        }
    }
    let decode_times = read.iter().map(|p| p.dts).collect();
    let packets = read.get(..START_PACKETS).unwrap_or(&read);
    let mut reorder = 0;
    let mut latest = i64::MIN;
    for (i, p) in packets.iter().enumerate() {
        if p.cts < latest {
            let later = packets.iter().take(i).filter(|q| q.cts > p.cts).count();
            reorder = reorder.max(u32::try_from(later).unwrap_or(u32::MAX));
        }
        latest = latest.max(p.cts);
    }
    Ok(Head {
        start: packets
            .iter()
            .filter(|p| p.presented)
            .filter_map(|p| p.pts.and_then(|r| i64::try_from(r.round()).ok()))
            .min(),
        reorder,
        first: packets.first().map(|p| (p.offset, p.size)),
        first_duration: packets.first().map(|p| p.duration),
        moved: packets.iter().any(|p| p.cts < p.dts),
        decode_times,
        first_pts: packets
            .first()
            .and_then(|p| p.pts)
            .and_then(|r| i64::try_from(r.round()).ok()),
        steps: packets
            .windows(2)
            .filter_map(|w| match w {
                [a, b] => Some(b.dts - a.dts),
                _ => None,
            })
            .filter(|d| *d > 0)
            .collect(),
    })
}

/// Where `ffmpeg` starts a video track with every frame in fragments whose
/// edit list starts inside one of its first frames: with that frame, before 0.
/// H.265 pictures that can't be decoded after a cut don't count.
/// `packets_start` is the start with those pictures.
fn shown_start<S: Source>(
    movie: &Movie,
    track: &Track,
    packets_start: Option<i64>,
    source: &mut S,
    limits: &Limits,
) -> Result<Option<i64>, coreav_isobmff::Error> {
    let in_fragments = movie.has_fragments() && track.sample_count == 0;
    let start = packets_start.filter(|start| *start < 0);
    if track.kind != TrackKind::Video || !in_fragments || start.is_none() {
        return Ok(None);
    }
    let config = track.description.codec_config.as_ref();
    let Some(hvcc) = config.filter(|_| track.description.codec == Codec::Hevc) else {
        return Ok(start);
    };
    let mut budget = Budget::new(limits);
    let mut packets = Vec::new();
    let listed = match movie.packets(track.index, &mut *source, limits, &mut budget) {
        Ok(listed) => listed.take(START_PACKETS).try_for_each(|packet| {
            packets.push(packet?);
            Ok(())
        }),
        Err(error) => return quiet(error).map(|()| None),
    };
    listed.or_else(quiet)?;
    let mut skipped = 0;
    for packet in packets.iter().skip(1) {
        let read =
            |at: u64, head: &mut [u8]| source.read_exact_at(packet.offset.saturating_add(at), head);
        let leading = super::video::hevc_leading_at(&hvcc.data, packet.size.into(), read);
        let leading = leading.or_else(|error| quiet(error).map(|()| None))?;
        if leading != Some(super::video::Leading::Skipped) {
            break;
        }
        skipped += 1;
    }
    let decoded = packets
        .iter()
        .take(1)
        .chain(packets.iter().skip(1 + skipped));
    Ok(decoded
        .filter(|p| p.presented)
        .filter_map(|p| p.pts.and_then(|pts| i64::try_from(pts.round()).ok()))
        .min()
        .filter(|start| *start < 0))
}

fn hevc_summary_authority<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Result<bool, coreav_isobmff::Error> {
    if !track.tables_valid || track.description.parameter_set_size.is_none() {
        return Ok(false);
    }
    let Some(config) = track
        .description
        .codec_config
        .as_ref()
        .filter(|config| config.kind.0 == *b"hvcC")
        .and_then(|config| video::hevc_summary_config(&config.data))
    else {
        return Ok(false);
    };
    let mut scan = || -> Result<bool, coreav_isobmff::Error> {
        let mut budget = Budget::new(limits);
        let mut packets = movie.packets(track.index, &mut *source, limits, &mut budget)?;
        let mut seen = false;
        let mut work = 0u64;
        while let Some(packet) = packets.next() {
            let packet = packet?;
            let Some(charged) = work
                .checked_add(2)
                .filter(|work| *work <= limits.max_sample_work)
            else {
                return Ok(false);
            };
            work = charged;
            if packet.size < 7 {
                return Ok(false);
            }
            const PREFIX: usize = 4 + video::HEVC_SUMMARY_PREFIX_BYTES;
            let mut bytes = [0u8; PREFIX + 1];
            let mut read = usize::try_from(packet.size).unwrap_or(0).min(PREFIX);
            let terminal = {
                let Some(prefix) = bytes.get_mut(..read) else {
                    return Ok(false);
                };
                packets.source_mut().read_exact_at(packet.offset, prefix)?;
                read == PREFIX && prefix.ends_with(&[0, 0, 3])
            };
            if terminal && u64::from(packet.size) > read as u64 {
                let Some(offset) = packet.offset.checked_add(read as u64) else {
                    return Ok(false);
                };
                let Some(end) = read.checked_add(1) else {
                    return Ok(false);
                };
                let Some(lookahead) = bytes.get_mut(read..end) else {
                    return Ok(false);
                };
                packets.source_mut().read_exact_at(offset, lookahead)?;
                read = end;
            }
            let Some(prefix) = bytes.get(..read) else {
                return Ok(false);
            };
            let [a, b, c, d, ..] = prefix else {
                return Ok(false);
            };
            let length = u32::from_be_bytes([*a, *b, *c, *d]);
            if u64::from(length) + 4 != u64::from(packet.size) {
                return Ok(false);
            }
            let Some(irap) = prefix
                .get(4..)
                .and_then(|prefix| video::hevc_slice_selects(&config, prefix))
            else {
                return Ok(false);
            };
            if !seen && !irap {
                return Ok(false);
            }
            seen = true;
        }
        Ok(seen)
    };
    match scan() {
        Err(error) => {
            quiet(error)?;
            Ok(false)
        }
        result => result,
    }
}

fn avc_summary_authority<S: Source>(
    track: &Track,
    head: &Head,
    source: &mut S,
    limits: &Limits,
) -> bool {
    let mut proof = || -> Option<()> {
        let config = track.description.codec_config.as_ref()?;
        if config.kind.0 != *b"avcC" {
            return None;
        }
        let (offset, size) = head.first?;
        if u64::from(size) > limits.max_packet_bytes.min(limits.max_box_bytes) {
            return None;
        }
        let size = usize::try_from(size).ok()?;
        let mut sample = Vec::new();
        sample.try_reserve_exact(size).ok()?;
        sample.resize(size, 0);
        source.read_exact_at(offset, &mut sample).ok()?;
        video::avc_summary(&config.data, &sample)
    };
    proof().is_some()
}

/// The picture properties of a video track's configuration.
pub(super) fn video_info<S: Source>(
    track: &Track,
    head: &Head,
    source: &mut S,
) -> Option<VideoInfo> {
    let d = &track.description;
    if track.kind != TrackKind::Video {
        return None;
    }
    let full_range = compat::reported_color(track).full_range == Some(true);
    let config = d.codec_config.as_ref();
    let record = |kind: &[u8; 4]| {
        config
            .filter(|c| c.kind.0 == *kind)
            .map(|c| c.data.as_slice())
    };
    match d.codec {
        Codec::H264 => {
            let codec_range = d
                .parameter_set_color
                .and_then(|c| c.full_range)
                .unwrap_or(full_range);
            let mut info = record(b"avcC").and_then(|r| video::avc(r, codec_range))?;
            if track.sample_count == 0 && track.fragment_samples == 0 {
                info.pix_fmt = None;
            }
            if info.has_b_frames.is_none() {
                info.has_b_frames = Some(head.reorder);
            }
            Some(info)
        }
        Codec::Hevc => record(b"hvcC").and_then(|r| video::hevc(r, full_range)),
        Codec::Av1 => record(b"av1C").and_then(video::av1),
        Codec::Vp8 | Codec::Vp9 => record(b"vpcC").and_then(video::vp),
        Codec::Other => {
            let name = codec_name_of(track)?;
            let mut frame = |limit: u32| -> Option<Vec<u8>> {
                let (offset, size) = head.first?;
                let mut frame = vec![0u8; usize::try_from(size.min(limit)).ok()?];
                source.read_exact_at(offset, &mut frame).ok()?;
                Some(frame)
            };
            match name.as_str() {
                "mpeg4" => {
                    let dsi = config
                        .filter(|c| c.kind.0 == *b"esds")
                        .and_then(|c| esds_config(&c.data))?;
                    let m = super::mkv::video::mpeg4(dsi)?;
                    Some(VideoInfo {
                        pix_fmt: Some("yuv420p".to_owned()),
                        has_b_frames: m.low_delay.map(|l| u32::from(!l)).or(Some(0)),
                        chroma_location: Some("left"),
                        profile: m
                            .profile_and_level
                            .and_then(super::mkv::video::mpeg4_profile)
                            .map(|(name, level)| (name.to_owned(), i64::from(level))),
                        mpeg4_flags: Some((m.quarter_sample, m.divx_packed)),
                        sar: video::mpeg4_aspect(dsi).into(),
                        color: m.color,
                        ..VideoInfo::default()
                    })
                }
                // A JPEG frame's header may follow an Exif segment of up to
                // 64 KiB; a PNG's colour chunks come before its image data.
                "mjpeg" => video::mjpeg(&frame(1 << 18)?),
                "png" => video::png(&frame(1 << 16)?),
                "h263" => Some(video::h263(&frame(16).unwrap_or_default())),
                "dvvideo" => video::dv(&frame(480)?, head.first?.1),
                other => video::fixed(other, d.depth),
            }
        }
        Codec::ProRes => {
            let (offset, size) = head.first?;
            let mut frame = vec![0u8; usize::try_from(size.min(32)).ok()?];
            source.read_exact_at(offset, &mut frame).ok()?;
            video::prores(&frame)
        }
        _ => None,
    }
}

/// Most bytes of a sample read for its field order.
const FIELD_ORDER_BYTES: u32 = 1 << 16;

/// The field order of an H.264 track whose sequence parameter set allows
/// field coding, from the first sample `ffprobe` decodes.
fn first_field_order<S: Source>(
    movie: &Movie,
    track: &Track,
    head: &Head,
    source: &mut S,
    limits: &Limits,
) -> Option<&'static str> {
    let record = track.description.codec_config.as_ref()?;
    let (offset, size) = first_decoded(movie, track, source, limits).or(head.first)?;
    let mut sample = vec![0u8; usize::try_from(size.min(FIELD_ORDER_BYTES)).ok()?];
    source.read_exact_at(offset, &mut sample).ok()?;
    // A sample cut short may hold the other field too.
    let lone_fields = track.sample_count == 0 && size <= FIELD_ORDER_BYTES;
    super::ts::params::avc_field_order(&record.data, &sample, lone_fields)
}

/// Where the first sample `ffprobe` decodes is, and its size, when the
/// edit list starts past the beginning of the media: the last sync sample
/// of the movie box that is both decoded and shown no later than the first
/// media edit's start, whatever the edit's rate and the edits after it
/// (found black box: 4,000 random sets of sync samples, composition offsets
/// and starts).
fn first_decoded<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Option<(u64, u32)> {
    let (start, _) = media_edits(track).next()?;
    if start <= 0 {
        return None;
    }
    let mut budget = Budget::new(limits);
    let packets = movie
        .packets(track.index, &mut *source, limits, &mut budget)
        .ok()?;
    let mut sync = None;
    for packet in packets.take(usize::try_from(track.sample_count).ok()?) {
        let packet = signed_offsets(track, packet.ok()?);
        if packet.dts > start {
            break;
        }
        if packet.keyframe && packet.cts <= start {
            sync = Some((packet.offset, packet.size));
        }
    }
    sync
}

/// The ticks a second that `ffprobe` measures the entries of an edit list in:
/// it takes a movie timescale past `i32::MAX` as 1.
fn edit_timescale(movie: &Movie) -> u128 {
    i32::try_from(movie.timescale).map_or(1, |_| u128::from(movie.timescale))
}

/// The media time and the duration of the entries of a track's edit list,
/// from its first media edit on.
fn media_edits(track: &Track) -> impl Iterator<Item = (i64, u64)> {
    track
        .edits
        .iter()
        .map(|edit| (edit.media_time, edit.segment_duration))
        .skip_while(|(media_time, _)| *media_time == -1)
}

/// An H.264 or AAC track as `ffprobe` describes it when its edit list
/// presents nothing: without what only decoding tells. Other codecs lose
/// other entries, which are not modelled.
fn undecoded(movie: &Movie, track: &Track) -> Option<Track> {
    let modelled = matches!(track.description.codec, Codec::H264 | Codec::Aac);
    (modelled && only_empty_edits(movie, track)).then(|| {
        let mut bare = track.clone();
        bare.description.profile = None;
        bare.description.parameter_set_color = None;
        bare
    })
}

/// Whether `ffprobe` reads a track's samples again for a further entry of
/// its edit list, an empty one after a media edit included.
fn replayed(movie: &Movie, track: &Track) -> bool {
    !movie.has_fragments() && media_edits(track).nth(1).is_some()
}

/// The deepest an H.264 decoder reorders frames (ITU-T H.264 A.3.1).
const MAX_REORDER: u32 = 16;

/// How deep `ffprobe` reorders a track that it reads through several edits,
/// at most [`MAX_REORDER`]: the most packets listed before one that is shown
/// earlier, over the whole listing (found black box on random lists).
/// `None` where the listing is not known or the sample tables, which only
/// this entry needs, cannot be read.
fn replay_depth<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Option<u32> {
    let mut work = Work {
        held: MAX_SPLICED_SAMPLES,
        steps: limits.max_sample_work,
    };
    let listing = spliced(movie, track, source, limits, &mut work).ok()??;
    if !listing.settled {
        return None;
    }
    // The latest times listed so far, in order.
    let mut latest = std::collections::VecDeque::new();
    let mut depth = 0;
    for segment in &listing.segments {
        let samples = listing.samples.get(segment.first..=segment.last);
        for sample in samples.unwrap_or_default() {
            let time = sample.cts.saturating_add(segment.offset);
            let at = latest.partition_point(|t| *t <= time);
            depth = depth.max(latest.len() - at);
            latest.insert(at, time);
            if latest.len() > MAX_REORDER as usize {
                latest.pop_front();
            }
        }
    }
    u32::try_from(depth).ok()
}

/// Whether a track's edit list presents none of its media, so that
/// `ffprobe` decodes nothing of it.
pub(super) fn only_empty_edits(movie: &Movie, track: &Track) -> bool {
    !movie.has_fragments() && !track.edits.is_empty() && media_edits(track).next().is_none()
}

/// The bit rate of an E-AC-3 track's first syncframe, which `ffprobe`
/// states over `dec3`'s `data_rate` (found black box: at 44.1 kHz the
/// frames' sizes differ, and the first one's is taken): its size
/// (`frmsiz`) over the audio blocks it holds (`numblkscod`), at its rate
/// (`fscod`, `fscod2`; ETSI TS 102 366 E.1.2.1). `header` is the
/// first syncframe's first bytes.
fn eac3_frame_bit_rate(track: &Track, header: &[u8]) -> Option<i64> {
    if track.description.codec != Codec::Eac3 {
        return None;
    }
    let (bytes, rate, blocks) = eac3_header(header)?;
    Some(bytes * 8 * rate / (blocks * 256))
}

/// An E-AC-3 frame header's size in bytes, sample rate and audio blocks
/// (ETSI TS 102 366 E.1.2.2 and E.1.3.1): `frmsiz`, `fscod` (with
/// `fscod2`) and `numblkscod`.
fn eac3_header(header: &[u8]) -> Option<(i64, i64, i64)> {
    let mut bits = video::Bits::new(header);
    if bits.bits(16)? != 0x0B77 {
        return None;
    }
    bits.bits(2 + 3)?;
    let bytes = (i64::from(bits.bits(11)?) + 1) * 2;
    let (rate, blocks): (i64, i64) = match bits.bits(2)? {
        3 => (
            *[24_000, 22_050, 16_000].get(usize::try_from(bits.bits(2)?).ok()?)?,
            6,
        ),
        fscod => (
            *[48_000, 44_100, 32_000].get(usize::try_from(fscod).ok()?)?,
            *[1, 2, 3, 6].get(usize::try_from(bits.bits(2)?).ok()?)?,
        ),
    };
    Some((bytes, rate, blocks))
}

/// Whether a QuickTime chapter track is listed as binary data, as
/// `ffprobe` lists a track a `chap` reference names
/// (`KD-CHAPTER-TEXT`).
fn chapter_data(movie: &Movie, track: &Track) -> bool {
    matches!(
        track.description.codec,
        Codec::QuickTimeText | Codec::TimedText
    ) && movie.chapter_references.contains(&track.track_id)
}

/// A track `ffprobe` lists as a data stream of no known codec whatever
/// its handler: WebVTT in ISO base media (`wvtt`, ISO/IEC 14496-30).
fn as_data(track: &Track) -> bool {
    track.description.fourcc.0 == *b"wvtt"
}

/// The `objectTypeIndication` of an `esds` payload (ISO/IEC 14496-1
/// 7.2.6.5 and 7.2.6.6).
fn object_type(esds: &[u8]) -> Option<u8> {
    // Version and flags, then the ES descriptor.
    let mut at = 4;
    let descriptor = |at: &mut usize| -> Option<(u8, usize)> {
        let tag = *esds.get(*at)?;
        *at += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = *esds.get(*at)?;
            *at += 1;
            len = (len << 7) | usize::from(b & 0x7f);
            if b & 0x80 == 0 {
                break;
            }
        }
        Some((tag, len))
    };
    let (tag, _) = descriptor(&mut at)?;
    if tag != 3 {
        return None;
    }
    let flags = *esds.get(at + 2)?;
    at += 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*esds.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let (tag, _) = descriptor(&mut at)?;
    (tag == 4).then(|| esds.get(at).copied())?
}

/// `ffprobe`'s codec name for a track.
fn codec_name(movie: &Movie, track: &Track) -> Option<String> {
    let d = &track.description;
    if as_data(track) {
        return None;
    }
    if chapter_data(movie, track) {
        return Some("bin_data".to_owned());
    }
    match d.codec {
        Codec::Other | Codec::QuickTimeText => {
            let oti = d
                .codec_config
                .as_ref()
                .filter(|c| c.kind.0 == *b"esds")
                .and_then(|c| object_type(&c.data));
            names::iso_codec(&d.fourcc.0, oti)
                .or(if d.codec == Codec::QuickTimeText {
                    Some("mov_text")
                } else {
                    None
                })
                .map(str::to_owned)
        }
        _ => cnames::ffprobe_codec(d.codec, d.pcm),
    }
}

fn kind(track: &Track) -> StreamKind {
    match track.kind {
        TrackKind::Video => StreamKind::Video,
        TrackKind::Audio => StreamKind::Audio,
        TrackKind::Subtitle => StreamKind::Subtitle,
        TrackKind::Timecode | TrackKind::Data => StreamKind::Data,
    }
}

fn int(v: impl TryInto<i64>) -> Value {
    v.try_into().map_or(Value::Na, Value::Int)
}

pub(super) fn stream(
    movie: &Movie,
    track: &Track,
    head: &Head,
    info: Option<VideoInfo>,
    frame_bit_rate: Option<i64>,
) -> Stream {
    let start = head.start;
    let info = info.unwrap_or_default();
    let d = &track.description;
    let video = track.kind == TrackKind::Video;
    let audio = track.kind == TrackKind::Audio;
    let codec_name = codec_name(movie, track);
    let lossless_bits = d.configured_bits.filter(|_| audio);
    // FFmpeg multiplies by a movie matrix of zeros too.
    let matrix = if movie.matrix == [0; 9] {
        movie.matrix
    } else {
        track.display_matrix
    };
    let mut e: Entries = Vec::with_capacity(48);
    e.push(("index", int(track.stream_index)));
    match &codec_name {
        Some(n) => {
            e.push(("codec_name", s(n.as_str())));
            e.push((
                "codec_long_name",
                names::long_name(n).map_or(Value::Unset("unknown"), s),
            ));
        }
        None => {
            e.push(("codec_name", Value::Unset("unknown")));
            e.push(("codec_long_name", Value::Unset("unknown")));
        }
    }
    e.push((
        "profile",
        d.profile
            .and_then(cnames::profile)
            .or_else(|| info.profile.as_ref().map(|(name, _)| name.clone()))
            .map_or(Value::Unset("unknown"), s),
    ));
    e.push((
        "codec_type",
        s(if chapter_data(movie, track) || as_data(track) {
            "data"
        } else {
            cnames::ffprobe_kind(track.kind)
        }),
    ));
    e.push(("codec_tag_string", s(compat::tag_string(d.fourcc))));
    e.push((
        "codec_tag",
        s(format!("0x{:08x}", u32::from_le_bytes(d.fourcc.0))),
    ));
    // The bit rate of a constant-rate coding: rate, channels and bits.
    let mut coded_rate: Option<i64> = None;
    if video {
        let entry = d.width.map(u32::from).zip(d.height.map(u32::from));
        // An H.264 decoder may take the entry's size as its own.
        let coded = match (info.h264_corner, entry) {
            (Some(set), Some(entry)) if compat::narrows(compat::wide(entry), compat::wide(set)) => {
                Some(entry)
            }
            _ => info.coded_size,
        };
        let size = match d.codec {
            Codec::H264 => coded,
            _ => info.size,
        }
        .or(entry);
        let (w, h) = (size.map(|(w, _)| w), size.map(|(_, h)| h));
        coded_rate = info.bit_rate;
        e.push(("width", w.map_or(Value::Na, int)));
        e.push(("height", h.map_or(Value::Na, int)));
        let (cw, ch) = coded.map_or((w, h), |(cw, ch)| (Some(cw), Some(ch)));
        e.push(("coded_width", cw.map_or(Value::Na, int)));
        e.push(("coded_height", ch.map_or(Value::Na, int)));
        e.push(("closed_captions", Value::Int(0)));
        e.push(("film_grain", Value::Int(0)));
        e.push(("has_b_frames", info.has_b_frames.map_or(Value::Na, int)));
        // The container's ratio (`pasp`, else the track header's size), else
        // the one the stream signals.
        let (ew, eh) = entry.or(size).unzip();
        let header = header_aspect(track.presentation_size, &matrix, ew, eh);
        let stated = d.pixel_aspect.filter(|(h, v)| *h > 0 && *v > 0);
        let aspect = stated.or(header).or(info.sar.ratio()).or_else(|| {
            (d.codec == Codec::Av1 && d.parameter_set_size.is_some()).then_some((1, 1))
        });
        let (sar, dar) = match (aspect, w, h) {
            (Some((hs, vs)), Some(w), Some(h)) => (
                ratio(u64::from(hs), u64::from(vs)),
                compat::bounded_ratio(
                    u64::from(w).saturating_mul(u64::from(hs)),
                    u64::from(h).saturating_mul(u64::from(vs)),
                )
                .map(|(n, d)| format!("{n}:{d}")),
            ),
            _ => (None, None),
        };
        e.push(("sample_aspect_ratio", sar.map_or(Value::Na, s)));
        e.push(("display_aspect_ratio", dar.map_or(Value::Na, s)));
        e.push((
            "pix_fmt",
            info.pix_fmt.clone().map_or(Value::Unset("unknown"), s),
        ));
        e.push((
            "level",
            Value::Int(
                d.profile
                    .and_then(cnames::level)
                    .map(i64::from)
                    .or_else(|| info.profile.as_ref().map(|(_, level)| *level))
                    .unwrap_or(-99),
            ),
        ));
        let boxed = compat::reported_color(track);
        let color = info.color.map_or(boxed, |own| coreav_isobmff::Color {
            primaries: own.primaries.or(boxed.primaries),
            transfer: own.transfer.or(boxed.transfer),
            matrix: own.matrix.or(boxed.matrix),
            full_range: own.full_range.or(boxed.full_range),
        });
        e.push((
            "color_range",
            color
                .full_range
                .map_or(Value::Unset("unknown"), |f| s(if f { "pc" } else { "tv" })),
        ));
        e.push((
            "color_space",
            color
                .matrix
                .and_then(cnames::matrix)
                .map_or(Value::Unset("unknown"), s),
        ));
        e.push((
            "color_transfer",
            color
                .transfer
                .and_then(cnames::transfer)
                .map_or(Value::Unset("unknown"), s),
        ));
        e.push((
            "color_primaries",
            color
                .primaries
                .and_then(cnames::primaries)
                .map_or(Value::Unset("unknown"), s),
        ));
        e.push((
            "chroma_location",
            info.chroma_location
                .filter(|l| *l != "unspecified")
                .map_or(Value::Unset("unspecified"), s),
        ));
        e.push((
            "field_order",
            info.field_order.map_or(Value::Unset("unknown"), s),
        ));
        e.push(("refs", Value::Int(1)));
        if let Some((quarter, packed)) = info.mpeg4_flags {
            let flag = |b: bool| s(if b { "true" } else { "false" });
            e.push((
                "quarter_sample",
                quarter.map_or(Value::Unset("unknown"), flag),
            ));
            e.push(("divx_packed", flag(packed)));
        }
        if d.codec == Codec::H264 {
            let length = d
                .codec_config
                .as_ref()
                .filter(|c| c.kind.0 == *b"avcC")
                .and_then(|c| c.data.get(4))
                .map(|b| (b & 3) + 1);
            e.push(("is_avc", s(if length.is_some() { "true" } else { "false" })));
            e.push(("nal_length_size", s(length.unwrap_or(0).to_string())));
        }
    } else if audio {
        // AMR is mono at a fixed rate (3GPP TS 26.244 6.5), whatever the
        // sample entry says.
        let amr = match codec_name.as_deref() {
            Some("amr_nb") => Some(8000),
            Some("amr_wb") => Some(16000),
            _ => None,
        };
        let ac3 = ac3_config(d);
        let rate = amr.or(d.configured_sample_rate).or(d.sample_rate);
        let channels = if d.implicit_ps_possible || amr.is_some() {
            Some(1)
        } else {
            d.channels
        };
        let bits = d.pcm.map(|p| p.bits);
        // IMA ADPCM codes 4 bits a sample.
        let coded_bits =
            bits.or_else(|| (codec_name.as_deref() == Some("adpcm_ima_qt")).then_some(4));
        coded_rate = coded_bits.zip(rate).zip(channels).and_then(|((b, r), c)| {
            i64::from(b)
                .checked_mul(i64::from(r))?
                .checked_mul(i64::from(c))
        });
        if let Some(rate) = frame_bit_rate.or(ac3.as_ref().and_then(|a| a.bit_rate)) {
            coded_rate = Some(rate);
        }
        // QDesign's `QDCA` atom states the bit rate after its version,
        // channels and sample rate.
        if let Some(rate) = d
            .codec_config
            .as_ref()
            .filter(|c| c.kind.0 == *b"QDCA")
            .and_then(|c| c.data.get(12..16))
            .and_then(|b| b.try_into().ok())
            .map(u32::from_be_bytes)
            .filter(|r| *r > 0)
        {
            coded_rate = Some(i64::from(rate));
        }
        e.push((
            "sample_fmt",
            codec_name
                .as_deref()
                .and_then(|n| names::sample_fmt(n, bits.or(lossless_bits)))
                .map_or(Value::Unset("unknown"), s),
        ));
        e.push((
            "sample_rate",
            rate.map_or(Value::Na, |r| Value::Unit(i64::from(r), Unit::Hertz)),
        ));
        e.push(("channels", channels.map_or(Value::Na, int)));
        // AAC is named by its own configuration ([`aac_layout`]).
        let layout = match d.codec {
            Codec::Flac => {
                let stated = d
                    .codec_config
                    .as_ref()
                    .filter(|_| channels > Some(2))
                    .and_then(|config| coreav_audio::flac::channel_mask(&config.data));
                channels.and_then(|count| names::flac_layout(count, stated))
            }
            _ => aac_layout(d)
                .unwrap_or_else(|| {
                    ac3.as_ref()
                        .and_then(|a| a.layout)
                        .or_else(|| channels.and_then(|count| count_layout(d, count)))
                })
                .map(str::to_owned),
        };
        e.push(("channel_layout", layout.map_or(Value::Unset("unknown"), s)));
        e.push(("bits_per_sample", int(coded_bits.map_or(0, i64::from))));
        // Opus states its pre-skip (RFC 7845 5.1, in the `dOps` box of
        // the Opus in ISOBMFF encapsulation 4.3.2).
        let padding = d
            .codec_config
            .as_ref()
            .filter(|c| d.codec == Codec::Opus && c.kind.0 == *b"dOps")
            .and_then(|c| match *c.data.get(2..4)? {
                [hi, lo] => Some(i64::from(u16::from_be_bytes([hi, lo]))),
                _ => None,
            })
            .unwrap_or(0);
        e.push(("initial_padding", Value::Int(padding)));
    } else if let Some((w, h)) = compat::text_size(movie, track) {
        e.push(("width", int(w)));
        e.push(("height", int(h)));
    } else if track.kind == TrackKind::Subtitle && !chapter_data(movie, track) && !as_data(track) {
        // A subtitle stream has a size, unknown when the entry states none.
        e.push(("width", Value::Na));
        e.push(("height", Value::Na));
    }
    e.push(("id", s(format!("0x{:x}", track.track_id))));
    let duration_ts = stream_duration(movie, track);
    let timescale = i64::from(track.timescale.max(1));
    if video {
        let (real, avg) = video_rates(movie, track, head, &info, None);
        e.push(("r_frame_rate", s(real)));
        e.push(("avg_frame_rate", s(avg)));
    } else {
        e.push(("r_frame_rate", s("0/0")));
        e.push(("avg_frame_rate", s("0/0")));
    }
    e.push(("time_base", s(format!("1/{}", track.timescale))));
    e.push(("start_pts", start.map_or(Value::Na, Value::Int)));
    e.push((
        "start_time",
        start.map_or(Value::Na, |v| time(v, 1, timescale)),
    ));
    e.push(("duration_ts", duration_ts.map_or(Value::Na, Value::Int)));
    e.push((
        "duration",
        duration_ts.map_or(Value::Na, |v| time(v, 1, timescale)),
    ));
    // Streams over their whole media, edits aside: the shorter of
    // the media header's duration and the samples'. Read from `ffprobe`'s
    // output on the development set: 8 of 8 edited video streams whose
    // rate differed otherwise, and all 176 audio streams of regular
    // samples, with an edit from media time 0, from a later one (priming)
    // or none, whatever average `esds` or `btrt` declares; with several
    // edits too (fixtures whose declared averages were patched). QuickTime
    // sound of one-byte samples has the codec's rate above.
    let span = {
        let samples = i64::try_from(track.sample_duration).ok().filter(|d| *d > 0);
        let header = i64::try_from(track.mdhd_duration).ok().filter(|d| *d > 0);
        match (samples, header) {
            (Some(s), Some(h)) if !movie.has_fragments() => Some(s.min(h)),
            (s, h) if video || audio => s.or(h),
            (_, h) => h,
        }
    };
    let bit_rate = coded_rate.or_else(|| {
        let (bytes, ticks) = if movie.has_fragments() {
            if movie.segment_indexes.is_empty() {
                (track.sample_bytes?, track.sample_duration)
            } else {
                let first = if track.sample_count > 0 {
                    track.sample_table_totals()
                } else {
                    track.first_fragment_totals
                }?;
                (first.bytes, first.duration)
            }
        } else {
            let own = if video || audio {
                span.or_else(|| media_duration(movie, track, whole_duration))
            } else {
                span
            }?;
            (track.sample_bytes?, u64::try_from(own).ok()?)
        };
        let ticks = u128::from(ticks);
        if ticks == 0 {
            return None;
        }
        let bits = u128::from(bytes)
            .checked_mul(8)?
            .checked_mul(u128::from(track.timescale))?;
        // The rate of a fragmented movie is rounded to the nearest (the
        // fixtures, with and without a segment index), that of a whole one
        // truncated.
        let rounded = if movie.has_fragments() { ticks / 2 } else { 0 };
        i64::try_from(bits.checked_add(rounded)? / ticks).ok()
    });
    e.push((
        "bit_rate",
        bit_rate
            .filter(|b| *b > 0)
            .map_or(Value::Na, |b| Value::Unit(b, Unit::BitRate)),
    ));
    e.push(("max_bit_rate", Value::Na));
    e.push((
        "bits_per_raw_sample",
        info.bits_per_raw_sample
            .or_else(|| pcm_raw_bits(track))
            .or(lossless_bits.map(u32::from))
            .map_or(Value::Na, |b| s(b.to_string())),
    ));
    // The samples of the movie box's tables: `ffprobe` counts none of a
    // movie fragment's.
    e.push((
        "nb_frames",
        if track.sample_count > 0 {
            s(track.sample_count.to_string())
        } else {
            Value::Na
        },
    ));
    e.push(("nb_read_frames", Value::Na));
    e.push(("nb_read_packets", Value::Na));
    if let Some(size) = extradata_size(track) {
        e.push(("extradata_size", int(size)));
    }
    super::metadata::stream(
        &mut e,
        d.codec_config.as_ref().and_then(|c| {
            if c.kind.0 == *b"esds" {
                coreav_isobmff::esds_decoder_specific_info(&c.data)?.1
            } else {
                Some(c.data.as_slice())
            }
        }),
        &[],
        d.entry_boxes.iter().find_map(|c| {
            if c.kind.0 != *b"colr" {
                return None;
            }
            let [b'n', b'c', b'l', b'x', p0, p1, t0, t1, m0, m1, range, ..] = c.data.as_slice()
            else {
                return None;
            };
            Some(coreav_isobmff::Color {
                primaries: Some(u16::from_be_bytes([*p0, *p1])),
                transfer: Some(u16::from_be_bytes([*t0, *t1])),
                matrix: Some(u16::from_be_bytes([*m0, *m1])),
                full_range: Some(range & 0x80 != 0),
            })
        }),
    );
    let mut tags = Vec::new();
    if let Some(lang) = cnames::language(track.language) {
        tags.push(("language".to_owned(), lang));
    }
    if let Some(handler) = &track.handler_name {
        tags.push(("handler_name".to_owned(), handler.clone()));
    }
    let mut side_data = Vec::new();
    // The Dolby Vision configuration record first, as `ffprobe` lists it.
    if let Some(dv) = d.dolby_vision.filter(|_| video) {
        side_data.push(SideData {
            typ: "dovi_configuration_record",
            entries: vec![
                ("side_data_type", s("DOVI configuration record")),
                ("dv_version_major", Value::Int(i64::from(dv.version_major))),
                ("dv_version_minor", Value::Int(i64::from(dv.version_minor))),
                ("dv_profile", Value::Int(i64::from(dv.profile))),
                ("dv_level", Value::Int(i64::from(dv.level))),
                ("rpu_present_flag", Value::Int(i64::from(dv.rpu_present))),
                ("el_present_flag", Value::Int(i64::from(dv.el_present))),
                ("bl_present_flag", Value::Int(i64::from(dv.bl_present))),
                (
                    "dv_bl_signal_compatibility_id",
                    Value::Int(i64::from(dv.bl_signal_compatibility_id)),
                ),
            ],
        });
    }
    // Any matrix but the identity, rotating or not (a translation, a
    // scale), the track's and the movie's together, as `ffprobe` lists it.
    if video && matrix != coreav_isobmff::IDENTITY_MATRIX {
        side_data.push(SideData {
            typ: "display_matrix",
            entries: vec![
                ("side_data_type", s("Display Matrix")),
                ("displaymatrix", s(display_matrix(&matrix))),
                ("rotation", Value::Int(rotation(&matrix))),
            ],
        });
    }
    if video {
        side_data.extend(hdr_boxes(&d.entry_boxes).unwrap_or_default());
    }
    // The ambient viewing environment after the display matrix, as
    // `ffprobe` lists them.
    if let Some((lux, x, y)) = d.ambient.filter(|_| video) {
        side_data.push(SideData {
            typ: "ambient_viewing_environment",
            entries: vec![
                ("side_data_type", s("Ambient viewing environment")),
                ("ambient_illuminance", s(format!("{lux}/10000"))),
                ("ambient_light_x", s(format!("{x}/50000"))),
                ("ambient_light_y", s(format!("{y}/50000"))),
            ],
        });
    }
    if let Some(a) = ac3_config(d).filter(|_| audio) {
        side_data.push(SideData {
            typ: "audio_service_type",
            entries: vec![
                ("side_data_type", s("Audio Service Type")),
                ("service_type", Value::Int(i64::from(a.service))),
            ],
        });
    }
    Stream {
        kind: if chapter_data(movie, track) || as_data(track) {
            StreamKind::Data
        } else {
            kind(track)
        },
        attached_pic: false,
        entries: e,
        disposition: disposition(true),
        tags,
        side_data,
    }
}

fn hdr_boxes(entry_boxes: &[coreav_isobmff::CodecConfig]) -> Option<Vec<SideData>> {
    let mut out = Vec::new();
    let boxes = |kind| entry_boxes.iter().filter(move |box_| box_.kind.0 == kind);
    if boxes(*b"mdcv").count() > 1 || boxes(*b"clli").count() > 1 {
        return None;
    }
    for box_ in boxes(*b"mdcv").chain(boxes(*b"clli")) {
        match &box_.kind.0 {
            b"mdcv" => {
                let (coordinates, luminance) = box_.data.split_at_checked(16)?;
                let [max0, max1, max2, max3, min0, min1, min2, min3] = luminance else {
                    return None;
                };
                let values: Vec<u16> = coordinates
                    .chunks_exact(2)
                    .filter_map(|v| {
                        let [a, b] = v else { return None };
                        Some(u16::from_be_bytes([*a, *b]))
                    })
                    .collect();
                let [gx, gy, bx, by, rx, ry, wx, wy] = values.as_slice() else {
                    return None;
                };
                let mut entries = vec![("side_data_type", s("Mastering display metadata"))];
                for (key, value) in [
                    ("red_x", rx),
                    ("red_y", ry),
                    ("green_x", gx),
                    ("green_y", gy),
                    ("blue_x", bx),
                    ("blue_y", by),
                    ("white_point_x", wx),
                    ("white_point_y", wy),
                ] {
                    entries.push((key, s(format!("{value}/50000"))));
                }
                entries.push((
                    "min_luminance",
                    s(format!(
                        "{}/10000",
                        u32::from_be_bytes([*min0, *min1, *min2, *min3])
                    )),
                ));
                entries.push((
                    "max_luminance",
                    s(format!(
                        "{}/10000",
                        u32::from_be_bytes([*max0, *max1, *max2, *max3])
                    )),
                ));
                out.push(SideData {
                    typ: "mastering_display_metadata",
                    entries,
                });
            }
            b"clli" => {
                let [max0, max1, average0, average1] = box_.data.as_slice() else {
                    return None;
                };
                out.push(SideData {
                    typ: "content_light_level_metadata",
                    entries: vec![
                        ("side_data_type", s("Content light level metadata")),
                        (
                            "max_content",
                            Value::Int(i64::from(u16::from_be_bytes([*max0, *max1]))),
                        ),
                        (
                            "max_average",
                            Value::Int(i64::from(u16::from_be_bytes([*average0, *average1]))),
                        ),
                    ],
                });
            }
            _ => {}
        }
    }
    Some(out)
}

/// How long a track of a movie with fragments lasts: to the latest decode time
/// at which its movie box's samples or one of its fragments end, whatever its
/// edit list. Gaps between fragments count, as Chromium's recordings have them.
fn whole_duration(movie: &Movie, track: &Track) -> Option<i64> {
    let mut tracks = movie.tracks.iter().zip(movie.decode_ends());
    let (_, end) = tracks.find(|(t, _)| t.stream_index == track.stream_index)?;
    end.filter(|end| *end > 0 && track.sample_duration > 0)
}

/// What stands for [`whole_duration`] where `ffprobe` states a data or
/// subtitle track's length: the durations of all samples, after the first
/// fragment's `tfdt` when the movie box holds no samples. How far `ffprobe`
/// stretches such a track in a file with a fragment for every frame is unknown.
fn summed_duration(_: &Movie, track: &Track) -> Option<i64> {
    let samples = i64::try_from(track.sample_duration)
        .ok()
        .filter(|d| *d > 0)?;
    let start = track
        .fragment_start
        .filter(|t| *t > 0 && track.sample_count == 0);
    samples.checked_add(start.unwrap_or(0))
}

/// A track's own duration in its ticks, as `ffprobe` reads it: without
/// an edit list the decode durations of every sample, no longer than the
/// media header says unless fragments follow; with an edit list and no
/// fragments, no longer than all its entries together, empty ones, dwells
/// and repeats included, whatever their rate and order, each rounded to the
/// nearest tick (crafted lists of 2 to 9 random entries); otherwise the
/// probe's ([`Track::duration`], which the stream oracle checks, is what
/// the edit list presents). `whole` gives the duration of a track in fragments
/// without an edit list.
fn media_duration(
    movie: &Movie,
    track: &Track,
    whole: fn(&Movie, &Track) -> Option<i64>,
) -> Option<i64> {
    let edited = track.duration.and_then(crate::time::rounded);
    let header = i64::try_from(track.mdhd_duration).ok().filter(|d| *d > 0);
    let samples = i64::try_from(track.sample_duration).ok().filter(|d| *d > 0);
    match (track.edit_list, samples) {
        (coreav_isobmff::EditList::None, Some(samples)) if !movie.has_fragments() => {
            Some(header.map_or(samples, |h| h.min(samples)))
        }
        (coreav_isobmff::EditList::None, Some(_)) => whole(movie, track),
        (_, Some(samples)) if !movie.has_fragments() && movie.timescale > 0 => {
            let den = edit_timescale(movie);
            let listed = track.edits.iter().try_fold(0u128, |sum, edit| {
                let ticks = u128::from(edit.segment_duration) * u128::from(track.timescale);
                sum.checked_add((ticks + den / 2) / den)
            });
            let listed = listed
                .and_then(|ticks| i64::try_from(ticks).ok())
                .unwrap_or(i64::MAX);
            Some(header.map_or(listed, |h| h.min(listed)).min(samples))
        }
        (coreav_isobmff::EditList::Simple { empty, segment, .. }, Some(samples))
            if segment > 0 && empty > 0 && movie.timescale > 0 =>
        {
            // A leading empty edit counts too, rounded to the nearest tick
            // (the development set: 7 files whose duration differed agree),
            // no longer than the samples or the media header.
            let den = edit_timescale(movie);
            u128::from(empty)
                .checked_add(u128::from(segment))
                .and_then(|t| t.checked_mul(u128::from(track.timescale)))
                .and_then(|t| i64::try_from((t + den / 2) / den).ok())
                .map(|e| header.map_or(e, |h| h.min(e)).min(samples))
        }
        (coreav_isobmff::EditList::Simple { segment, .. }, Some(samples)) if segment > 0 => {
            Some(edited.map_or(samples, |e| e.min(samples)))
        }
        (_, None) => edited.filter(|d| *d > 0).or(header),
        _ => edited,
    }
}

/// A stream's duration in its ticks as `ffprobe` reports it: a track's own
/// ([`media_duration`]), except that a data or subtitle track without an
/// edit list lasts at least as long as the longest track of the file, in its
/// own ticks rounded to the nearest (found on GoPro metadata tracks, text
/// tracks with an empty media header and tracks whose samples last zero
/// ticks; timecode tracks and tracks with an edit list keep their own).
fn stream_duration(movie: &Movie, track: &Track) -> Option<i64> {
    // Only an edit list without fragments states a duration of 0.
    let listed = !track.edits.is_empty() && !movie.has_fragments();
    let timed = matches!(track.kind, TrackKind::Data | TrackKind::Subtitle);
    let whole = if timed {
        summed_duration
    } else {
        whole_duration
    };
    let own = media_duration(movie, track, whole).filter(|d| *d > 0 || listed);
    if !timed || track.edit_list != coreav_isobmff::EditList::None {
        return own;
    }
    let longest = movie
        .tracks
        .iter()
        .filter_map(|t| {
            Some((
                i128::from(media_duration(movie, t, whole)?),
                i128::from(t.timescale.max(1)),
            ))
        })
        .max_by(|(a, x), (b, y)| (a * y).cmp(&(b * x)));
    let filled = longest.and_then(|(ticks, scale)| {
        let n = ticks.checked_mul(i128::from(track.timescale))?;
        i64::try_from((2 * n + scale).div_euclid(2 * scale)).ok()
    });
    match (own, filled.filter(|d| *d > 0)) {
        (Some(o), Some(f)) => Some(o.max(f)),
        (o, f) => o.or(f),
    }
}

/// Which of a track's first decode times `ffprobe`'s frame rate estimate
/// fits: the 4th to the 99th, once the track has [`RATE_SKIP_FROM`] of
/// them, else all. On files crafted with one interval out of step, only an
/// interval between two of these moves the estimate.
const RATE_TIMES: std::ops::Range<usize> = 3..99;

/// How many decode times a track needs before the estimate leaves out its
/// first three: crafted tracks of 6 to 16 frames show every interval, of
/// 17 to 21 frames only those after the 4th time.
const RATE_SKIP_FROM: usize = 17;

/// From how many of a fragmented track's first decode times `ffprobe`
/// guesses the rate: 20, or 40 in a time base coarser than 1/2,000 s.
fn fragment_rate_times(timescale: u32) -> usize {
    if timescale < 2_000 { 40 } else { 20 }
}

/// Below how many intervals a second the step every interval of the
/// window is a whole number of is the rate itself: crafted files whose
/// intervals share a step of 181 ticks of a 90 kHz clock (497 a second)
/// report that rate, and those whose step is 180 ticks (500 a second) the
/// standard rate their times fit.
const STEP_RATES: u64 = 500;

/// How `ffprobe` estimates the rate it lists for unevenly spaced packets.
#[derive(Clone, Copy)]
pub(super) struct Listing<'a> {
    /// What [`times_before_last`] gives.
    before: &'a [i64],
    /// These of [`super::mkv::Fit`].
    most: f64,
    fits: f64,
    faster: bool,
    /// The slowest standard rate to look for, and to look for again where none
    /// from it on fits.
    slowest: &'a [f64],
}

impl<'a> Listing<'a> {
    fn new(before: &'a [i64]) -> Self {
        Self {
            before,
            most: 0.04,
            fits: 0.01,
            faster: false,
            slowest: &[1.0, 0.75],
        }
    }

    fn fit(self, slowest: f64) -> super::mkv::Fit<'static> {
        super::mkv::Fit {
            cover: 0.8,
            slowest,
            shifts: &[0.0, 0.5],
            most: self.most,
            fits: self.fits,
            faster: self.faster,
        }
    }
}

/// The real and average rates shared by full reports and rate-only probing. The
/// encodes that have no `listing` take the rate without its rules.
pub(super) fn video_rates(
    movie: &Movie,
    track: &Track,
    head: &Head,
    info: &VideoInfo,
    listing: Option<Listing<'_>>,
) -> (String, String) {
    let frames = u64::from(track.sample_count).saturating_add(track.fragment_samples);
    let avg = Some(track.sample_duration)
        .filter(|d| *d > 0)
        .or_else(|| stream_duration(movie, track).and_then(|d| u64::try_from(d).ok()))
        .filter(|d| *d > 0)
        .and_then(|d| rate(u64::from(track.timescale.max(1)).checked_mul(frames)?, d))
        .unwrap_or_else(|| "0/0".to_owned());
    let unscanned_fragments = movie.has_fragments() && track.fragment_samples == 0;
    let single_frame = if unscanned_fragments {
        head.decode_times.len() == 1
    } else {
        frames == 1
    };
    let real = if single_frame {
        let single_rate = if unscanned_fragments {
            head.first_duration
                .and_then(|duration| rate(u64::from(track.timescale.max(1)), u64::from(duration)))
                .unwrap_or_else(|| "0/0".to_owned())
        } else {
            avg.clone()
        };
        if head.start.is_some() && single_rate != "0/0" {
            single_rate
        } else {
            "1/0".to_owned()
        }
    } else {
        // An H.264 field, or an H.265 picture.
        let tick = info
            .frame_rate
            .and_then(|(n, d)| match codec_name(movie, track).as_deref() {
                Some("h264") => Some((n, d / 2)),
                Some("hevc") => Some((n, d)),
                _ => None,
            });
        let read = if movie.has_fragments() {
            let first = fragment_rate_times(track.timescale);
            head.decode_times.get(..first)
        } else {
            None
        };
        let times = read.unwrap_or(&head.decode_times);
        real_rate(times, track.timescale, tick, listing).unwrap_or_else(|| "0/0".to_owned())
    };
    (real, avg)
}

/// `r_frame_rate`, `ffprobe`'s guess at the base frame rate, from the
/// decode times of [`RATE_TIMES`]: the rate of the step every interval
/// is a whole number of when that is a slow one ([`STEP_RATES`]) and the
/// track has [`RATE_SKIP_FROM`] frames (shorter crafted tracks report a
/// standard rate near it), else the estimate the
/// Matroska builder uses too (`mkv::estimate_rate`: the exact rate of
/// equal intervals, else the standard rate whose grid the times fit). When
/// no standard rate fits uneven intervals it is the rate of the H.264 or H.265
/// clock's `tick` (`time_scale` over `num_units_in_tick`), else of the
/// timescale: crafted files whose intervals share a step of 30 to 180
/// ticks of a 90 kHz clock report `90000/1` without timing in their
/// sequence parameter sets, and with it, whatever the step, the rate of
/// its tick (`50/1` for 1 in 50, `60000/1001` for 1,001 in 60,000),
/// unless that is above the timescale (1 in 12,801 on a 12,800 Hz clock
/// reports `12800/1`).
///
/// Where [`RATE_TIMES`] fit no standard rate, `ffprobe` tries the packets it
/// has read, and it reads on until it has a packet of every video and sound
/// track: `before` of `listing`. On made clips it took packets up to 4.68
/// seconds after the first and none from 4.82 on. It gives up a standard rate
/// that the first packets fit badly.
fn real_rate(
    times: &[i64],
    timescale: u32,
    tick: Option<(u64, u64)>,
    listing: Option<Listing<'_>>,
) -> Option<String> {
    if let Some(step) = slow_step(times, timescale) {
        return rate(u64::from(timescale), step);
    }
    let tb = (1, i64::from(timescale.max(1)));
    let plain = Listing {
        most: f64::INFINITY,
        slowest: &[0.0],
        ..Listing::new(&[])
    };
    let limits = listing.unwrap_or(plain);
    let before = listing.map(|listing| listing.before);
    let all = times.get(..RATE_TIMES.end).unwrap_or(times);
    let guess = |slowest| {
        let estimate = |times| super::mkv::estimate_rate_on(times, tb, limits.fit(slowest));
        Some(match estimate(all)? {
            super::mkv::Estimate::Base(_, _, false) => {
                let usual = times
                    .get(..super::mkv::rate_window(times, tb))
                    .unwrap_or(times);
                estimate(before.filter(|b| b.len() > usual.len()).unwrap_or(usual))?
            }
            guess => guess,
        })
    };
    let mut found = None;
    for &slowest in limits.slowest {
        found = Some(guess(slowest)?);
        if !matches!(found, Some(super::mkv::Estimate::Base(_, _, false))) {
            break;
        }
    }
    match found? {
        super::mkv::Estimate::Standard(n, d) | super::mkv::Estimate::Base(n, d, true) => rate(n, d),
        super::mkv::Estimate::Base(_, _, false) => {
            let ticks = (u64::from(timescale), 1);
            let (n, d) = tick
                .filter(|(n, d)| *n <= ticks.0.saturating_mul(*d))
                .unwrap_or(ticks);
            rate(n, d)
        }
    }
}

/// The step that every interval of [`RATE_TIMES`] is a whole number of, where
/// it is the rate itself, as [`real_rate`] says.
fn slow_step(times: &[i64], timescale: u32) -> Option<u64> {
    if times.len() < RATE_SKIP_FROM {
        return None;
    }
    let window = times
        .get(RATE_TIMES.start..RATE_TIMES.end.min(times.len()))
        .unwrap_or(times);
    let step = window
        .windows(2)
        .filter_map(|w| match *w {
            [a, b] if b > a => u64::try_from(b - a).ok(),
            _ => None,
        })
        .fold(0, compat::gcd);
    (step > 0 && u64::from(timescale) < STEP_RATES.saturating_mul(step)).then_some(step)
}

/// Whether FFmpeg finds a frame rate that the decode `times` of a track's sample
/// table fit, before it has read a packet. If not, it reads and decodes the
/// first packets when it opens the file. Found black box: this is so exactly
/// where [`real_rate`] finds no rate among the first of them.
#[cfg(feature = "thumbnail")]
pub(crate) fn has_common_rate(times: &[i64], timescale: u32) -> bool {
    let all = times.get(..RATE_TIMES.end).unwrap_or(times);
    let listing = Listing::new(&[]);
    let fits = |slowest: &f64| {
        let tb = (1, i64::from(timescale.max(1)));
        let found = super::mkv::estimate_rate_on(all, tb, listing.fit(*slowest));
        !matches!(found, Some(super::mkv::Estimate::Base(_, _, false)))
    };
    slow_step(times, timescale).is_some() || listing.slowest.iter().any(fits)
}

/// `N/D` in lowest terms, as `ffprobe` prints a rate; `0/0` for nothing.
pub fn rate(n: u64, d: u64) -> Option<String> {
    if n == 0 || d == 0 {
        return None;
    }
    let g = compat::gcd(n, d);
    Some(format!("{}/{}", n / g, d / g))
}

/// The disposition flags, in `ffprobe`'s order.
pub fn disposition(default: bool) -> Entries {
    [
        "default",
        "dub",
        "original",
        "comment",
        "lyrics",
        "karaoke",
        "forced",
        "hearing_impaired",
        "visual_impaired",
        "clean_effects",
        "attached_pic",
        "timed_thumbnails",
        "non_diegetic",
        "captions",
        "descriptions",
        "metadata",
        "dependent",
        "still_image",
        "multilayer",
    ]
    .into_iter()
    .map(|k| (k, Value::Int(i64::from(k == "default" && default))))
    .collect()
}

/// The sample aspect ratio that a track's matrix or the size in its header
/// gives. Found black box on entries without `pasp`: a matrix whose scales
/// across and down are both under 256 and differ by more than a hundredth
/// gives their ratio, however it turns the picture. With any other matrix,
/// the size over the picture's size does: a 640×240 header over a 320×240
/// picture is 2:1, a 400×300 one 1:1, and the picture's own size none. Only
/// whole pixels of it count. A width or height of exactly 0 in the header
/// rules out the matrix's scales too.
fn header_aspect(
    size: (u32, u32),
    matrix: &[i32; 9],
    w: Option<u32>,
    h: Option<u32>,
) -> Option<(u32, u32)> {
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    let square = |v: i32| u64::from(v.unsigned_abs()).pow(2);
    let [a, b, _, c, d, ..] = matrix.map(square);
    let (across, down) = ((a + c).isqrt(), (b + d).isqrt());
    let scales = 1..256 << 16;
    if scales.contains(&across) && scales.contains(&down) && 100 * across.abs_diff(down) > down {
        let exact = across * across == a + c && down * down == b + d;
        return exact.then(|| lowest(across, down)).flatten();
    }
    let (w, h) = (w?, h?);
    let (dw, dh) = (size.0 >> 16, size.1 >> 16);
    if dw == 0 || dh == 0 || (dw, dh) == (w, h) {
        return None;
    }
    lowest(u64::from(dw) * u64::from(h), u64::from(dh) * u64::from(w))
}

fn lowest(n: u64, m: u64) -> Option<(u32, u32)> {
    let (mut a, mut b) = (n, m);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Some((
        u32::try_from(n.checked_div(a)?).ok()?,
        u32::try_from(m.checked_div(a)?).ok()?,
    ))
}

/// The counterclockwise angle in whole degrees, toward zero, by which a
/// matrix turns the picture once each axis is scaled back to unit length
/// (found black box: a turn of 30 degrees stored as 56756 and 32768 is
/// -29, of -10 degrees 9; a skew of 1000 is 0).
fn rotation(m: &[i32; 9]) -> i64 {
    let [a, b, _, c, d, ..] = m.map(f64::from);
    let (sx, sy) = ((a * a + c * c).sqrt(), (b * b + d * d).sqrt());
    if sx == 0.0 || sy == 0.0 {
        return 0;
    }
    let (x, y) = (a / sx, b / sy);
    let degrees = if y.abs() > x.abs() {
        y.signum() * 90.0 - atan_degrees(x / y)
    } else if x > 0.0 {
        atan_degrees(y / x)
    } else if x < 0.0 {
        atan_degrees(y / x) + if y < 0.0 { -180.0 } else { 180.0 }
    } else {
        0.0
    };
    -degrees as i64
}

/// The arctangent of `t`, at most 1 in size, in degrees, from its series
/// after halving the angle twice, with no C math library (the start-up
/// cost of linking one, `docs/design/audio-decode.md`). Exact at 0 and 45.
fn atan_degrees(t: f64) -> f64 {
    if t.abs() == 1.0 {
        return 45.0 * t;
    }
    let mut t = t;
    for _ in 0..2 {
        t /= 1.0 + (1.0 + t * t).sqrt();
    }
    let (mut term, mut sum) = (t, 0.0);
    for k in 0..12 {
        sum += term / f64::from(2 * k + 1);
        term *= -t * t;
    }
    sum * 4.0 * (180.0 / std::f64::consts::PI)
}

/// A display matrix as `ffprobe` prints one: three rows of three
/// right-aligned numbers, each row headed by its offset.
fn display_matrix(m: &[i32; 9]) -> String {
    let mut out = String::from("\n");
    for row in 0..3 {
        out.push_str(&format!("{row:08x}: "));
        for col in 0..3 {
            let v = m.get(row * 3 + col).copied().unwrap_or(0);
            out.push_str(&format!("{v:12}"));
        }
        out.push('\n');
    }
    out
}

/// The size of the codec configuration a decoder gets.
fn extradata_size(track: &Track) -> Option<usize> {
    let config = track.description.codec_config.as_ref()?;
    match &config.kind.0 {
        b"avcC" | b"hvcC" | b"av1C" => Some(config.data.len()),
        _ => None,
    }
}

/// Whether `track` is a chapter track whose start `ffprobe` never learns: it
/// reads no packets of one, and takes a start from an edit list only in a movie
/// without an `mvex` box.
fn unread_chapters(movie: &Movie, track: &Track) -> bool {
    chapter_data(movie, track)
        && (movie.fragmented || track.edit_list == coreav_isobmff::EditList::None)
}

/// The text and data tracks of a movie with an `mvex` box, also one without any
/// fragment, that start before its audio and video, but whose packets `ffprobe`
/// has not read when it states the streams: it reads until every audio and
/// video track had a packet, and a video track without samples in the movie box
/// 21 of them (41 in a time base coarser than 1/2,000 s), but no further once
/// it has 5,000,000 bytes of packets. Chapters are never read as packets. Such
/// a track takes the times of the format. Its start does not count for them,
/// and its length does where it is less than one second longer. Found with
/// files by `ffmpeg` in which the text is stored before and after each of these
/// bounds. None where the fragments cannot be read. In a movie without `mvex`
/// only a chapter track without an edit list is such a track.
fn unread_text<S: Source>(
    movie: &Movie,
    spans: &[Span],
    shifts: &[Result<i64, coreav_isobmff::Error>],
    source: &mut S,
    limits: &Limits,
) -> Vec<usize> {
    let Some(first) = span(spans).0 else {
        return Vec::new();
    };
    let media = |track: &Track| matches!(track.kind, TrackKind::Video | TrackKind::Audio);
    let mut unread: Vec<usize> = movie
        .tracks
        .iter()
        .zip(spans)
        .filter(|(track, (_, timescale, start, _))| {
            !media(track)
                && (movie.fragmented || unread_chapters(movie, track))
                && start
                    .and_then(|s| us(s, *timescale))
                    .is_some_and(|s| s < first)
        })
        .map(|(track, _)| track.index)
        .collect();
    let listed = |i: &usize| {
        let track = movie.tracks.get(*i);
        track.is_some_and(|track| !chapter_data(movie, track))
    };
    if !unread.iter().any(listed) {
        return unread;
    }
    let mut wanted = vec![0u32; movie.tracks.len()];
    let mut packets = Vec::new();
    for (track, wanted) in movie.tracks.iter().zip(&mut wanted) {
        if chapter_data(movie, track) {
            packets.push(VecDeque::new());
            continue;
        }
        let Some(Ok(shift)) = shifts.get(track.index) else {
            return Vec::new();
        };
        let mut budget = Budget::new(limits);
        let Ok(read) = movie.packets(track.index, &mut *source, limits, &mut budget) else {
            return Vec::new();
        };
        let read = read.map(|packet| {
            let packet = packet?;
            let due = listed_micros(Some(track), &packet, *shift);
            Ok(((due, packet.offset), u64::from(packet.size)))
        });
        let Ok::<_, coreav_isobmff::Error>(next) = read_ahead(media(track), read) else {
            return Vec::new();
        };
        *wanted = match track.kind {
            _ if next.is_empty() => 0,
            TrackKind::Video if track.sample_count > 0 => 1,
            TrackKind::Video if track.timescale < 2000 => 41,
            TrackKind::Video => 21,
            TrackKind::Audio => 1,
            _ => 0,
        };
        packets.push(next);
    }
    let mut bytes = 0u64;
    while bytes < 5_000_000 && wanted.iter().any(|n| *n > 0) && unread.iter().any(listed) {
        let live = packets.iter().enumerate();
        let live = live.filter_map(|(i, next)| Some((i, *next.front()?)));
        let Some((i, (_, size))) =
            live.reduce(|a, b| if listed_first(b.1.0, a.1.0) { b } else { a })
        else {
            break;
        };
        bytes = bytes.saturating_add(size);
        unread.retain(|track| *track != i);
        packets.get_mut(i).and_then(VecDeque::pop_front);
        if let Some(n) = wanted.get_mut(i) {
            *n = n.saturating_sub(1);
        }
    }
    unread
}

/// The packets of a track that [`unread_text`] looks at. The file sets how many
/// are due together, so that is a fixed number. At ordinary rates 256 audio or
/// video packets last more than a second, and then other packets are due first.
fn read_ahead<T, E>(
    media: bool,
    packets: impl Iterator<Item = Result<T, E>>,
) -> Result<VecDeque<T>, E> {
    packets.take(if media { 256 } else { 1 }).collect()
}

/// A track's kind, time scale, start and duration, both in its ticks.
type Span = (StreamKind, i64, Option<i64>, Option<i64>);

/// A start and a duration in microseconds, in ticks.
fn in_ticks(times: super::Times, timescale: i64) -> super::Times {
    let ticks = |us: i64| {
        let n = i128::from(us) * i128::from(timescale);
        i64::try_from((2 * n + 1_000_000).div_euclid(2_000_000)).ok()
    };
    (times.0.and_then(ticks), times.1.and_then(ticks))
}

/// States a start and a duration in ticks in a stream.
pub(super) fn state_times(stream: &mut Stream, (start, duration): super::Times, timescale: i64) {
    let seconds = |ticks| time(ticks, 1, timescale);
    for (key, value) in &mut stream.entries {
        match *key {
            "start_pts" => *value = start.map_or(Value::Na, Value::Int),
            "start_time" => *value = start.map_or(Value::Na, seconds),
            "duration_ts" => *value = duration.map_or(Value::Na, Value::Int),
            "duration" => *value = duration.map_or(Value::Na, seconds),
            _ => {}
        }
    }
}

/// The decode time a packet is listed at (moved back by the track's smallest
/// composition offset, `shift`), in microseconds rounded to the nearest.
fn listed_micros(track: Option<&Track>, p: &coreav_isobmff::Packet, shift: i64) -> i128 {
    let ts = i128::from(track.map_or(1, |t| t.timescale.max(1)));
    let dts = p.presentation_dts.map_or(i128::from(p.dts), |r| r.round());
    let v = dts
        .saturating_sub(i128::from(shift))
        .saturating_mul(1_000_000);
    let half = ts / 2;
    if v >= 0 {
        v.saturating_add(half) / ts
    } else {
        v.saturating_sub(half) / ts
    }
}

/// Whether `ffprobe` lists a track's next packet before the `best` one of the
/// tracks before it, each given as its [`listed_micros`] and its offset: the
/// one stored first when they are due within a second of each other, else the
/// one due first.
fn listed_first((due, offset): (i128, u64), (best_due, best): (i128, u64)) -> bool {
    if best_due.abs_diff(due) <= 1_000_000 {
        offset < best
    } else {
        due < best_due
    }
}

/// The spans `ffprobe` prints for the tracks of a movie with fragments, whose
/// edit lists it doesn't cut from the samples: when it has opened the file, and
/// when it has read every packet. A video or audio track starts with its first
/// packet, before 0 where the edit list starts inside it, also when a later
/// packet is shown earlier, and lasts as long as its samples, or before they
/// are read as its segment index says where that is shorter
/// ([`indexed_durations`]; with reordered pictures the index of a file by
/// `ffmpeg` can end past every sample, and `ffprobe` too,
/// `KD-FF9-FIXTURE-SIDX-DURATION`). AAC starts where its edit list says, and so
/// does a track with samples in the movie box too. Found on cuts by `ffmpeg`
/// and on crafted edit lists. `first` leaves out tracks with negative
/// composition offsets, whose presentation times `ffprobe` moves: they keep
/// their start. A file with any other track, such as PCM, G.711, text, chapters
/// or a time code, keeps its spans, because each kind has rules of its own. So
/// does one with an index that is malformed or over a limit, because nothing
/// else needs the indexes after the first fragment.
fn printed_spans<S: Source>(
    movie: &Movie,
    spans: &[Span],
    first: &[Option<i64>],
    source: &mut S,
    limits: &Limits,
) -> Result<[Vec<Span>; 2], coreav_isobmff::Error> {
    let known = |track: &Track| match track.kind {
        TrackKind::Video => true,
        TrackKind::Audio => matches!(
            track.description.codec,
            Codec::Aac
                | Codec::Mp3
                | Codec::Opus
                | Codec::Flac
                | Codec::Alac
                | Codec::Ac3
                | Codec::Eac3
        ),
        _ => false,
    };
    if !movie.has_fragments() || !movie.tracks.iter().all(known) {
        return Ok([spans.to_vec(), spans.to_vec()]);
    }
    let whole: Vec<_> = movie
        .tracks
        .iter()
        .map(|track| whole_duration(movie, track))
        .collect();
    let mut opened = whole.clone();
    if !movie.segment_indexes.is_empty() {
        let indexed = match indexed_durations(movie, source, limits) {
            Ok(indexed) => indexed,
            Err(error @ coreav_isobmff::Error::Io(_)) => return Err(error),
            Err(_) => return Ok([spans.to_vec(), spans.to_vec()]),
        };
        for (whole, indexed) in opened.iter_mut().zip(indexed) {
            *whole = whole.map(|whole| indexed.map_or(whole, |end| whole.min(end)));
        }
    }
    Ok([opened, whole].map(|durations| {
        let mut printed = spans.to_vec();
        let tracks = movie.tracks.iter().zip(first).zip(durations);
        for (((track, first), whole), (.., start, duration)) in tracks.zip(&mut printed) {
            let edited = track.edit_list != coreav_isobmff::EditList::None;
            let uncut = track.description.codec != Codec::Aac;
            if uncut && first.is_some() && !(edited && track.sample_count > 0) {
                *start = *first;
            }
            if edited && whole.is_some() {
                *duration = whole;
            }
        }
        printed
    }))
}

/// How long the tracks of a movie with segment indexes last for `ffprobe`: to
/// the end of the last index, or of the samples in the fragments after it that
/// it reads before it states the streams, where that is later. It reads the
/// fragments before the last index of any track, and until it has a packet of
/// every audio track and 21 of a video track (41 in a time base coarser than
/// 1/2,000 s). None unless every track has an index and one of the last ones
/// reaches the last fragment, without which `ffprobe` reads the fragments.
/// Found on DASH and HLS files by `ffmpeg` with 1 to 200 frames.
fn indexed_durations<S: Source>(
    movie: &Movie,
    source: &mut S,
    limits: &Limits,
) -> Result<Vec<Option<i64>>, coreav_isobmff::Error> {
    let none = vec![None; movie.tracks.len()];
    let found = movie.read_segment_indexes(&mut *source, limits)?;
    let Some(last_fragment) = found.fragments.last() else {
        return Ok(none);
    };
    let mut ends = Vec::with_capacity(movie.tracks.len());
    let mut enough = 0;
    let mut reached = false;
    for (track, index) in movie.tracks.iter().zip(&found.last) {
        let usable = index
            .as_ref()
            .filter(|(_, index)| index.timescale == track.timescale && track.sample_count == 0);
        let Some((at, index)) = usable else {
            return Ok(none);
        };
        reached |= index
            .references
            .last()
            .is_some_and(|r| r.offset.saturating_add(u64::from(r.size)) > *last_fragment);
        let total = index
            .references
            .iter()
            .map(|r| u64::from(r.duration))
            .sum::<u64>();
        let end = index.earliest_presentation_time.saturating_add(total);
        ends.push((*at, i64::try_from(end).ok()));
        enough = enough.max(*at);
        let wanted = match track.kind {
            TrackKind::Video if track.timescale < 2_000 => 41,
            TrackKind::Video => 21,
            _ => 1,
        };
        let mut budget = Budget::new(limits);
        let packets = match movie.packets(track.index, &mut *source, limits, &mut budget) {
            Ok(packets) => packets,
            Err(error) => return quiet(error).map(|()| none),
        };
        match packets.take(wanted).enumerate().last() {
            Some((i, Ok(packet))) if i + 1 == wanted => enough = packet.offset.max(enough),
            _ => enough = u64::MAX,
        }
    }
    if !reached {
        return Ok(none);
    }
    let unread = found.fragments.iter().find(|at| **at > enough);
    for (track, (index, end)) in movie.tracks.iter().zip(&mut ends) {
        let mut budget = Budget::new(limits);
        let packets = match movie.packets(track.index, &mut *source, limits, &mut budget) {
            Ok(packets) => packets,
            Err(error) => return quiet(error).map(|()| none),
        };
        for packet in packets {
            let packet = match packet {
                Ok(packet) => packet,
                Err(error) => {
                    quiet(error)?;
                    break;
                }
            };
            if unread.is_some_and(|at| packet.offset > *at) {
                break;
            }
            if packet.offset > *index {
                let read = packet.dts.saturating_add(i64::from(packet.duration));
                *end = end.map(|end| end.max(read));
            }
        }
    }
    Ok(ends.into_iter().map(|(_, end)| end).collect())
}

/// Takes the starts of the `unread` tracks out of `spans`; how long the
/// longest of them lasts, in microseconds.
fn without_unread(spans: &mut [Span], unread: &[usize]) -> Option<i64> {
    let mut lasting = None;
    for &i in unread {
        if let Some((_, timescale, start, duration)) = spans.get_mut(i) {
            *start = None;
            lasting = lasting.max(duration.and_then(|d| us(d, *timescale)));
        }
    }
    lasting
}

/// [`output_span`], as long as the unread tracks where those last less than
/// a second longer.
fn lasting_span(spans: &[Span], lasting: Option<i64>) -> (Option<i64>, Option<i64>) {
    let mut timing = output_span(spans);
    if let (Some(duration), Some(lasting)) = (&mut timing.1, lasting)
        && lasting < duration.saturating_add(1_000_000)
    {
        *duration = lasting.max(*duration);
    }
    timing
}

/// The format's start and duration in microseconds, as `ffprobe` counts
/// them from the streams. The earliest ancillary start comes before the first
/// audio/video start only when it is less than one second earlier, and the
/// latest ancillary end extends the audio/video end only when it is less than
/// one second later.
/// Each start and duration is rounded to microseconds before taking the bounds.
fn output_span(streams: &[Span]) -> (Option<i64>, Option<i64>) {
    let mut av_start: Option<i64> = None;
    let mut other_start: Option<i64> = None;
    let mut av_end: Option<i64> = None;
    let mut other_end: Option<i64> = None;
    for (kind, timescale, start, duration) in streams {
        let Some(start) = start.and_then(|s| us(s, *timescale)) else {
            continue;
        };
        let (first, last) = if matches!(kind, StreamKind::Video | StreamKind::Audio) {
            (&mut av_start, &mut av_end)
        } else {
            (&mut other_start, &mut other_end)
        };
        *first = Some(first.map_or(start, |f| f.min(start)));
        if let Some(end) = duration
            .and_then(|d| us(d, *timescale))
            .and_then(|d| start.checked_add(d))
        {
            *last = Some(last.map_or(end, |l| l.max(end)));
        }
    }
    let first = super::format_start(av_start, other_start);
    let last = match (av_end, other_end) {
        (Some(av), Some(other)) if i128::from(other) < i128::from(av) + 1_000_000 => {
            Some(av.max(other))
        }
        (av, other) => av.or(other),
    };
    let duration = first
        .zip(last)
        .and_then(|(f, l)| l.checked_sub(f))
        .filter(|d| *d > 0);
    (first, duration)
}

fn us(ticks: i64, timescale: i64) -> Option<i64> {
    let v = i128::from(ticks).checked_mul(1_000_000)?;
    let den = i128::from(timescale);
    let half = den / 2;
    let q = if v >= 0 {
        (v + half) / den
    } else {
        (v - half) / den
    };
    i64::try_from(q).ok()
}

fn span(streams: &[Span]) -> (Option<i64>, Option<i64>) {
    let av = streams
        .iter()
        .any(|(k, ..)| matches!(k, StreamKind::Video | StreamKind::Audio));
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    for (kind, timescale, start, duration) in streams {
        let other = av && !matches!(kind, StreamKind::Video | StreamKind::Audio);
        let Some(start) = start.and_then(|s| us(s, *timescale)) else {
            continue;
        };
        if !other {
            first = Some(first.map_or(start, |f| f.min(start)));
        }
        let ends = !other || *kind == StreamKind::Subtitle;
        if let Some(end) = duration
            .and_then(|d| us(d, *timescale))
            .and_then(|d| start.checked_add(d))
            .filter(|_| ends)
        {
            last = Some(last.map_or(end, |l| l.max(end)));
        }
    }
    let duration = first
        .zip(last)
        .and_then(|(f, l)| l.checked_sub(f))
        .filter(|d| *d > 0);
    (first, duration)
}

fn format(
    movie: &Movie,
    probed: &crate::probe::Probed,
    name: &str,
    (start, micros): (Option<i64>, Option<i64>),
    stream_group_count: Option<usize>,
) -> Entries {
    let super::FormatTiming {
        start,
        duration,
        bit_rate,
    } = format_timing(probed.size, (start, micros));
    vec![
        ("filename", s(name)),
        (
            "nb_streams",
            int(movie.tracks.len().saturating_add(movie.dropped.len())),
        ),
        ("nb_programs", Value::Int(0)),
        (
            "nb_stream_groups",
            stream_group_count.map_or(Value::Na, int),
        ),
        ("format_name", s(FORMAT_NAME)),
        ("format_long_name", s(FORMAT_LONG_NAME)),
        ("start_time", start),
        ("duration", duration),
        ("size", Value::Unit(int_u64(probed.size), Unit::Byte)),
        ("bit_rate", bit_rate),
        ("probe_score", Value::Int(100)),
    ]
}

fn format_timing(size: u64, (start, micros): (Option<i64>, Option<i64>)) -> super::FormatTiming {
    super::FormatTiming {
        start: start.map_or(Value::Na, |us| time(us, 1, 1_000_000)),
        duration: micros.map_or(Value::Na, |us| time(us, 1, 1_000_000)),
        bit_rate: micros
            .and_then(|us| compat::format_bit_rate(size, us))
            .map_or(Value::Na, |b| Value::Unit(int_u64(b), Unit::BitRate)),
    }
}

fn int_u64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// The packets of every track, merged by file position.
pub fn packets<'a, S: Source + 'a>(
    probed: IsoProbedPackets,
    mut source: S,
) -> Box<dyn PacketSource + 'a> {
    let prepared = probed.shifts.and_then(|shifts| {
        prepare(
            &probed.movie,
            &probed.ends,
            &probed.steps,
            shifts,
            &mut source,
            &probed.limits,
        )
    });
    Box::new(IsoPackets {
        source: RefCell::new(source),
        movie: probed.movie,
        priming: probed.priming,
        prepared,
        steps: probed.steps,
        covers: probed.covers,
        pictures: probed.pictures,
        limits: probed.limits,
    })
}

/// The complete sample-derived plans a packet listing needs before it starts.
struct Prepared {
    shifts: Vec<i64>,
    plans: Vec<Plan>,
    edits: Vec<Option<EditPlan>>,
    spliced: Vec<Option<Spliced>>,
}

fn prepare<S: Source>(
    movie: &Movie,
    ends: &[Listed],
    steps: &[Option<i64>],
    shifts: Vec<i64>,
    source: &mut S,
    limits: &Limits,
) -> Result<Prepared, coreav_isobmff::Error> {
    let itunes = movie.itunes_gapless(&mut *source)?;
    let plans = movie
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            // The decode step most of the first samples take (a first
            // sample can hold the encoder's priming too).
            let (median, frame) = if t.kind == TrackKind::Audio {
                let head = head(movie, t, &mut *source, limits)?;
                let mut steps = head.steps;
                steps.sort_unstable();
                // An E-AC-3 frame's blocks are in its header.
                let mut header = Vec::new();
                if let (Codec::Eac3, Some((offset, size))) = (t.description.codec, head.first) {
                    header.resize(usize::try_from(size.min(8)).unwrap_or(0), 0);
                    if source.read_exact_at(offset, &mut header).is_err() {
                        header.clear();
                    }
                }
                (
                    steps.get(steps.len() / 2).copied(),
                    decoded_frame(t, &header),
                )
            } else {
                (None, None)
            };
            Ok(plan(
                movie,
                t,
                ends.get(i).copied().unwrap_or_default(),
                steps.get(i).copied().flatten(),
                median,
                frame,
                itunes,
            ))
        })
        .collect::<Result<_, coreav_isobmff::Error>>()?;
    let gapless = itunes
        .map(|g| i64::from(g.encoder_delay))
        .filter(|d| *d > 0);
    let edits = movie
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let shift = shifts.get(i).copied().unwrap_or(0);
            let step = steps.get(i).copied().flatten();
            if grouping(movie, t, step).is_some() {
                return Ok(None);
            }
            edit_plan(movie, t, shift, gapless, &mut *source, limits)
        })
        .collect::<Result<_, _>>()?;
    let mut work = Work {
        held: MAX_SPLICED_SAMPLES,
        steps: limits.max_sample_work,
    };
    let spliced = movie
        .tracks
        .iter()
        .map(|t| spliced(movie, t, &mut *source, limits, &mut work))
        .collect::<Result<_, _>>()?;
    Ok(Prepared {
        shifts,
        plans,
        edits,
        spliced,
    })
}

/// A track whose edit list has several entries, listed as `ffprobe` lists
/// it (`docs/design/edit-lists.md`, "What `ffprobe` lists"): each media
/// edit in turn, from its preroll sample to the sync sample shown after its
/// last presented one, so that a sample can be listed several times.
struct Spliced {
    /// The track's samples, in decode order.
    samples: Vec<Held>,
    /// The media edits' listings, in turn.
    segments: Vec<Segment>,
    /// Whether every one presents a sample: how `ffprobe` times the others
    /// is not modelled.
    settled: bool,
}

/// One media edit's listing.
#[derive(Clone, Copy, Debug)]
struct Segment {
    /// The first sample listed (decode order).
    first: usize,
    /// The last one.
    last: usize,
    /// What the composition and decode times of its samples move by.
    offset: i64,
    /// The media times it presents, `[start, end)`.
    window: (i64, i64),
    /// Whether a sample is presented when its interval overlaps the window
    /// (the first edit of an audio track) rather than when it starts in it.
    overlap: bool,
}

impl Spliced {
    /// The duration of the packet listed after `listed` others in a track
    /// without composition offsets: `ffprobe` gives it that of the sample at
    /// that place in the tables, or one frame of a [`Plan::framed`] codec.
    /// `None` past them, or where that is 0.
    fn lasting(&self, listed: usize, plan: Plan) -> Option<Option<i64>> {
        let sample = self.samples.get(listed)?;
        if let (true, Fill::Frame(Some(frame))) = (plan.framed, plan.fill) {
            return Some(Some(frame));
        }
        (sample.duration > 0).then(|| Some(i64::from(sample.duration)))
    }
}

impl Segment {
    fn presents(&self, cts: i64, duration: u32) -> bool {
        let (start, end) = self.window;
        if self.overlap {
            cts.saturating_add(i64::from(duration)) > start && cts < end
        } else {
            cts >= start && cts < end
        }
    }
}

/// A sample held for a [`Spliced`] listing.
#[derive(Clone, Copy, Debug)]
struct Held {
    sample: u64,
    offset: u64,
    size: u32,
    dts: i64,
    cts: i64,
    duration: u32,
    keyframe: bool,
}

impl Held {
    fn of(p: &coreav_isobmff::Packet) -> Self {
        Self {
            sample: p.sample,
            offset: p.offset,
            size: p.size,
            dts: p.dts,
            cts: p.cts,
            duration: p.duration,
            keyframe: p.keyframe,
        }
    }

    /// The packet, at its edit's times.
    fn packet(&self, segment: &Segment) -> coreav_isobmff::Packet {
        let by = i128::from(segment.offset);
        coreav_isobmff::Packet {
            sample: self.sample,
            offset: self.offset,
            size: self.size,
            dts: self.dts,
            cts: self.cts,
            duration: self.duration,
            keyframe: self.keyframe,
            pts: Some(coreav_isobmff::Rational::from_int(
                i128::from(self.cts) + by,
            )),
            presentation_dts: Some(coreav_isobmff::Rational::from_int(
                i128::from(self.dts) + by,
            )),
            presented: segment.presents(self.cts, self.duration),
        }
    }
}

/// How many samples the tracks with several edits may hold for their
/// listings, all together (48 bytes each).
const MAX_SPLICED_SAMPLES: usize = 1_000_000;

/// What building and listing the tracks with several edits may spend, all
/// together: one step per sample searched or listed. Past it, a track keeps
/// the library's listing.
#[derive(Debug)]
struct Work {
    /// Samples the listings may still hold.
    held: usize,
    /// Steps left.
    steps: u64,
}

impl Work {
    fn spend(&mut self, steps: u64) -> Result<(), Exhausted> {
        self.steps = self.steps.checked_sub(steps).ok_or(Exhausted)?;
        Ok(())
    }
}

/// [`Work`] ran out.
#[derive(Debug)]
struct Exhausted;

/// Why a multiple-edit listing could not be prepared.
enum Unbuilt {
    Exhausted,
    Failed(coreav_isobmff::Error),
}

impl From<Exhausted> for Unbuilt {
    fn from(_: Exhausted) -> Self {
        Self::Exhausted
    }
}

/// Where composition times can lie from decode times in a held track, for
/// searching it by decode time, which never decreases.
#[derive(Clone, Copy, Debug)]
struct Reach {
    /// The smallest and largest composition offsets.
    min: i64,
    max: i64,
    /// The longest sample.
    duration: i64,
}

impl Reach {
    fn of(samples: &[Held]) -> Self {
        let mut reach = Self {
            min: 0,
            max: 0,
            duration: 0,
        };
        for p in samples {
            let offset = p.cts.saturating_sub(p.dts);
            reach.min = reach.min.min(offset);
            reach.max = reach.max.max(offset);
            reach.duration = reach.duration.max(i64::from(p.duration));
        }
        reach
    }

    /// The first sample composed at or after `m`.
    fn first_from(
        &self,
        samples: &[Held],
        m: i64,
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        let lo = samples.partition_point(|p| p.dts.saturating_add(self.max) < m);
        for (i, p) in samples.iter().enumerate().skip(lo) {
            work.spend(1)?;
            if p.cts >= m {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// The smallest composition time at or after `m`, from sample `f` on.
    fn snap(
        &self,
        samples: &[Held],
        f: usize,
        m: i64,
        work: &mut Work,
    ) -> Result<Option<i64>, Exhausted> {
        let mut best: Option<i64> = None;
        for p in samples.iter().skip(f) {
            if best.is_some_and(|b| p.dts.saturating_add(self.min) >= b) {
                break;
            }
            work.spend(1)?;
            if p.cts >= m {
                best = Some(best.map_or(p.cts, |b| b.min(p.cts)));
            }
        }
        Ok(best)
    }

    /// The last sample composed at or before `m`.
    fn last_by(
        &self,
        samples: &[Held],
        m: i64,
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        let hi = samples.partition_point(|p| p.dts.saturating_add(self.min) <= m);
        for (i, p) in samples.iter().enumerate().take(hi).rev() {
            work.spend(1)?;
            if p.cts <= m {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// The first sample, from `f` on, composed in `[start, end)`.
    fn first_within(
        &self,
        samples: &[Held],
        f: usize,
        (start, end): (i64, i64),
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        for (i, p) in samples.iter().enumerate().skip(f) {
            if p.dts.saturating_add(self.min) >= end {
                break;
            }
            work.spend(1)?;
            if p.cts >= start && p.cts < end {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// The first sample lasting past `from`.
    fn first_past(
        &self,
        samples: &[Held],
        from: i64,
        work: &mut Work,
    ) -> Result<Option<usize>, Exhausted> {
        let lo = samples.partition_point(|p| {
            p.dts.saturating_add(self.max).saturating_add(self.duration) <= from
        });
        for (i, p) in samples.iter().enumerate().skip(lo) {
            work.spend(1)?;
            if p.cts.saturating_add(i64::from(p.duration)) > from {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// The last sample `segment` presents, and the latest composition time of
    /// those it presents.
    fn last_shown(
        &self,
        samples: &[Held],
        segment: &Segment,
        work: &mut Work,
    ) -> Result<Option<(usize, i64)>, Exhausted> {
        let (start, end) = segment.window;
        let hi = samples.partition_point(|p| p.dts.saturating_add(self.min) < end);
        let reach = self
            .max
            .saturating_add(if segment.overlap { self.duration } else { 0 });
        let mut last: Option<(usize, i64)> = None;
        for (i, p) in samples.iter().enumerate().take(hi).rev() {
            if p.dts.saturating_add(reach) < start
                || last.is_some_and(|(_, cts)| p.dts.saturating_add(self.max) <= cts)
            {
                break;
            }
            work.spend(1)?;
            if segment.presents(p.cts, p.duration) {
                last = Some(last.map_or((i, p.cts), |(at, cts)| (at, cts.max(p.cts))));
            }
        }
        Ok(last)
    }
}

/// A track's [`Spliced`] listing; `None` for a track without several
/// edits, in a movie with fragments, or, unless it is video, with a media
/// time below -1 (not measured). `ffprobe` ignores the entries' rates.
fn spliced<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
    work: &mut Work,
) -> Result<Option<Spliced>, coreav_isobmff::Error> {
    let mut steps = Work {
        held: work.held,
        steps: work.steps,
    };
    let listing = match spliced_within(movie, track, source, limits, &mut steps) {
        Ok(Some(listing)) => listing,
        Ok(None) | Err(Unbuilt::Exhausted) => return Ok(None),
        Err(Unbuilt::Failed(error)) => return Err(error),
    };
    // Only a listing built in full spends what it held and searched; one
    // that ran out leaves the rest to the other tracks.
    work.held = work.held.saturating_sub(listing.samples.len());
    work.steps = steps.steps;
    Ok(Some(listing))
}

fn spliced_within<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
    work: &mut Work,
) -> Result<Option<Spliced>, Unbuilt> {
    if !matches!(
        track.edit_list,
        coreav_isobmff::EditList::Multiple | coreav_isobmff::EditList::Unsupported
    ) || movie.has_fragments()
        || movie.timescale == 0
        || track.kind != TrackKind::Video && track.edits.iter().any(|e| e.media_time < -1)
    {
        return Ok(None);
    }
    let mut budget = Budget::new(limits);
    let iter = match movie.packets(track.index, &mut *source, limits, &mut budget) {
        Ok(iter) => iter,
        Err(error) => {
            quiet(error).map_err(Unbuilt::Failed)?;
            return Ok(None);
        }
    };
    let mut samples = Vec::new();
    for p in iter {
        let p = match p {
            Ok(p) => p,
            Err(error) => {
                quiet(error).map_err(Unbuilt::Failed)?;
                return Ok(None);
            }
        };
        if samples.len() >= work.held {
            return Err(Unbuilt::Exhausted);
        }
        work.spend(1)?;
        samples.push(Held::of(&signed_offsets(track, p)));
    }
    if samples.is_empty() {
        return Ok(None);
    }
    let reach = Reach::of(&samples);
    let audio = track.kind == TrackKind::Audio;
    let ctts = track.ctts_version().is_some();
    let timescale = i64::from(track.timescale.max(1));
    let den = edit_timescale(movie);
    // Each entry's duration in media ticks, rounded to the nearest, halves
    // up; its start, the sum of those before it.
    let mut start: i64 = 0;
    let mut media_seen = false;
    let mut segments = Vec::new();
    let mut settled = true;
    // `C`: how far the first edit's anchor sample decodes before its start.
    let mut anchor: Option<i64> = None;
    for e in &track.edits {
        let ticks = (u128::from(e.segment_duration) * u128::from(track.timescale) + den / 2) / den;
        let Ok(duration) = i64::try_from(ticks) else {
            return Ok(None);
        };
        let entry_start = start;
        let Some(next) = start.checked_add(duration) else {
            return Ok(None);
        };
        start = next;
        // Empty edits before the first media edit only move the start; one
        // after a media edit presents the media from time -1.
        if e.media_time == -1 && !media_seen {
            continue;
        }
        let first_edit = !media_seen;
        media_seen = true;
        let m = e.media_time;
        let Some(end) = m.checked_add(duration) else {
            return Ok(None);
        };
        // `F`: the first sample in decode order composed at or after the
        // media time.
        let Some(f) = reach.first_from(&samples, m, work)? else {
            settled = false;
            continue;
        };
        // The sample whose decode time places the edit: for video, the first
        // one that the edit presents.
        let shown = if audio {
            Some(f)
        } else {
            reach.first_within(&samples, f, (m, end), work)?
        };
        settled &= shown.is_some();
        let Some(placed) = samples.get(shown.unwrap_or(f)).copied() else {
            return Ok(None);
        };
        let offset = if first_edit {
            let snap = if audio {
                m
            } else {
                reach.snap(&samples, f, m, work)?.unwrap_or(placed.cts)
            };
            anchor = placed.dts.checked_sub(snap);
            entry_start.checked_sub(snap)
        } else {
            entry_start
                .checked_add(anchor.unwrap_or(0))
                .and_then(|t| t.checked_sub(placed.dts))
        };
        let Some(offset) = offset else {
            return Ok(None);
        };
        // The preroll sample.
        let first = if audio {
            reach
                .first_past(&samples, m.saturating_sub(timescale), work)?
                .unwrap_or(0)
                .min(f)
        } else {
            let mut at = 0;
            for (i, p) in samples.iter().enumerate().take(f.saturating_add(1)).rev() {
                work.spend(1)?;
                if p.keyframe && p.cts <= m && p.dts <= m {
                    at = i;
                    break;
                }
            }
            at
        };
        let mut segment = Segment {
            first,
            last: samples.len().saturating_sub(1),
            offset,
            window: (m, end),
            overlap: audio && first_edit,
        };
        // To the first sync sample at or after the last presented one, for
        // video lasting to the end of the edit or past it, as in `edit_plan`;
        // or decoded no earlier than the last one composed by the media time
        // when the edit presents none; the second with composition offsets.
        let (from, lasts_to) = match (reach.last_shown(&samples, &segment, work)?, shown) {
            (Some(_), _) if track.kind == TrackKind::Video => (f, end),
            (Some((last, _)), _) => (last, i64::MIN),
            (None, Some(_)) => (f, i64::MIN),
            (None, None) => (reach.last_by(&samples, m, work)?.unwrap_or(f), i64::MIN),
        };
        let mut syncs = 0;
        for (i, p) in samples.iter().enumerate().skip(from) {
            work.spend(1)?;
            if p.keyframe && p.cts.saturating_add(i64::from(p.duration)) >= lasts_to {
                syncs += 1;
                if syncs >= if ctts { 2 } else { 1 } {
                    segment.last = i;
                    break;
                }
            }
        }
        // Each sample the edit lists is one more step.
        let listed = segment.last.saturating_sub(segment.first).saturating_add(1);
        work.spend(u64::try_from(listed).unwrap_or(u64::MAX))?;
        segments.push(segment);
    }
    Ok(Some(Spliced {
        samples,
        segments,
        settled,
    }))
}

/// Which samples of a track with a simple edit list `ffprobe` lists, and
/// how it times them (module documentation, "Edit lists").
#[derive(Clone, Copy, Debug, Default)]
struct EditPlan {
    /// The first sample listed, in decode order.
    start: u64,
    /// The last sample listed, when the listing ends before the track.
    stop: Option<u64>,
    /// How much earlier every time is than the exact mapping of the edit's
    /// media time puts it, in the track's ticks.
    shift: i64,
    /// The first packet's skip side data.
    skip: Option<i64>,
    /// Nothing is listed: no sample lasts past the media time.
    nothing: bool,
    /// For video, the media window `[start, end)` whose composition times
    /// are presented (`ffprobe` marks the rest discarded); `None` for
    /// audio, presented where its interval overlaps the window.
    window: Option<(i64, Option<i64>)>,
}

/// A track's [`EditPlan`], `None` without a simple edit list. Reads the
/// track's samples from the start until the first listed one is known,
/// and to the end when the edit ends before the media.
fn edit_plan<S: Source>(
    movie: &Movie,
    track: &Track,
    dts_shift: i64,
    gapless: Option<i64>,
    source: &mut S,
    limits: &Limits,
) -> Result<Option<EditPlan>, coreav_isobmff::Error> {
    let coreav_isobmff::EditList::Simple {
        media_time,
        segment,
        ..
    } = track.edit_list
    else {
        return Ok(None);
    };
    let m = media_time.max(0);
    let audio = track.kind == TrackKind::Audio;
    let timescale = i64::from(track.timescale.max(1));
    // Where the edit's window ends, in media ticks; `window_end` when that
    // is before the media ends.
    let edit_end = (segment > 0 && movie.timescale > 0)
        .then(|| {
            let den = edit_timescale(movie);
            let ticks = (u128::from(segment) * u128::from(track.timescale) + den / 2) / den;
            i64::try_from(ticks).ok().and_then(|t| m.checked_add(t))
        })
        .flatten();
    // (A text or data track's last sample can start at the end exactly.)
    let short = !matches!(track.kind, TrackKind::Video | TrackKind::Audio);
    let window_end = edit_end.filter(|end| {
        u64::try_from(*end)
            .is_ok_and(|e| e < track.sample_duration || (short && e == track.sample_duration))
    });
    let mut budget = Budget::new(limits);
    let iter = match movie.packets(track.index, &mut *source, limits, &mut budget) {
        Ok(iter) => iter,
        Err(error) => {
            quiet(error)?;
            return Ok(None);
        }
    };
    let ctts = track.ctts_version().is_some();
    let mut plan = EditPlan::default();
    // Video: the first sample that lasts past the media time, and the
    // smallest composition time at or after it (`snap`).
    let mut first: Option<u64> = None;
    let mut snap: Option<i64> = None;
    let mut start_cts: Option<i64> = None;
    // Fragments keep their decode times, and the listing its stored order.
    let whole = track.kind == TrackKind::Video && track.sample_count > 0;
    // Whether a sample was presented, and how many sync samples have come
    // since: in stored order, or, for video without fragments, lasting to the
    // end of the edit or past it. The first of them ends the listing, the
    // second with composition offsets.
    let mut shown = false;
    let mut syncs = 0;
    for p in iter {
        let p = match p {
            Ok(p) => signed_offsets(track, p),
            Err(error) => {
                quiet(error)?;
                return Ok(None);
            }
        };
        let n = p.sample;
        let end = p.cts.saturating_add(i64::from(p.duration));
        if audio {
            if start_cts.is_none() && audio_lists_from(&p, m, timescale) {
                plan.start = n;
                start_cts = Some(p.cts);
            }
        } else {
            // From the sync sample before the first one that lasts past the
            // media time, or, without fragments, from the last one that is
            // both decoded and shown by then.
            let before = if whole {
                p.cts <= m && p.dts <= m
            } else {
                first.is_none()
            };
            if p.keyframe && before {
                plan.start = n;
            }
            if first.is_none() && end > m {
                first = Some(n);
                start_cts = Some(p.cts);
            }
            if p.cts >= m {
                snap = Some(snap.map_or(p.cts, |s| s.min(p.cts)));
            }
        }
        let started = if audio {
            start_cts.is_some()
        } else {
            snap.is_some()
        };
        let Some(window_end) = window_end else {
            // No end to find: done once no later sample can start earlier
            // than the snap.
            if started && (audio || snap.is_some_and(|s| p.dts.saturating_sub(dts_shift) > s)) {
                break;
            }
            continue;
        };
        let presented = if audio {
            end > m && p.cts < window_end
        } else {
            p.cts >= m && p.cts < window_end
        };
        if presented {
            shown = true;
            if !whole {
                syncs = 0;
                plan.stop = None;
            }
        }
        let follows = if whole { end >= window_end } else { shown };
        if p.keyframe && follows && plan.stop.is_none() {
            syncs += 1;
            if syncs == if ctts { 2 } else { 1 } {
                plan.stop = Some(n);
            }
        }
        if p.dts.saturating_sub(dts_shift) >= window_end && plan.stop.is_some() {
            break;
        }
    }
    if audio {
        let Some(c) = start_cts else {
            return Ok(None);
        };
        plan.skip = (m > c).then(|| gapless.unwrap_or_else(|| decoded_samples(track, m - c)));
    } else {
        // Without a composition time at or after the media time, the
        // sample lasting past it starts the presentation.
        match snap.or(start_cts) {
            // Fragments keep their decode times: no snap, no discards.
            Some(_) if track.sample_count == 0 => {}
            Some(snap) => {
                plan.shift = snap - m;
                plan.window = Some((m, edit_end));
            }
            None => plan.nothing = true,
        }
    }
    Ok(Some(plan))
}

/// Whether an audio track presented from media time `m` is listed from
/// sample `p` on, when no earlier sample is: `p` lasts past one second
/// before `m`, or starts at or after it.
fn audio_lists_from(p: &coreav_isobmff::Packet, m: i64, timescale: i64) -> bool {
    p.cts.saturating_add(i64::from(p.duration)) > m.saturating_sub(timescale) || p.cts >= m
}

/// The samples the decoder skips at the start of an audio track with an
/// edit list, by its first media edit: from the first sample listed
/// ([`audio_lists_from`]) to the edit's media time, or the iTunes gapless
/// delay when the file has one, as the first packet's Skip Samples side data
/// counts them. `None` where no sample is known to be listed. Only a list of
/// one edit at normal speed, whose packets are read anyway, can fail.
fn edit_skip<S: Source>(
    movie: &Movie,
    track: &Track,
    head: &Head,
    gapless: Option<i64>,
    source: &mut S,
    limits: &Limits,
) -> Result<Option<i64>, coreav_isobmff::Error> {
    let simple = matches!(track.edit_list, coreav_isobmff::EditList::Simple { .. });
    if !simple && movie.has_fragments() {
        return Ok(None);
    }
    let Some((media_time, _)) = media_edits(track).next() else {
        return Ok(Some(0));
    };
    let m = media_time.max(0);
    let timescale = i64::from(track.timescale.max(1));
    let grouped = group_samples(track, head.steps.first().copied()).unwrap_or(1);
    let mut listed = || {
        let mut budget = Budget::new(limits);
        let mut iter = movie.packets(track.index, &mut *source, limits, &mut budget)?;
        while let Some(run) = iter.next_run(grouped) {
            let packet = signed_offsets(track, pcm_packet(&run?, 0, 0));
            if audio_lists_from(&packet, m, timescale) {
                return Ok(Some(packet.cts));
            }
        }
        Ok(None)
    };
    let first = match listed() {
        Err(error) if simple => {
            quiet(error)?;
            None
        }
        listed => listed.ok().flatten(),
    };
    Ok(first.map(|cts| {
        if m > cts {
            gapless.unwrap_or_else(|| decoded_samples(track, m - cts))
        } else {
            0
        }
    }))
}

/// `ticks` of an audio track as the samples its decoder outputs in them, at
/// its configuration's rate, else its sample entry's (Skip Samples side data
/// and `initial_padding` count those), rounded to the nearest.
fn decoded_samples(track: &Track, ticks: i64) -> i64 {
    let rate = track
        .description
        .configured_sample_rate
        .or(track.description.sample_rate)
        .map(i128::from)
        .filter(|r| *r > 0);
    let timescale = i128::from(track.timescale);
    match rate {
        Some(rate) if timescale > 0 && rate != timescale => {
            i64::try_from((2 * i128::from(ticks) * rate + timescale).div_euclid(2 * timescale))
                .unwrap_or(ticks)
        }
        _ => ticks,
    }
}

/// How `ffprobe` times one track's packets (module documentation, "Packet
/// durations").
#[derive(Clone, Copy, Debug)]
struct Plan {
    /// A video or audio track with composition offsets (`ctts`): no packet keeps its
    /// sample's duration.
    ctts: bool,
    /// The duration a packet gets when it keeps no sample duration.
    fill: Fill,
    /// How many packets of the track's fragments come before `fill` is
    /// known: those have no duration.
    lead: u64,
    /// Their duration: none, or one tick in a time base coarser than
    /// 1/1,000 s.
    lead_fill: Option<i64>,
    /// The stream's duration in its ticks, as `ffprobe` counts it: the last
    /// packet of the sample tables lasts from its presentation time until
    /// then.
    end: Option<i64>,
    /// Whether the first sample description is encrypted (`encv`, `enca`):
    /// the packets of its samples carry encryption side data.
    encrypted: bool,
    /// AC-3, E-AC-3 and MPEG audio: every packet lasts one frame of
    /// `fill`, the last one too (found black box: a last sample of 384
    /// ticks, or one that ends past the edit, is listed at 1,536).
    framed: bool,
    /// An audio track's end of presentation, for the padding its last
    /// packet decodes past it.
    tail: Option<Tail>,
}

/// Where an audio track's presentation ends inside its last packet. The
/// edit list (ISO/IEC 14496-12 8.6.6), else the media's duration, ends the
/// presentation; what the last packet covers past that end is discarded,
/// as `ffprobe` lists it in the packet's Skip Samples side data
/// (`discard_padding`), counted in samples at the decoder's output rate.
#[derive(Clone, Copy, Debug)]
struct Tail {
    /// The end, in media ticks: the edit's end, or the end of the samples
    /// when that is earlier; without an edit list the end the iTunes
    /// gapless item gives, else the shorter of the media header's duration
    /// and the samples'. `None` with several edits, whose listing
    /// trims the last packet to the part presented.
    end: Option<i64>,
    /// The samples one packet decodes to, for a codec of fixed-size frames
    /// ([`decoded_frame`]).
    frame: Option<i64>,
    /// The decoder's output rate, which the padding is counted in.
    rate: i64,
    /// The track's ticks a second.
    timescale: i64,
}

impl Tail {
    /// The samples `p` covers past the end, when it starts before it: a
    /// packet covers its decoded frame, or its sample's duration when that
    /// is longer.
    fn padding(&self, p: &coreav_isobmff::Packet) -> Option<i64> {
        let end = self.end?;
        if p.cts >= end {
            return None;
        }
        let covered = self
            .samples(i64::from(p.duration))?
            .max(self.frame.unwrap_or(0));
        Some(covered.checked_sub(self.samples(end.checked_sub(p.cts)?)?)?).filter(|n| *n > 0)
    }

    /// The samples a packet trimmed to `kept` ticks decodes past them.
    fn trimmed(&self, kept: i64) -> Option<i64> {
        Some(self.frame?.checked_sub(self.samples(kept)?)?).filter(|n| *n > 0)
    }

    /// `ticks` in samples, rounded to the nearest.
    fn samples(&self, ticks: i64) -> Option<i64> {
        let n = i128::from(ticks).checked_mul(i128::from(self.rate))?;
        i64::try_from(
            (2 * n + i128::from(self.timescale)).div_euclid(2 * i128::from(self.timescale)),
        )
        .ok()
    }
}

/// The samples one frame of an audio codec of fixed-size frames decodes
/// to, from its configuration or its first frame's header, never from its
/// timing: AAC's from its `AudioSpecificConfig` (ISO/IEC 14496-3 4.5.1.1,
/// 4.6.18.2.2); 384 for MPEG audio layer I, 1,152 for layer II and for
/// layer III at 32 kHz or more, 576 below (ISO/IEC 11172-3 2.4.2.1, ISO/IEC
/// 13818-3 2.4.2.1); 1,536 for AC-3 and 256 a block for E-AC-3 (ETSI TS
/// 102 366 4.1, E.1.3.1.4). `None` without that evidence, and for other
/// codecs.
fn decoded_frame(track: &Track, header: &[u8]) -> Option<i64> {
    let rate = track
        .description
        .configured_sample_rate
        .or(track.description.sample_rate);
    match codec_name_of(track).as_deref()? {
        "aac" => track.description.aac_frame_length.map(i64::from),
        "mp1" => Some(384),
        "mp2" => Some(1152),
        "mp3" => rate.map(|r| if r >= 32_000 { 1152 } else { 576 }),
        "ac3" => Some(1536),
        "eac3" => eac3_header(header).map(|(_, _, blocks)| blocks * 256),
        _ => None,
    }
}

/// An audio track's [`Tail`], when its presentation ends inside its sample
/// tables: without an edit list, or with media edits of known durations.
fn tail(
    movie: &Movie,
    track: &Track,
    rate: Option<i64>,
    frame: Option<i64>,
    gapless: Option<coreav_isobmff::ItunesGapless>,
) -> Option<Tail> {
    if track.kind != TrackKind::Audio || movie.has_fragments() {
        return None;
    }
    let rate = rate.filter(|r| *r > 0)?;
    let timescale = i64::from(track.timescale).max(1);
    let media = i64::try_from(track.sample_duration)
        .ok()
        .filter(|d| *d > 0)?;
    let end = match track.edit_list {
        coreav_isobmff::EditList::None => {
            let header = i64::try_from(track.mdhd_duration)
                .ok()
                .filter(|d| *d > 0)
                .map_or(media, |h| h.min(media));
            let itunes = gapless.filter(|g| g.original_samples > 0).and_then(|g| {
                let samples =
                    u128::from(g.encoder_delay).checked_add(u128::from(g.original_samples))?;
                let ticks = samples.checked_mul(u128::try_from(timescale).ok()?)?;
                let rate = u128::try_from(rate).ok()?;
                i64::try_from((ticks + rate / 2) / rate).ok()
            });
            Some(itunes.map_or(header, |e| e.min(media)))
        }
        coreav_isobmff::EditList::Simple {
            media_time,
            segment,
            ..
        } if segment > 0 && movie.timescale > 0 => {
            let den = edit_timescale(movie);
            let ticks = (u128::from(segment) * u128::from(track.timescale) + den / 2) / den;
            Some(
                media_time
                    .max(0)
                    .checked_add(i64::try_from(ticks).ok()?)?
                    .min(media),
            )
        }
        coreav_isobmff::EditList::Multiple | coreav_isobmff::EditList::Unsupported => None,
        _ => return None,
    };
    Some(Tail {
        end,
        frame,
        rate,
        timescale,
    })
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            ctts: false,
            fill: Fill::Stored,
            lead: 0,
            lead_fill: None,
            end: None,
            encrypted: false,
            framed: false,
            tail: None,
        }
    }
}

/// The duration of a packet `ffprobe` gives no sample duration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fill {
    /// One frame, in the track's ticks; `None` when the rate is unusable.
    Frame(Option<i64>),
    /// The sample's own (audio: one frame of the codec, which the samples
    /// hold).
    Stored,
    /// None.
    Na,
}

/// Where a video track's frame rate comes from.
enum Rate {
    /// H.264 parameter sets state it: known from the first packet.
    Stated(Option<i64>),
    /// Guessed from the timestamps (`r_frame_rate`); until then, in
    /// fragments, the rate H.265 parameter sets state, if any.
    Guessed {
        /// The guessed rate's frame.
        rate: Option<i64>,
        /// The stated rate's frame.
        stated: Option<i64>,
    },
}

/// The frame duration `ffprobe` gives a video packet whose duration it does
/// not take from the sample tables, in the track's ticks, rounded down:
/// from the frame rate H.264 parameter sets state (ITU-T H.264 E.2.1)
/// when they state one, none when that rate is 1,000 frames a second or
/// more; else from the guessed base rate (`r_frame_rate`), which an H.265
/// rate (H.265 E.3.1) only stands in for until it is guessed.
fn frame_rate(track: &Track, guessed: Option<(u64, u64)>) -> Rate {
    // From the configuration record, whatever the sample entry (an
    // encrypted `encv` one holds the original's).
    let config = track.description.codec_config.as_ref();
    let record = |kind: &[u8; 4]| config.filter(|c| c.kind.0 == *kind);
    let stated = record(b"avcC")
        .and_then(|c| video::avc(&c.data, false))
        .and_then(|i| i.frame_rate);
    let hevc = record(b"hvcC")
        .and_then(|c| video::hevc(&c.data, false))
        .and_then(|i| i.frame_rate);
    let ticks = |num: u64, den: u64| -> Option<i64> {
        let t = u128::from(track.timescale).checked_mul(u128::from(den))? / u128::from(num.max(1));
        i64::try_from(t).ok().filter(|t| *t > 0)
    };
    if let Some((num, den)) = stated {
        // At 1,000 frames a second or more, the rate is not used.
        if u128::from(num) >= u128::from(den).saturating_mul(1000) {
            return Rate::Stated(None);
        }
        return Rate::Stated(ticks(num, den));
    }
    Rate::Guessed {
        rate: guessed.and_then(|(num, den)| ticks(num, den)),
        stated: hevc.and_then(|(num, den)| ticks(num, den)),
    }
}

/// A track's duration as `ffprobe` reports it (KD-EDIT-DURATION): the
/// smallest of the media header's duration, the sum of the sample
/// durations, and the edits' durations added up in the track's ticks.
fn listed_duration(movie: &Movie, track: &Track) -> Option<i64> {
    let mut best: Option<u64> = None;
    let mut take = |v: u64| {
        if v > 0 {
            best = Some(best.map_or(v, |b| b.min(v)));
        }
    };
    take(track.mdhd_duration);
    take(track.sample_duration);
    if !track.edits.is_empty() && movie.timescale > 0 {
        let den = edit_timescale(movie);
        let sum: u128 = track
            .edits
            .iter()
            .map(|e| (u128::from(e.segment_duration) * u128::from(track.timescale) + den / 2) / den)
            .sum();
        take(u64::try_from(sum).unwrap_or(u64::MAX));
    }
    let own = best.and_then(|b| i64::try_from(b).ok());
    // A data or text stream (not a timecode) without an edit list lasts at
    // least as long as the longest audio or video stream, else the movie.
    if matches!(track.kind, TrackKind::Data | TrackKind::Subtitle) && track.edits.is_empty() {
        let longest = movie
            .tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Audio | TrackKind::Video))
            .filter_map(|t| {
                let d = u128::try_from(listed_duration(movie, t)?).ok()?;
                Some((d, u128::from(t.timescale.max(1))))
            })
            .max_by(|(a, ta), (b, tb)| (a * tb).cmp(&(b * ta)))
            .or_else(|| {
                (movie.timescale > 0)
                    .then(|| (u128::from(movie.mvhd_duration), u128::from(movie.timescale)))
            });
        let whole = longest.and_then(|(d, den)| {
            let ticks = d.checked_mul(u128::from(track.timescale))?;
            i64::try_from((ticks + den / 2) / den)
                .ok()
                .filter(|d| *d > 0)
        });
        return own.max(whole);
    }
    own
}

fn plan(
    movie: &Movie,
    track: &Track,
    listed: Listed,
    step: Option<i64>,
    median_step: Option<i64>,
    frame: Option<i64>,
    gapless: Option<coreav_isobmff::ItunesGapless>,
) -> Plan {
    let audio_frame = median_step.map(|s| audio_frame(track, s));
    let protected = matches!(&track.description.fourcc.0, b"encv" | b"enca");
    // With one sample description, every sample uses it.
    let encrypted = protected && track.descriptions == 1;
    let coarse = track.timescale < 1000;
    let (fill, lead, stated) = match track.kind {
        TrackKind::Video => match frame_rate(track, listed.rate) {
            // In a time base coarser than 1/1,000 s, one tick.
            Rate::Stated(d) => (Fill::Frame(if coarse { Some(1) } else { d }), 0, None),
            // The rate is guessed from the first 20 frames' timestamps (40
            // in a time base coarser than 1/2,000 s), read before the first
            // is listed.
            Rate::Guessed { rate: d, stated } => {
                // Samples that all last one step: the rate is one frame a
                // step, whatever the guess.
                let samples = u64::from(track.sample_count).saturating_add(track.fragment_samples);
                let constant = step
                    .and_then(|s| u64::try_from(s).ok())
                    .filter(|s| *s > 0 && s.checked_mul(samples) == Some(track.sample_duration));
                let d = constant.and_then(|s| i64::try_from(s).ok()).or(d);
                let lead = if track.timescale < 2000 { 41 } else { 21 };
                (Fill::Frame(d), lead, stated)
            }
        },
        // Never known for an encrypted track, or a codec `ffprobe` cannot
        // decode.
        TrackKind::Audio
            if encrypted
                || codec_name(movie, track).is_none()
                || matches!(&track.description.fourcc.0, b"ac-4" | b"mha1" | b"mhm1") =>
        {
            (Fill::Na, 0, None)
        }
        // AAC's frame size is known once the first packet is decoded.
        TrackKind::Audio => {
            let aac = track.description.codec == Codec::Aac
                || matches!(&track.description.fourcc.0, b"mp4a" | b"enca");
            (
                Fill::Frame(audio_frame.filter(|s| *s > 0)),
                u64::from(aac),
                None,
            )
        }
        // WebVTT in ISO files is a data stream to `ffprobe`. In a movie
        // with fragments, no subtitle packet has a duration
        // (`fragmented_text.mp4`).
        TrackKind::Subtitle
            if codec_name(movie, track).is_some()
                && track.description.fourcc.0 != *b"wvtt"
                && !movie.has_fragments() =>
        {
            (Fill::Stored, 0, None)
        }
        TrackKind::Subtitle => (Fill::Na, 0, None),
        TrackKind::Data | TrackKind::Timecode => (Fill::Na, 0, None),
    };
    Plan {
        ctts: matches!(track.kind, TrackKind::Video | TrackKind::Audio)
            && track.ctts_version().is_some(),
        fill,
        lead,
        lead_fill: if coarse && track.kind == TrackKind::Video {
            Some(1)
        } else {
            stated
        },
        end: listed_duration(movie, track).or(listed.duration),
        encrypted: protected,
        framed: track.kind == TrackKind::Audio
            && (matches!(&track.description.fourcc.0, b"ac-3" | b"ec-3")
                || matches!(codec_name_of(track).as_deref(), Some("mp1" | "mp2" | "mp3"))),
        tail: if grouping(movie, track, step).is_some() {
            None
        } else {
            tail(movie, track, listed.sample_rate, frame, gapless)
        },
    }
}

/// A decode step of `step` ticks as `ffprobe` times an audio frame: the
/// whole audio samples it holds at the configured sample rate, back in the
/// track's ticks, rounded down.
fn audio_frame(track: &Track, step: i64) -> i64 {
    let rate = track
        .description
        .configured_sample_rate
        .or(track.description.sample_rate)
        .map(i128::from)
        .filter(|r| *r > 0);
    let ts = i128::from(track.timescale);
    match rate {
        Some(rate) if ts > 0 && rate != ts => {
            let samples = (i128::from(step) * rate + ts / 2) / ts;
            i64::try_from(samples * ts / rate).unwrap_or(step)
        }
        _ => step,
    }
}

/// The last packet of a track's sample tables keeps its sample's duration
/// (ISO/IEC 14496-12 8.6.1.2), as every other does; an audio track's also
/// carries the padding it decodes past the end of the presentation
/// ([`Tail`]). A sample of no duration, or the last one a listing of several
/// edits presents past as many packets as the tables have samples
/// ([`Spliced::lasting`]), lasts until the stream's end; one that starts at
/// or after it gets no sample duration (raw audio grouped into packets keeps
/// its group's).
fn trim_last(queue: &mut Queue, plan: Plan, tables: u64, raw: bool, spliced: bool) {
    let Some((p, d, _, discard)) = queue.back_mut() else {
        return;
    };
    if p.sample >= tables {
        return;
    }
    if let Some(tail) = plan.tail {
        *discard = tail.padding(p);
    }
    if plan.ctts {
        return;
    }
    let pts = p.pts.and_then(|r| i64::try_from(r.round()).ok());
    let left = plan
        .end
        .zip(pts)
        .map(|(end, t)| end.saturating_sub(t))
        .filter(|left| *left > 0);
    let cut = spliced && p.presented;
    if let (true, Some(left), Some(tail)) = (cut, left, plan.tail) {
        *discard = tail.trimmed(left);
    }
    if d.is_some() {
        return;
    }
    if !cut {
        if let (true, Fill::Frame(Some(frame))) = (plan.framed, plan.fill) {
            *d = Some(Some(frame));
            return;
        }
        if p.duration > 0 {
            *d = Some(Some(i64::from(p.duration)));
            return;
        }
    }
    if let (Some(left), Some(tail)) = (left, plan.tail) {
        *discard = tail.trimmed(left);
    }
    *d = Some(match (left, plan.fill) {
        (Some(left), _) => Some(left),
        (None, Fill::Frame(frame)) if !raw => frame,
        (None, _) => Some(i64::from(p.duration)),
    });
}

/// What [`packets`] lists from.
pub struct IsoProbedPackets {
    /// The movie.
    pub movie: Movie,
    /// See [`IsoProbed::priming`].
    pub priming: Vec<i64>,
    /// See [`IsoProbed::ends`].
    pub ends: Vec<Listed>,
    /// See [`IsoProbed::shifts`].
    pub shifts: Result<Vec<i64>, coreav_isobmff::Error>,
    /// See [`IsoProbed::steps`].
    pub steps: Vec<Option<i64>>,
    /// See [`IsoProbed::covers`].
    pub covers: Vec<(usize, Option<u64>, u64)>,
    /// See [`IsoProbed::pictures`].
    pub pictures: Vec<usize>,
    /// The limits the probe ran under, which the listing keeps.
    pub limits: Limits,
}

/// A track's next packets, each with the duration it is listed with when
/// that is not its sample's, and the sample description of a fragment's.
type Queue = VecDeque<(
    coreav_isobmff::Packet,
    Option<Option<i64>>,
    Option<u32>,
    Option<i64>,
)>;

struct IsoPackets<S> {
    source: RefCell<S>,
    movie: Movie,
    /// Per track, the samples the first packet skips.
    priming: Vec<i64>,
    /// Complete preflight data, or the error returned before the first packet.
    prepared: Result<Prepared, coreav_isobmff::Error>,
    /// Per track, the decode step of its first samples.
    steps: Vec<Option<i64>>,
    /// The cover pictures' packets.
    covers: Vec<(usize, Option<u64>, u64)>,
    /// See [`IsoProbed::pictures`].
    pictures: Vec<usize>,
    limits: Limits,
}

/// One source shared by the iterators of every track, which are advanced
/// one at a time.
struct Shared<'c, S>(&'c RefCell<S>);

impl<S: Source> Source for Shared<'_, S> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        self.0
            .try_borrow_mut()
            .map_err(|_| coreav_isobmff::Error::Io(std::io::ErrorKind::WouldBlock))?
            .len()
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
        self.0
            .try_borrow_mut()
            .map_err(|_| coreav_isobmff::Error::Io(std::io::ErrorKind::WouldBlock))?
            .read_exact_at(offset, buf)
    }
}

impl<S: Source> PacketSource for IsoPackets<S> {
    fn visit(
        &mut self,
        payloads: &[bool],
        f: &mut dyn FnMut(Packet) -> Result<bool, Failure>,
    ) -> Result<(), Failure> {
        // A chapter picture track's first sample comes first, as it is
        // stored, then a cover picture's packet, untimed.
        let limits = self.limits;
        let prepared = self
            .prepared
            .as_ref()
            .map_err(|error| Failure::library(error.clone()))?;
        for &index in &self.pictures {
            let Some(track) = self.movie.tracks.get(index) else {
                continue;
            };
            let mut budget = Budget::new(&limits);
            let first = self
                .movie
                .packets(index, Shared(&self.source), &limits, &mut budget)
                .ok()
                .and_then(|mut samples| samples.next())
                .and_then(Result::ok);
            let Some(p) = first else {
                continue;
            };
            let packet = Packet {
                stream: track.stream_index,
                pts: Some(p.cts),
                dts: Some(p.dts),
                duration: Some(i64::from(p.duration)),
                size: u64::from(p.size),
                pos: Some(p.offset),
                keyframe: true,
                data: if payloads.get(track.stream_index).copied().unwrap_or(false) {
                    super::frames::read(&mut Shared(&self.source), p.offset, u64::from(p.size))?
                } else {
                    Vec::new()
                },
                ..Packet::default()
            };
            if !f(packet)? {
                return Ok(());
            }
        }
        for &(stream, pos, size) in &self.covers {
            let packet = Packet {
                stream,
                size,
                pos,
                keyframe: true,
                ..Packet::default()
            };
            if !f(packet)? {
                return Ok(());
            }
        }
        let movie = &self.movie;
        let tracks = movie.tracks.len();
        let mut budgets: Vec<Budget> = movie.tracks.iter().map(|_| Budget::new(&limits)).collect();
        let mut iters = Vec::with_capacity(tracks);
        for (track, budget) in movie.tracks.iter().zip(budgets.iter_mut()) {
            // From the first sample `ffprobe` lists.
            let start = prepared
                .edits
                .get(track.index)
                .copied()
                .flatten()
                .map_or(0, |e| e.start);
            let iter = movie
                .packets_from(track.index, start, Shared(&self.source), &limits, budget)
                .map_err(Failure::library)?;
            iters.push(iter);
        }
        // The tracks whose samples are grouped into packets, and how their
        // times move from media to presentation.
        let grouped: Vec<Option<Group>> = movie
            .tracks
            .iter()
            .zip(&self.steps)
            .map(|(t, step)| grouping(movie, t, *step))
            .collect();
        // Each track's next packets, a few ahead, so that the one shown
        // last is known when the track ends, and each packet's duration
        // when it is trimmed to the end of the presentation.
        let mut queues: Vec<Queue> = (0..tracks).map(|_| VecDeque::new()).collect();
        // A chapter track is read for the chapters, not listed; nor is a
        // track whose samples all last 0 ticks.
        let mut done: Vec<bool> = movie
            .tracks
            .iter()
            .map(|t| {
                chapter_data(movie, t)
                    || (t.sample_count > 0 && t.sample_duration == 0 && !movie.has_fragments())
                    || prepared
                        .edits
                        .get(t.index)
                        .copied()
                        .flatten()
                        .is_some_and(|e| e.nothing)
            })
            .collect();
        let pts_of = |p: &coreav_isobmff::Packet| p.pts.and_then(|r| i64::try_from(r.round()).ok());
        // Per track, where the chunk of the last compressed frames starts.
        let mut chunks: Vec<(u64, u64)> = vec![(0, u64::MAX); tracks];
        // Per track with several edits, the segment and sample listed next,
        // and how many packets came before.
        let mut cursors: Vec<(usize, usize, usize)> = vec![(0, 0, 0); tracks];
        let refill = |i: usize,
                      queues: &mut Vec<Queue>,
                      done: &mut Vec<bool>,
                      iters: &mut Vec<coreav_isobmff::Packets<'_, Shared<'_, S>>>,
                      chunks: &mut Vec<(u64, u64)>,
                      cursors: &mut Vec<(usize, usize, usize)>|
         -> Result<(), Failure> {
            let (Some(queue), Some(finished), Some(iter), Some(chunk)) = (
                queues.get_mut(i),
                done.get_mut(i),
                iters.get_mut(i),
                chunks.get_mut(i),
            ) else {
                return Ok(());
            };
            while !*finished && queue.len() < LOOKAHEAD {
                // Several edits: each media edit's samples in turn.
                if let Some(spliced) = prepared.spliced.get(i).and_then(Option::as_ref) {
                    let Some(cursor) = cursors.get_mut(i) else {
                        return Ok(());
                    };
                    let plan = prepared.plans.get(i).copied().unwrap_or_default();
                    let next = loop {
                        let Some(segment) = spliced.segments.get(cursor.0) else {
                            break None;
                        };
                        let at = cursor.1.max(segment.first);
                        if at > segment.last {
                            *cursor = (cursor.0.saturating_add(1), 0, cursor.2);
                            continue;
                        }
                        cursor.1 = at.saturating_add(1);
                        let Some(p) = spliced.samples.get(at).map(|h| h.packet(segment)) else {
                            break None;
                        };
                        let listed = cursor.2;
                        cursor.2 = listed.saturating_add(1);
                        break Some((p, spliced.lasting(listed, plan), None, None));
                    };
                    match next {
                        Some(p) => queue.push_back(p),
                        None => {
                            *finished = true;
                            let tables =
                                movie.tracks.get(i).map_or(0, |t| u64::from(t.sample_count));
                            trim_last(queue, plan, tables, false, true);
                        }
                    }
                    continue;
                }
                let next = match grouped.get(i).copied().flatten() {
                    // Constant-size audio samples of one chunk make one
                    // packet of up to GROUP_TICKS, as `ffprobe` lists them.
                    Some(group) => match iter.next_run(group.samples) {
                        Some(Ok(run)) => {
                            let mut p = pcm_packet(&run, group.pts, group.dts);
                            if let Some(frame) = group.frame {
                                if let Some((offset, size)) = frame_packet(&run, frame, chunk) {
                                    p.offset = offset;
                                    p.size = size;
                                }
                            }
                            Some(p)
                        }
                        Some(Err(e)) => return Err(Failure::library(e)),
                        None => None,
                    },
                    None => iter.next().transpose().map_err(Failure::library)?,
                };
                let description = iter.fragment_description();
                let next = match (next, movie.tracks.get(i)) {
                    (Some(p), Some(track)) => Some(signed_offsets(track, p)),
                    (next, _) => next,
                };
                // A simple edit list's listing: up to its last sample, every
                // time moved by the snap of its media time.
                let edit = prepared.edits.get(i).copied().flatten();
                let next = next
                    .filter(|p| {
                        edit.and_then(|e| e.stop)
                            .is_none_or(|stop| p.sample <= stop)
                    })
                    .map(|mut p| {
                        if let Some(shift) = edit.map(|e| e.shift).filter(|s| *s != 0) {
                            let by = coreav_isobmff::Rational::from_int(-i128::from(shift));
                            p.pts = p.pts.and_then(|t| t.checked_add(by));
                            p.presentation_dts = p.presentation_dts.and_then(|t| t.checked_add(by));
                        }
                        // Video is presented where its composition time is
                        // in the window.
                        if let Some((start, end)) = edit.and_then(|e| e.window) {
                            p.presented = p.cts >= start && end.is_none_or(|end| p.cts < end);
                        }
                        p
                    });
                match next {
                    Some(p) => queue.push_back((p, None, description, None)),
                    None => {
                        *finished = true;
                        let plan = prepared.plans.get(i).copied().unwrap_or_default();
                        let tables = movie.tracks.get(i).map_or(0, |t| u64::from(t.sample_count));
                        let raw = grouped.get(i).copied().flatten().is_some();
                        trim_last(queue, plan, tables, raw, false);
                    }
                }
            }
            Ok(())
        };
        for i in 0..tracks {
            refill(
                i,
                &mut queues,
                &mut done,
                &mut iters,
                &mut chunks,
                &mut cursors,
            )?;
        }
        // How each track's keyframes are told (tools/oracle/SPEC.md,
        // "Keyframes"): H.264 and AV1 from the coded data, as `ffprobe`
        // flags them; other codecs from the sync sample table.
        let access: Vec<_> = movie
            .tracks
            .iter()
            .map(|t| movie.access_format(t.index))
            .collect();
        let single_reference: Vec<bool> = movie
            .tracks
            .iter()
            .map(|t| movie.max_num_ref_frames(t.index).is_some_and(|r| r <= 1))
            .collect();
        let mut av1_reduced: Vec<Option<bool>> = movie
            .tracks
            .iter()
            .map(|t| {
                t.description
                    .codec_config
                    .as_ref()
                    .filter(|c| c.kind.0 == *b"av1C")
                    .and_then(|c| coreav_isobmff::access::av1_config_reduced(&c.data))
            })
            .collect();
        let mut first = vec![true; tracks];
        let mut listed_count = vec![0u64; tracks];
        // Video packets listed so far, and whether there is a video track:
        // an AAC track's first packet has no duration when no video comes
        // first, or 21 video packets or more do, or when it is a movie box
        // sample of a movie with fragments (measured, not explained).
        let mut video_listed: u64 = 0;
        let has_video = movie.tracks.iter().any(|t| t.kind == TrackKind::Video);
        // An AC-3 or E-AC-3 packet is listed when its track's next one is
        // read, or at the end, as `ffprobe` lists them (found black box).
        let mut held: Vec<Option<Packet>> = vec![None; tracks];
        loop {
            // The packet stored first, unless one of another track is due
            // more than a second earlier, as `ffprobe` interleaves a file
            // whose tracks are stored apart: each track's next packet in turn
            // against the best so far.
            let next = queues
                .iter()
                .enumerate()
                .filter_map(|(i, q)| {
                    let (p, ..) = q.front()?;
                    let shift = prepared.shifts.get(i).copied().unwrap_or(0);
                    Some((i, *p, listed_micros(movie.tracks.get(i), p, shift)))
                })
                .reduce(|a, b| {
                    if listed_first((b.2, b.1.offset), (a.2, a.1.offset)) {
                        b
                    } else {
                        a
                    }
                })
                .map(|(i, ..)| i);
            let Some(i) = next else {
                for packet in held.into_iter().flatten() {
                    if !f(packet)? {
                        break;
                    }
                }
                return Ok(());
            };
            let Some((p, trimmed, description, discard)) =
                queues.get_mut(i).and_then(VecDeque::pop_front)
            else {
                return Ok(());
            };
            refill(
                i,
                &mut queues,
                &mut done,
                &mut iters,
                &mut chunks,
                &mut cursors,
            )?;
            let Some(track) = movie.tracks.get(i) else {
                return Ok(());
            };
            // A data track's samples are all key, and an empty sync sample
            // table is no table.
            let mut keyframe = p.keyframe
                || matches!(track.kind, TrackKind::Data | TrackKind::Timecode)
                || (track.sync_entries() == Some(0) && p.sample < u64::from(track.sample_count));
            if let Some(iter) = iters.get_mut(i) {
                if track.description.codec == Codec::Av1 {
                    if let Some(reduced) = av1_reduced.get_mut(i) {
                        if let Ok(Some(start)) = iter.av1_frame_start_at(p.offset, p.size, reduced)
                        {
                            if let Some(key) = start.key_frame {
                                keyframe = key;
                            }
                        }
                    }
                }
                if let Some(Some(format)) = access.get(i) {
                    if let Ok(Some(frame)) = iter.frame_access(*format, &p) {
                        keyframe = frame.idr
                            || frame.recovery_frames.is_some()
                            || (frame.intra && single_reference.get(i).copied().unwrap_or(false));
                    }
                }
            }
            let pts = pts_of(&p);
            let plan = prepared.plans.get(i).copied().unwrap_or_default();
            let listed = listed_count.get(i).copied().unwrap_or(0);
            if let Some(n) = listed_count.get_mut(i) {
                *n = n.saturating_add(1);
            }
            let stored = Some(i64::from(p.duration));
            // In a movie with fragments, the movie box's samples are timed as
            // the fragments' are.
            let fragment = p.sample >= u64::from(track.sample_count) || movie.has_fragments();
            let fill = match plan.fill {
                Fill::Frame(frame) => frame,
                Fill::Stored => stored,
                Fill::Na => None,
            };
            let audio = track.kind == TrackKind::Audio;
            let leading = listed < plan.lead
                && if audio {
                    !has_video
                        || video_listed >= 21
                        || (movie.has_fragments() && p.sample < u64::from(track.sample_count))
                } else {
                    fragment
                };
            if track.kind == TrackKind::Video {
                video_listed = video_listed.saturating_add(1);
            }
            let duration = if fragment || plan.ctts {
                if p.duration > 0 {
                    stored
                } else if leading {
                    plan.lead_fill
                } else {
                    fill
                }
            } else {
                match trimmed {
                    Some(trimmed) => trimmed,
                    None if p.duration == 0 => fill,
                    None => stored,
                }
            };
            let mut side_data = Vec::new();
            // A sample of the first, encrypted, sample description.
            if plan.encrypted && description.unwrap_or(1) == 1 {
                side_data.push(SideData {
                    typ: "encryption_info",
                    entries: vec![("side_data_type", s("Encryption info"))],
                });
            }
            // Audio presented from inside its first packet: the samples
            // before the start are skipped, as `ffprobe` marks the packet
            // (not Vorbis's, found black box).
            if first.get(i).copied().unwrap_or(false)
                && track.kind == TrackKind::Audio
                && codec_name_of(track).as_deref() != Some("vorbis")
            {
                let skip = match prepared.edits.get(i).copied().flatten() {
                    Some(edit) => edit.skip,
                    None => self.priming.get(i).copied(),
                };
                if let Some(skip) = skip.filter(|p| *p > 0) {
                    side_data.push(SideData {
                        typ: "skip_samples",
                        entries: vec![
                            ("side_data_type", s("Skip Samples")),
                            ("skip_samples", Value::Int(skip)),
                            ("discard_padding", Value::Int(0)),
                            ("skip_reason", Value::Int(0)),
                            ("discard_reason", Value::Int(0)),
                        ],
                    });
                }
            }
            if let Some(padding) = discard {
                match side_data.iter_mut().find(|d| d.typ == "skip_samples") {
                    Some(skip) => {
                        if let Some((_, v)) = skip
                            .entries
                            .iter_mut()
                            .find(|(k, _)| *k == "discard_padding")
                        {
                            *v = Value::Int(padding);
                        }
                    }
                    None => side_data.push(SideData {
                        typ: "skip_samples",
                        entries: vec![
                            ("side_data_type", s("Skip Samples")),
                            ("skip_samples", Value::Int(0)),
                            ("discard_padding", Value::Int(padding)),
                            ("skip_reason", Value::Int(0)),
                            ("discard_reason", Value::Int(0)),
                        ],
                    }),
                }
            }
            if let Some(f) = first.get_mut(i) {
                *f = false;
            }
            let packet = Packet {
                stream: track.stream_index,
                pts,
                dts: p
                    .presentation_dts
                    .and_then(|r| i64::try_from(r.round()).ok())
                    .and_then(|d| d.checked_sub(prepared.shifts.get(i).copied().unwrap_or(0))),
                duration,
                size: u64::from(p.size),
                pos: Some(p.offset),
                keyframe,
                // Only the samples of the tables are marked.
                discard: !p.presented && !fragment,
                corrupt: false,
                side_data,
                data: if payloads.get(track.stream_index).copied().unwrap_or(false) {
                    super::frames::read(&mut Shared(&self.source), p.offset, u64::from(p.size))?
                } else {
                    Vec::new()
                },
            };
            let packet = if matches!(track.description.codec, Codec::Ac3 | Codec::Eac3) {
                match held.get_mut(i).and_then(|h| h.replace(packet)) {
                    Some(previous) => previous,
                    None => continue,
                }
            } else {
                packet
            };
            if !f(packet)? {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../coreav-isobmff/tests/common/text_movie.rs"]
mod summary_test_movie;

#[cfg(test)]
#[path = "hevc_summary_tests.rs"]
mod hevc_summary_tests;

#[cfg(test)]
#[path = "avc_summary_tests.rs"]
mod avc_summary_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_read_ahead_takes_a_fixed_number_of_packets() {
        for (media, most) in [(true, 256), (false, 1)] {
            let mut read = 0;
            let packets = std::iter::repeat_with(|| {
                read += 1;
                assert!(read <= most, "{media}");
                Ok::<_, ()>(read)
            });
            assert_eq!(super::read_ahead(media, packets).unwrap().len(), most);
        }
    }

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn hdr_summary_fields_are_bounded_and_have_canonical_order() {
        use coreav_isobmff::{CodecConfig, FourCc};
        let mut mastering = Vec::new();
        for value in [13250u16, 34500, 7500, 3000, 34000, 16000, 15635, 16450] {
            mastering.extend_from_slice(&value.to_be_bytes());
        }
        mastering.extend_from_slice(&10_000_000u32.to_be_bytes());
        mastering.extend_from_slice(&1u32.to_be_bytes());
        let mut boxes = vec![
            CodecConfig {
                kind: FourCc(*b"clli"),
                data: vec![3, 232, 1, 144],
            },
            CodecConfig {
                kind: FourCc(*b"mdcv"),
                data: mastering,
            },
        ];
        let result = hdr_boxes(&boxes).unwrap_or_default();
        assert_eq!(
            result.iter().map(|side| side.typ).collect::<Vec<_>>(),
            vec!["mastering_display_metadata", "content_light_level_metadata"]
        );
        assert!(
            result
                .first()
                .is_some_and(|side| side.entries.contains(&("red_x", s("34000/50000"))))
        );
        assert!(
            result
                .first()
                .is_some_and(|side| side.entries.contains(&("min_luminance", s("1/10000"))))
        );
        boxes[0].data.pop();
        assert!(hdr_boxes(&boxes).is_none());
        boxes[0].data.push(144);
        boxes.push(boxes[0].clone());
        assert!(hdr_boxes(&boxes).is_none());
    }

    #[test]
    fn format_span_uses_all_starts_and_the_ancillary_end_cutoff() {
        for kind in [StreamKind::Data, StreamKind::Subtitle] {
            for (start, duration, expected) in [
                (0, 2500, 2_500_000),
                (0, 2999, 2_999_000),
                (0, 3000, 2_000_000),
                (0, 4000, 2_000_000),
                (500, 2000, 2_500_000),
                (500, 4000, 2_500_000),
                (500, 3499, 3_499_000),
                (500, 3500, 2_500_000),
            ] {
                assert_eq!(
                    output_span(&[
                        (StreamKind::Video, 1000, Some(start), Some(2000)),
                        (kind, 1000, Some(0), Some(duration)),
                    ]),
                    (Some(0), Some(expected)),
                    "{kind:?} {start} {duration}"
                );
            }
        }
    }

    #[test]
    fn format_span_ignores_ancillary_starts_a_second_or_more_ahead() {
        for (av, others, expected) in [
            (500, [0, 0], 0),
            (999, [0, 0], 0),
            (1000, [0, 0], 1000),
            (1500, [0, 700], 1500),
            (1500, [700, 0], 1500),
            (1500, [700, 800], 700),
            (500, [700, 800], 500),
        ] {
            let [near, far] = others;
            assert_eq!(
                output_span(&[
                    (StreamKind::Subtitle, 1000, Some(near), None),
                    (StreamKind::Video, 1000, Some(av), None),
                    (StreamKind::Data, 1000, Some(far), None),
                ])
                .0,
                Some(expected * 1000),
                "{av} {others:?}"
            );
        }
    }

    #[test]
    fn format_span_rejects_the_whole_ancillary_end_group() {
        for (near, far) in [
            (StreamKind::Data, StreamKind::Data),
            (StreamKind::Data, StreamKind::Subtitle),
            (StreamKind::Subtitle, StreamKind::Data),
        ] {
            let mut tracks = [
                (StreamKind::Video, 1000, Some(0), Some(2000)),
                (near, 1000, Some(0), Some(2900)),
                (far, 1000, Some(0), Some(3800)),
            ];
            assert_eq!(output_span(&tracks), (Some(0), Some(2_000_000)));
            tracks.reverse();
            assert_eq!(output_span(&tracks), (Some(0), Some(2_000_000)));
        }
    }

    #[test]
    fn format_span_preserves_unknowns_and_secondary_only_bounds() {
        assert_eq!(output_span(&[]), (None, None));
        assert_eq!(
            output_span(&[(StreamKind::Data, 1000, None, None)]),
            (None, None)
        );
        assert_eq!(
            output_span(&[
                (StreamKind::Data, 1000, Some(500), Some(2500)),
                (StreamKind::Subtitle, 1000, Some(1000), Some(4000)),
            ]),
            (Some(500_000), Some(4_500_000))
        );
        assert_eq!(
            output_span(&[
                (StreamKind::Video, 1000, Some(0), Some(2000)),
                (StreamKind::Data, 1000, Some(0), None),
                (StreamKind::Subtitle, 1000, None, Some(4000)),
            ]),
            (Some(0), Some(2_000_000))
        );
    }

    #[test]
    fn format_span_keeps_tick_rounding_and_a_wide_cutoff() {
        assert_eq!(
            output_span(&[
                (StreamKind::Video, 30000, Some(0), Some(60000)),
                (StreamKind::Data, 12800, Some(0), Some(38387)),
            ]),
            (Some(0), Some(2_998_984))
        );
        assert_eq!(
            output_span(&[
                (
                    StreamKind::Video,
                    1_000_000,
                    Some(i64::MAX - 500_000),
                    Some(250_000)
                ),
                (
                    StreamKind::Data,
                    1_000_000,
                    Some(i64::MAX - 500_000),
                    Some(499_999)
                ),
            ]),
            (Some(i64::MAX - 500_000), Some(499_999))
        );
    }

    #[cfg(feature = "transcode")]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn gapless_metadata_movie() -> (Vec<u8>, u64) {
        use crate::test_isobmff::{aac_entry, av_movie_with, bx, full};

        let mut bytes = av_movie_with(aac_entry(), false);
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let at = bytes.len() as u64 + 16;
        bytes.extend_from_slice(&bx(b"udta", &full(b"meta", 0, 0, &bx(b"free", &[]))));
        let size = (bytes.len() - moov) as u32;
        bytes[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
        (bytes, at)
    }

    #[cfg(feature = "transcode")]
    struct GaplessReadFailure<'a> {
        inner: coreav_isobmff::SliceSource<'a>,
        at: u64,
        fail_on: usize,
        reads: usize,
    }

    #[cfg(feature = "transcode")]
    impl Source for GaplessReadFailure<'_> {
        fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
            self.inner.len()
        }

        fn read_exact_at(
            &mut self,
            offset: u64,
            buf: &mut [u8],
        ) -> Result<(), coreav_isobmff::Error> {
            if offset == self.at && buf.len() == 8 {
                self.reads += 1;
                if self.reads == self.fail_on {
                    return Err(coreav_isobmff::Error::Io(std::io::ErrorKind::Other));
                }
            }
            self.inner.read_exact_at(offset, buf)
        }
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn a_gapless_source_error_fails_the_report() {
        let (bytes, at) = gapless_metadata_movie();
        let mut source = GaplessReadFailure {
            inner: coreav_isobmff::SliceSource::new(&bytes),
            at,
            fail_on: 1,
            reads: 0,
        };
        assert!(matches!(
            probe(
                &mut source,
                bytes.len() as u64,
                "gapless",
                &Limits::default(),
                super::super::Purpose::Structured
            ),
            Err(Failure::Library(coreav_isobmff::Error::Io(
                std::io::ErrorKind::Other
            )))
        ));
        assert_eq!(source.reads, 1);
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn a_gapless_preflight_source_error_fails_before_the_first_packet() {
        let (bytes, at) = gapless_metadata_movie();
        let mut source = GaplessReadFailure {
            inner: coreav_isobmff::SliceSource::new(&bytes),
            at,
            fail_on: 3,
            reads: 0,
        };
        let limits = Limits::default();
        let probed = probe(
            &mut source,
            bytes.len() as u64,
            "gapless",
            &limits,
            super::super::Purpose::Structured,
        )
        .unwrap_or_else(|error| panic!("{}", error.to_json()));
        assert_eq!(source.reads, 2);
        let mut listing = packets(
            IsoProbedPackets {
                movie: probed.movie,
                priming: probed.priming,
                ends: probed.ends,
                shifts: probed.shifts,
                steps: probed.steps,
                covers: probed.covers,
                pictures: probed.pictures,
                limits,
            },
            &mut source,
        );
        let mut emitted = 0;
        let result = listing.visit(&[false; 2], &mut |_| {
            emitted += 1;
            Ok(true)
        });
        assert!(matches!(
            result,
            Err(Failure::Library(coreav_isobmff::Error::Io(
                std::io::ErrorKind::Other
            )))
        ));
        assert_eq!(emitted, 0);
        drop(listing);
        assert_eq!(source.reads, 3);
    }

    #[test]
    fn optional_scans_distinguish_source_failures_from_malformed_samples() {
        use coreav_isobmff::{Error, LimitKind};

        for error in [
            Error::Io(std::io::ErrorKind::Other),
            Error::LimitExceeded {
                limit: LimitKind::PacketBytes,
                offset: 40,
            },
        ] {
            assert_eq!(quiet(error.clone()), Err(error));
        }
        for error in [
            Error::Truncated { offset: 40 },
            Error::Overflow { offset: 40 },
        ] {
            assert_eq!(quiet(error), Ok(()));
        }
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_source_limit_wins_over_exhausted_splice_work() {
        use crate::test_isobmff::{Spec, movie};
        use coreav_isobmff::{Error, LimitKind, SliceSource};

        let bytes = movie(&Spec {
            sizes: vec![100; 4],
            composition: Vec::new(),
            ctts: Some(Vec::new()),
            elst: Some(vec![(80, 0); 2]),
            ..Spec::default()
        });
        let limits = Limits {
            max_packet_bytes: 50,
            ..Limits::default()
        };
        let mut source = SliceSource::new(&bytes);
        let movie = coreav_isobmff::probe(&mut source, &limits, &Allowlist::listing()).unwrap();
        let mut work = Work { held: 0, steps: 0 };
        assert!(matches!(
            spliced(
                &movie,
                movie.tracks.first().unwrap(),
                &mut source,
                &limits,
                &mut work
            ),
            Err(Error::LimitExceeded {
                limit: LimitKind::PacketBytes,
                ..
            })
        ));
    }

    /// Fails the read at `at`, and keeps where all of them were.
    #[cfg(feature = "transcode")]
    struct Failing {
        inner: crate::test_isobmff::fragments::Fragmented,
        at: Option<u64>,
        reads: Vec<u64>,
    }

    #[cfg(feature = "transcode")]
    impl Source for Failing {
        fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
            self.inner.len()
        }

        fn read_exact_at(
            &mut self,
            offset: u64,
            buf: &mut [u8],
        ) -> Result<(), coreav_isobmff::Error> {
            self.reads.push(offset);
            if Some(offset) == self.at {
                return Err(coreav_isobmff::Error::Io(std::io::ErrorKind::Other));
            }
            self.inner.read_exact_at(offset, buf)
        }
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_first_packets_of_ac3_and_h265_pass_on_every_error() {
        use crate::test_isobmff::fragments::{Fragmented, Track};
        use coreav_isobmff::{Error, LimitKind};

        type Search = fn(&Movie, &mut Failing, &Limits) -> Result<(), Error>;
        let searches: [(TrackKind, Codec, Search); 2] = [
            (TrackKind::Audio, Codec::Ac3, |movie, source, limits| {
                let track = movie.tracks.first().unwrap();
                start_lost(movie, track, source, limits).map(|_| ())
            }),
            (TrackKind::Video, Codec::Hevc, |movie, source, limits| {
                let track = movie.tracks.first().unwrap();
                shown_start(movie, track, Some(-1), source, limits).map(|_| ())
            }),
        ];
        let limits = Limits::default();
        let mut source = Failing {
            inner: Fragmented::new(&[Track::H264], 2),
            at: None,
            reads: Vec::new(),
        };
        let mut movie = coreav_isobmff::probe(&mut source, &limits, &Allowlist::listing()).unwrap();
        let record = super::super::video::hevc_test_record();
        let track = movie.tracks.first_mut().unwrap();
        track.description.codec_config.as_mut().unwrap().data = record;
        for (kind, codec, search) in searches {
            let track = movie.tracks.first_mut().unwrap();
            (track.kind, track.description.codec) = (kind, codec);
            source.at = None;
            source.reads.clear();
            search(&movie, &mut source, &limits).unwrap();
            assert!(!source.reads.is_empty());
            for at in std::mem::take(&mut source.reads) {
                source.at = Some(at);
                let found = search(&movie, &mut source, &limits);
                assert!(matches!(found, Err(Error::Io(_))), "{at}: {found:?}");
            }
            source.at = None;
            let small = Limits {
                max_packet_bytes: 1,
                ..Limits::default()
            };
            let found = search(&movie, &mut source, &small);
            let limit = LimitKind::PacketBytes;
            assert!(matches!(found, Err(Error::LimitExceeded { limit: l, .. }) if l == limit));
        }
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_start_of_an_h265_cut_passes_on_a_read_error() {
        use crate::test_isobmff::fragments::{Fragmented, Track};

        let limits = Limits::default();
        let mut source = Failing {
            inner: Fragmented::new(&[Track::H264], 1),
            at: None,
            reads: Vec::new(),
        };
        let mut movie = coreav_isobmff::probe(&mut source, &limits, &Allowlist::listing()).unwrap();
        let track = movie.tracks.first_mut().unwrap();
        track.description.codec = Codec::Hevc;
        track.description.codec_config.as_mut().unwrap().data =
            super::super::video::hevc_test_record();
        let track = movie.tracks.first().unwrap();
        let mut budget = Budget::new(&limits);
        let second = movie
            .packets(track.index, &mut source, &limits, &mut budget)
            .unwrap()
            .nth(1)
            .unwrap()
            .unwrap();
        assert!(shown_start(&movie, track, Some(-1), &mut source, &limits).is_ok());
        source.at = Some(second.offset);
        assert!(matches!(
            shown_start(&movie, track, Some(-1), &mut source, &limits),
            Err(coreav_isobmff::Error::Io(_))
        ));
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn rate_probe_propagates_a_source_error_in_its_header_window() {
        use crate::test_isobmff::fragments::{Fragmented, Track};

        struct Failing {
            inner: Fragmented,
            after: u64,
        }

        impl Source for Failing {
            fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
                self.inner.len()
            }

            fn read_exact_at(
                &mut self,
                offset: u64,
                buf: &mut [u8],
            ) -> Result<(), coreav_isobmff::Error> {
                if offset >= self.after {
                    return Err(coreav_isobmff::Error::Io(std::io::ErrorKind::Other));
                }
                self.inner.read_exact_at(offset, buf)
            }
        }

        let track = Track {
            timescale: 1000,
            duration: 200,
            samples: 1,
            size: 16,
            ..Track::H264
        };
        let after = Fragmented::new(&[track], 1).len().unwrap();
        let mut source = Failing {
            inner: Fragmented::new(&[track], 2),
            after,
        };
        assert!(
            coreav_isobmff::probe(&mut source, &Limits::default(), &Allowlist::listing()).is_ok()
        );
        assert!(matches!(
            frame_rates(&mut source),
            Err(Failure::Library(coreav_isobmff::Error::Io(
                std::io::ErrorKind::Other
            )))
        ));
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn rate_probe_reads_only_the_fragment_header_window() {
        use crate::test_isobmff::fragments::{Fragmented, Track};

        for (fragments, samples) in [(1, 1), (1, 2), (2, 1), (10_000, 1)] {
            let track = Track {
                timescale: 1000,
                duration: 200,
                samples,
                size: 16,
                ..Track::H264
            };
            let mut source = Fragmented::new(&[track], fragments);
            let rates =
                frame_rates(&mut source).unwrap_or_else(|error| panic!("{}", error.to_json()));
            assert_eq!(rates, [(0, "5/1".to_owned())]);
            assert!(
                source.read_bytes() < 100_000,
                "{} bytes for {fragments} fragments",
                source.read_bytes()
            );
            let mut full = Fragmented::new(&[track], fragments);
            let size = full.len().unwrap();
            let full = probe(
                &mut full,
                size,
                "fragmented.mp4",
                &Limits::default(),
                super::super::Purpose::Structured,
            )
            .unwrap_or_else(|error| panic!("{}", error.to_json()));
            let reported = full.report.streams.first().and_then(|stream| {
                stream.entries.iter().find_map(|(name, value)| match value {
                    Value::Str(text) if *name == "r_frame_rate" => Some(text.as_str()),
                    _ => None,
                })
            });
            assert_eq!(reported, Some("5/1"));
        }
    }

    /// Decode times from a first time of 0 and these intervals.
    fn times(steps: &[i64]) -> Vec<i64> {
        std::iter::once(0)
            .chain(steps.iter().scan(0, |t, d| {
                *t += d;
                Some(*t)
            }))
            .collect()
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_pictures_before_the_last_track_end_at_each_limit() {
        use super::summary_test_movie::{TrackSpec, movie};
        use coreav_isobmff::SliceSource;

        let steps = |n: usize| (0..n).map(|i| 1 + (i % 2) as u32).collect::<Vec<_>>();
        let video = |durations: &[u32]| TrackSpec::video(1, durations);
        let second = |wait: u32| TrackSpec {
            elst: Some(vec![(wait, -1), (1000, 0)]),
            ..TrackSpec::video(2, &[1000])
        };
        let counted = |tracks: &[TrackSpec], video: usize| {
            let bytes = movie(tracks);
            let mut source = SliceSource::new(&bytes);
            let limits = Limits::default();
            let movie = coreav_isobmff::probe(&mut source, &limits, &Allowlist::listing()).unwrap();
            let track = &movie.tracks[video];
            let head = head(&movie, track, &mut source, &limits).unwrap();
            times_before_last(&movie, track, &head, &mut None, &mut source, &limits)
        };
        let late = |durations: &[u32]| counted(&[video(durations), second(10_000)], 0);

        // Under 4.75 seconds after the first, and at most 1,140.
        assert_eq!(late(&[10, 4739, 1, 9]).unwrap(), [0, 10, 4749]);
        assert_eq!(late(&steps(1_139)).unwrap().len(), 1_139);
        assert_eq!(late(&steps(1_140)).unwrap().len(), 1_140);
        assert_eq!(late(&steps(1_141)).unwrap().len(), 1_140);
        assert_eq!(late(&[40; 200]), None);

        // Those stored first, up to a second after the start of the last track.
        let durations = [300, 301, 399, 1, 300];
        let tracks = [video(&durations), second(0)];
        assert_eq!(counted(&tracks, 0).unwrap(), [0, 300, 601, 1000]);
        let tracks = [second(0), video(&durations)];
        assert_eq!(counted(&tracks, 1).unwrap(), [0; 0]);
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn a_rate_with_pauses_is_not_clear_past_each_limit() {
        // The first `close` of the times are close to 30 a second.
        let times = |close: i64, pause: i64| -> Vec<i64> {
            let time = |i: i64| {
                let moved = i * 7919 % if i < close { 600 } else { 3000 };
                i * 3000 + if i >= 10 { pause * 900 } else { 0 } + moved
            };
            (0..120).map(time).collect()
        };
        let clear = |times: &[i64], average| {
            pauses_leave_rate(times, times, 90_000, Some((average, 1)), Listing::new(&[]))
        };
        let judge = |close, pause, average| clear(&times(close, pause), average);
        assert!(judge(21, 110, 30), "a standard rate, 1.7 seconds read");
        assert!(!judge(21, 130, 30), "1.9 seconds");
        assert!(judge(5, 250, 30), "no standard rate, 3.1 seconds read");
        assert!(!judge(5, 270, 30), "3.3 seconds");
        assert!(
            !judge(17, 0, 30),
            "only three packets fewer fit 30 a second"
        );
        assert!(judge(10, 0, 30), "twelve fit it");
        assert!(!judge(10, 0, 10), "and the average merges frames");
        assert!(judge(4, 0, 10), "fewer than eight fit it");
        let mut later = times(10, 0);
        later.extend((120..400).map(|i| i * 9000));
        assert!(clear(&later, 10), "most frames are farther apart");

        // These fit 240 a second, and the first ones 60.
        let fast = |i: i64| i * 1500 + (i + 20) / 34 * 70_852 + i * 7919 % 100;
        let fast: Vec<_> = (0..120).map(fast).collect();
        assert!(!clear(&fast, 10), "the average merges frames");
        assert!(clear(&fast, 30), "it keeps them apart");
        let faster = |at: i64, pause: i64| -> Vec<i64> {
            let time = |i: i64| i.min(12) * 375 + i * 375 + i / at * (pause - 375) + i % 2;
            (0..120).map(time).collect()
        };
        assert!(!clear(&faster(60, 4502), 69), "the first fit 120");
        assert!(clear(&faster(60, 4502), 70), "the listed rate is encoded");
        assert!(clear(&faster(60, 4501), 69), "no pause, as in slow motion");
        assert!(clear(&faster(100, 90_000), 69), "a pause after the rate");
        let shown = |shown: &[i64]| {
            let (times, average) = (faster(60, 4502), Some((69, 1)));
            pauses_leave_rate(&times, shown, 90_000, average, Listing::new(&[]))
        };
        assert!(shown(&faster(60, 4501)), "only the decode times have one");
        assert!(!shown(&faster(60, 4502)), "the frames shown have one");
        let grid: Vec<_> = (0..120).map(|i| i * 1500 + i * 7919 % 4 * 375).collect();
        assert!(clear(&grid, 10), "no slower rate fits");
        let sixty: Vec<_> = (0..120).map(|i| i * 1500 + i * 7919 % 100).collect();
        assert!(clear(&sixty, 10), "a listed rate of 60 is encoded");
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn a_rate_near_any_limit_is_not_clear() {
        use super::summary_test_movie::{TrackSpec, movie};

        let video = |id, moved: &dyn Fn(u32) -> u32| {
            let times: Vec<_> = (0..240).map(|i| i * 3000 + moved(i)).collect();
            let steps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).collect();
            TrackSpec {
                timescale: 90_000,
                ..TrackSpec::video(id, &steps)
            }
        };
        let sound = |wait| TrackSpec {
            handler: *b"soun",
            elst: Some(vec![(wait, -1), (1000, 0)]),
            ..TrackSpec::video(2, &[1000])
        };
        let clear = |tracks: &[TrackSpec]| {
            let bytes = movie(tracks);
            rate_is_clear(&mut coreav_isobmff::SliceSource::new(&bytes), 0).ok() == Some(true)
        };
        let opening =
            |count, spread| video(1, &move |i| if i < count { i * 7919 % spread } else { 0 });
        let later = |spread| {
            let moved = move |i| {
                if i < 36 {
                    i * 7 % 90
                } else {
                    i * 7919 % spread
                }
            };
            video(1, &moved)
        };
        assert!(clear(&[video(1, &|_| 0)]));
        assert!(clear(&[opening(8, 600)]));
        assert!(!clear(&[opening(6, 2200)]), "0.03 against 0.04");
        assert!(!clear(&[opening(8, 1500)]), "0.08 against 0.04");
        assert!(!clear(&[opening(18, 1500)]), "0.014 against 0.01");
        assert!(clear(&[later(1000), sound(1000)]));
        assert!(!clear(&[later(1400), sound(200)]), "3 packets more");
        assert!(!clear(&[later(1200), sound(300)]), "3 packets fewer");
        assert!(!clear(&[opening(8, 600), video(2, &|_| 0)]));
        let few = TrackSpec {
            timescale: 1000,
            ..TrackSpec::video(1, &[70, 20, 70, 20])
        };
        assert!(!clear(&[few]), "45 fits as well as 55");
    }

    #[cfg(feature = "transcode")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_movie_with_fragments_has_no_last_start() {
        let bytes = crate::test_isobmff::two_track_fragmented_movie(b"mp4a", false);
        let mut source = coreav_isobmff::SliceSource::new(&bytes);
        let limits = Limits::default();
        let movie = coreav_isobmff::probe(&mut source, &limits, &Allowlist::listing()).unwrap();
        assert_eq!(movie.tracks.len(), 2);
        assert_eq!(last_start(&movie, &mut source, &limits), None);
    }

    /// The rates the pinned `ffprobe` printed for crafted tracks.
    #[test]
    fn the_base_rate_follows_the_estimate_window() {
        let rate = |steps: &[i64], tick| real_rate(&times(steps), 90_000, tick, None);
        // 362 ticks a frame with one of 363: left out when it is among the
        // first three intervals of a long track, not of a short one.
        let mut long = vec![362; 30];
        long[1] = 363;
        assert_eq!(rate(&long, None).as_deref(), Some("45000/181"));
        long[3] = 363;
        assert_eq!(rate(&long, None).as_deref(), Some("90000/1"));
        let mut short = vec![362; 10];
        short[1] = 363;
        assert_eq!(rate(&short, None).as_deref(), Some("240/1"));
        // Uneven intervals of no standard rate: the timescale's rate, or
        // that of the H.264 clock's tick.
        let uneven: Vec<i64> = (0..60).map(|i| 90 * (15 + (i * 7) % 46)).collect();
        assert_eq!(rate(&uneven, None).as_deref(), Some("90000/1"));
        assert_eq!(rate(&uneven, Some((50, 1))).as_deref(), Some("50/1"));
        assert_eq!(rate(&uneven, Some((90_001, 1))).as_deref(), Some("90000/1"));
        // Equal intervals are their own rate.
        assert_eq!(rate(&[150; 40], Some((50, 1))).as_deref(), Some("600/1"));
        // An uneven opening rules a rate out for `ffprobe`; encodes keep it.
        let opening = |i: i64| i * 3000 + if i < 8 { i * 7919 % 1500 } else { 0 };
        let opening: Vec<_> = (0..99).map(opening).collect();
        let rate_of = |before: Option<&[i64]>| {
            real_rate(&opening, 90_000, Some((60, 1)), before.map(Listing::new))
        };
        assert_eq!(rate_of(Some(&[][..])).as_deref(), Some("30/1"));
        assert_eq!(rate_of(None).as_deref(), Some("120/1"));
        // Three quarters of a frame a second is listed where no faster rate
        // fits, and a quarter is not.
        let slow = [121, 956, 1782, 2634, 3400, 4125, 5028, 5705];
        let listed = |times: &[i64]| real_rate(times, 600, None, Some(Listing::new(&[])));
        assert_eq!(listed(&slow).as_deref(), Some("3/4"));
        assert_eq!(listed(&slow.map(|t| 3 * t)).as_deref(), Some("600/1"));
        // Slow steps are the rate of a long track; a short one has the
        // standard rate near it.
        let rate = |steps: &[i64]| real_rate(&times(steps), 16_000, None, None);
        assert_eq!(rate(&[640, 3840]).as_deref(), Some("25/3"));
        assert_eq!(rate(&[1216, 1520]).as_deref(), Some("21/2"));
        let mut gap = vec![656; 15];
        gap[4] = 6560;
        assert_eq!(rate(&gap).as_deref(), Some("293/12"));
        gap.extend([656; 9]);
        assert_eq!(rate(&gap).as_deref(), Some("1000/41"));
    }

    /// The rotations the pinned `ffprobe` printed for these matrices.
    #[test]
    fn the_scales_of_a_matrix_give_the_pixel_shape() {
        const ONE: i32 = 0x1_0000;
        let fixed = |size: (u32, u32), [a, b, c, d]: [i32; 4]| {
            let matrix = [a, b, 0, c, d, 0, 0, 0, 0x4000_0000];
            header_aspect(size, &matrix, Some(64), Some(48))
        };
        let shape = |size: (u32, u32), matrix| fixed((size.0 << 16, size.1 << 16), matrix);
        for (size, matrix, expected) in [
            ((64, 48), [ONE, 0, 0, ONE], None),
            ((64, 48), [2 * ONE, 0, 0, 2 * ONE], None),
            ((64, 48), [-2 * ONE, 0, 0, -2 * ONE], None),
            ((64, 48), [2 * ONE, 0, 0, ONE], Some((2, 1))),
            ((64, 48), [0, 2 * ONE, -ONE, 0], Some((1, 2))),
            ((80, 48), [0, 2 * ONE, -ONE, 0], Some((1, 2))),
            ((80, 48), [0, -2 * ONE, 2 * ONE, 0], Some((5, 4))),
            ((80, 48), [66_191, 0, 0, ONE], Some((5, 4))),
            ((80, 48), [66_197, 0, 0, ONE], Some((66_197, 65_536))),
            ((80, 48), [0; 4], Some((5, 4))),
            (
                (80, 48),
                [256 * ONE - 1, 0, 0, ONE],
                Some((0xff_ffff, 0x1_0000)),
            ),
            ((80, 48), [256 * ONE, 0, 0, ONE], Some((5, 4))),
            ((80, 48), [0, ONE, -256 * ONE, 0], Some((5, 4))),
            ((80, 48), [ONE, 0, 0, 256 * ONE], Some((5, 4))),
            ((80, 48), [0, 256 * ONE, -ONE, 0], Some((5, 4))),
            ((64, 48), [300 * ONE, 0, 0, 600 * ONE], None),
            ((400, 300), [ONE, 0, 0, ONE], Some((1, 1))),
            ((0, 48), [ONE, 0, 0, ONE], None),
            ((0, 0), [2 * ONE, 0, 0, ONE], None),
            ((0, 48), [2 * ONE, 0, 0, ONE], None),
            ((64, 0), [0, 2 * ONE, -ONE, 0], None),
        ] {
            assert_eq!(shape(size, matrix), expected, "{size:?} {matrix:?}");
        }
        assert_eq!(fixed((1, 1), [2 * ONE, 0, 0, ONE]), Some((2, 1)));
        assert_eq!(fixed((1, 1), [ONE, 0, 0, ONE]), None);
    }

    #[test]
    fn rotation_is_that_of_the_matrix() {
        let w = 0x4000_0000;
        for (m, expected) in [
            ([0x10000, 0, 0, 0, 0x10000, 0, 0, 0, w], 0),
            ([0, 0x10000, 0, -0x10000, 0, 0, 0, 0, w], -90),
            ([-0x10000, 0, 0, 0, -0x10000, 0, 0, 0, w], -180),
            ([0, -0x10000, 0, 0x10000, 0, 0, 0, 0, w], 90),
            ([0, 0x10000, 0, -0x20000, 0, 0, 0, 0, w], -90),
            ([46341, 46341, 0, -46341, 46341, 0, 0, 0, w], -45),
            ([56756, 32768, 0, -32768, 56756, 0, 0, 0, w], -29),
            ([64540, -11380, 0, 11380, 64540, 0, 0, 0, w], 9),
            ([0x10000, 1000, 0, 0, 0x10000, 0, 0, 0, w], 0),
        ] {
            assert_eq!(rotation(&m), expected, "{m:?}");
        }
    }

    fn run(offset: u64, count: u32) -> coreav_isobmff::SampleRun {
        coreav_isobmff::SampleRun {
            first_sample: 0,
            count,
            offset,
            sample_size: 1,
            dts: 0,
            sample_duration: 1,
            composition_offset: 0,
            keyframe: true,
        }
    }

    #[test]
    fn compressed_frames_are_placed_by_whole_frames_into_their_chunk() {
        // IMA 4:1 mono: 64 samples in 34 bytes; a chunk at 1,000 of 1,024
        // and 384 samples, the next at 5,000.
        let mut chunk = (0, u64::MAX);
        let frame = (64, 34);
        assert_eq!(
            frame_packet(&run(1000, 1024), frame, &mut chunk),
            Some((1000, 544))
        );
        assert_eq!(
            frame_packet(&run(2024, 384), frame, &mut chunk),
            Some((1544, 204))
        );
        assert_eq!(
            frame_packet(&run(5000, 1024), frame, &mut chunk),
            Some((5000, 544))
        );
        // A last run of a partial frame still takes a whole frame's bytes.
        assert_eq!(
            frame_packet(&run(6024, 10), frame, &mut chunk),
            Some((5544, 34))
        );
    }

    fn held(dts: i64, cts: i64, keyframe: bool) -> Held {
        Held {
            sample: 0,
            offset: 0,
            size: 1,
            dts,
            cts,
            duration: 10,
            keyframe,
        }
    }

    #[test]
    fn held_samples_are_searched_by_decode_time() {
        // I P B B P B B, 10 ticks each, offsets up to 30.
        let samples = [
            held(0, 10, true),
            held(10, 40, false),
            held(20, 20, false),
            held(30, 30, false),
            held(40, 70, false),
            held(50, 50, false),
            held(60, 60, false),
        ];
        let reach = Reach::of(&samples);
        let mut work = Work {
            held: 100,
            steps: 100,
        };
        assert_eq!(reach.first_from(&samples, 25, &mut work).unwrap(), Some(1));
        assert_eq!(reach.snap(&samples, 1, 25, &mut work).unwrap(), Some(30));
        assert_eq!(reach.first_past(&samples, 35, &mut work).unwrap(), Some(1));
        let segment = Segment {
            first: 0,
            last: 6,
            offset: 0,
            window: (20, 45),
            overlap: false,
        };
        // The P at 40 is shown last and stored before the two B pictures.
        assert_eq!(
            reach.last_shown(&samples, &segment, &mut work).unwrap(),
            Some((3, 40))
        );
        // Out of steps, a search fails rather than runs on.
        let mut spent = Work {
            held: 100,
            steps: 0,
        };
        assert!(reach.first_from(&samples, 65, &mut spent).is_err());
    }

    #[test]
    fn segments_present_by_start_or_by_overlap() {
        let video = Segment {
            first: 0,
            last: 0,
            offset: 0,
            window: (100, 200),
            overlap: false,
        };
        assert!(!video.presents(90, 20));
        assert!(video.presents(100, 20));
        assert!(!video.presents(200, 20));
        let audio = Segment {
            overlap: true,
            ..video
        };
        assert!(audio.presents(90, 20));
        assert!(!audio.presents(80, 20));
    }

    #[test]
    fn the_listing_reads_the_printed_base_rate() {
        let stream = Stream {
            kind: StreamKind::Video,
            attached_pic: false,
            entries: vec![("r_frame_rate", s("30000/1001"))],
            disposition: Vec::new(),
            tags: Vec::new(),
            side_data: Vec::new(),
        };
        let listed = Listed::of(&stream, Some(7));
        assert_eq!(listed.rate, Some((30_000, 1001)));
        assert_eq!(listed.duration, Some(7));
        let unknown = Stream {
            entries: vec![("r_frame_rate", s("0/0"))],
            ..stream
        };
        assert_eq!(Listed::of(&unknown, None).rate, None);
    }
}
