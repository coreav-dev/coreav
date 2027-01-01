//! Matroska and WebM output from source packets and encoded replacements.

mod config;
mod source;
#[cfg(test)]
mod tests;

pub(crate) use config::matrix;

use crate::{Replacements, replace};
use coreav_isobmff::{Limits, Rational, Source};
use coreav_mkv::write::{
    Chapter, CodecId, Display, Flags, Media, Metadata, Options, PACKET_CHARGE, Packet, Tag, Target,
    Track, describes_encoding, describes_sound, duration_tag, source_tags,
};
use coreav_mkv::{DocType, Error, ReplacedTexts, samples};
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;

/// The description of a replacement's sample entry: its codec, media
/// properties and decoder configuration.
pub(crate) fn replacement_entry(entry: &[u8], audio: bool) -> Result<Track, Error> {
    config::entry(entry, audio)
}

/// Source selection and output profile.
#[derive(Clone, Debug)]
pub struct OutputOptions<'a> {
    /// Matroska input rather than ISO base media.
    pub matroska_source: bool,
    /// Matroska or WebM output.
    pub doc_type: DocType,
    /// Source stream positions in output order, or all readable tracks.
    pub streams: Option<Vec<usize>>,
    /// What to write of the source beside its streams, or nothing.
    pub metadata: Option<&'a SourceMetadata>,
    /// What encoded each replaced stream, by its source position: with
    /// `metadata`, the stream's `ENCODER` tag instead of the source's.
    pub encoders: &'a [(usize, String)],
    /// The time in seconds of the source that becomes 0 in the output. It
    /// moves the copied packets, not the replaced streams or the chapters.
    pub origin: Rational,
    /// Whether a replaced video whose sample entry states no pixel shape is
    /// written as one of unknown shape, not as square.
    pub unknown_shape: bool,
    /// The frame rate of the source of the replaced video, if known. It gives
    /// the track's frame duration where the frames keep to it. Without it,
    /// only frames that are even in milliseconds state theirs.
    pub frame_rate: Option<(u32, u32)>,
}

/// Tags, each a name and its text.
pub type Tags = Vec<(String, String)>;

/// What a source says about itself beside its streams. An output holds the
/// tags that fit beside its other metadata in the writer's
/// `max_retained_bytes`: first those of up to 1 MiB, then the longer ones. It
/// holds the chapters that fit in `max_element_bytes`, and their titles as long
/// as they do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceMetadata {
    /// The tags of the file.
    pub tags: Tags,
    /// Each source stream, by its position.
    pub streams: Vec<SourceStream>,
    /// The chapters.
    pub chapters: Vec<SourceChapter>,
    /// Which of the texts here replace bytes that are not UTF-8.
    pub replaced_texts: ReplacedTexts,
}

/// What a source says about one of its streams.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceStream {
    /// Its tags.
    pub tags: Tags,
    /// What it is for.
    pub flags: Flags,
    /// The size of the picture that the stream gives, where that is known. A
    /// container can state another one.
    pub size: Option<(u32, u32)>,
    /// The width and height of a pixel in relation to each other, or nothing
    /// where neither the container nor the stream says.
    pub shape: Option<(u64, u64)>,
    /// The cover picture that the stream is, where it is no track of an ISO
    /// base media source. Its `size` is then needed.
    pub cover: Option<SourceCover>,
}

/// A cover picture in the item list of an ISO base media source. A Matroska
/// output holds it as FFmpeg's does: a video track with one packet at 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceCover {
    /// `Mjpeg` or `Png`.
    pub codec: CodecId,
    /// Where the picture starts in the source.
    pub offset: u64,
    /// Its size in bytes.
    pub size: u64,
    /// Its colour, as the image states it.
    pub colour: coreav_isobmff::Color,
}

/// One chapter of a source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceChapter {
    /// Its number, of no other chapter.
    pub id: u64,
    /// Start in nanoseconds.
    pub start_ns: u64,
    /// End in nanoseconds, not before the start.
    pub end_ns: u64,
    /// Its own tags, which come first.
    pub tags: Tags,
    /// Its other tags, which can be one copy for many chapters.
    pub shared_tags: Option<Arc<Tags>>,
}

/// Explicit constant cadence for one replaced AVC video stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoCadence {
    stream_index: usize,
    default_duration_ns: u64,
}

impl VideoCadence {
    /// Rounds down, as the pinned FFmpeg does.
    pub fn rounded_down(stream_index: usize, fps_num: u32, fps_den: u32) -> Result<Self, Error> {
        let ns = u64::from(fps_den) * 1_000_000_000;
        let default_duration_ns = ns.checked_div(fps_num.into()).unwrap_or(0);
        Ok(Self {
            default_duration_ns,
            ..Self::new(stream_index, fps_num, fps_den)?
        })
    }

    /// Round a positive rate of at most 1,000 frames per second to nanoseconds.
    pub fn new(stream_index: usize, fps_num: u32, fps_den: u32) -> Result<Self, Error> {
        if fps_num == 0 || fps_den == 0 || u128::from(fps_num) > 1_000 * u128::from(fps_den) {
            return Err(unsupported(
                "video cadence needs a positive rate at most 1000 fps",
            ));
        }
        let numerator = u128::from(fps_den)
            .checked_mul(1_000_000_000)
            .and_then(|n| n.checked_add(u128::from(fps_num) / 2))
            .ok_or_else(|| unsupported("video cadence exceeds nanosecond limits"))?;
        let default_duration_ns = u64::try_from(numerator / u128::from(fps_num))
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| unsupported("video cadence exceeds nanosecond limits"))?;
        Ok(Self {
            stream_index,
            default_duration_ns,
        })
    }
}

/// One written track.
#[derive(Clone, Debug)]
pub struct OutputTrack {
    /// Source stream position.
    pub stream_index: usize,
    /// Output codec.
    pub codec: coreav_mkv::Codec,
    /// Whether its packets were encoded rather than copied.
    pub replaced: bool,
}

/// Output size and tracks in output order.
#[derive(Clone, Debug)]
pub struct OutputSummary {
    /// Complete file size.
    pub bytes_written: u64,
    /// Written tracks.
    pub tracks: Vec<OutputTrack>,
    /// Tags and chapters of the source left out for a limit.
    pub left_out: usize,
    /// Texts written with the character U+FFFD in place of bytes of the source
    /// that are not UTF-8.
    pub replaced_texts: usize,
}

/// Where the payloads of a track lie.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Data {
    Source,
    Video,
    Audio,
}

impl Data {
    fn of(replacement: Option<&Track>) -> Self {
        match replacement.map(|track| track.media) {
            None => Self::Source,
            Some(Media::Video { .. }) => Self::Video,
            Some(Media::Audio { .. }) => Self::Audio,
        }
    }
}

struct Stored {
    packet: Packet,
    dts_ns: i64,
    offset: u64,
}

struct InputTrack {
    index: usize,
    header: Track,
    packets: Vec<Stored>,
    time_base: Rational,
    offset: Rational,
    prefix: Vec<u8>,
    data: Data,
}

/// What a track counts against `max_index_bytes` beside its packets: the
/// smallest list a `Vec` reserves for them.
const LIST_CHARGE: u64 = 4 * size_of::<Stored>() as u64;

/// The packets and tracks held, counted against `max_index_bytes` before
/// they are.
#[derive(Default)]
struct Held {
    packets: usize,
    tracks: usize,
}

impl Held {
    fn track(&mut self, limits: &coreav_mkv::Limits) -> Result<(), Error> {
        self.tracks = self.tracks.checked_add(1).ok_or_else(overflow)?;
        self.fits(limits)
    }

    fn packets(&mut self, count: usize, limits: &coreav_mkv::Limits) -> Result<(), Error> {
        self.packets = self.packets.checked_add(count).ok_or_else(overflow)?;
        self.fits(limits)
    }

    fn fits(&self, limits: &coreav_mkv::Limits) -> Result<(), Error> {
        let (packets, tracks) = (self.packets as u64, self.tracks as u64);
        let bytes = packets
            .saturating_mul(PACKET_CHARGE)
            .saturating_add(tracks.saturating_mul(LIST_CHARGE));
        if packets > limits.max_block_work || bytes > limits.max_index_bytes {
            return Err(Error::LimitExceeded {
                limit: coreav_mkv::LimitKind::IndexBytes,
                offset: 0,
            });
        }
        Ok(())
    }
}

struct MetadataBudget {
    used: u64,
    limit: u64,
}

impl MetadataBudget {
    fn charge(&mut self, bytes: u64) -> Result<(), Error> {
        self.used = self
            .used
            .checked_add(bytes)
            .filter(|used| *used <= self.limit)
            .ok_or(Error::LimitExceeded {
                limit: coreav_mkv::LimitKind::RetainedBytes,
                offset: 0,
            })?;
        Ok(())
    }

    fn track(
        &mut self,
        private: usize,
        language: usize,
        name: usize,
        prefix: usize,
    ) -> Result<(), Error> {
        for bytes in [private, language, name, prefix, 256] {
            self.charge(bytes as u64)?;
        }
        Ok(())
    }
}

/// The writer's refusal when copied audio cannot be mapped into Matroska.
/// `Ok` when every named stream can be mapped, is not audio, or could not
/// be read: a read failure stays on the writer's existing path. Reads
/// descriptions only, so a caller can refuse before an encoder starts.
pub fn copied_audio<S: Source>(source: &mut S, streams: &[usize]) -> Result<(), Error> {
    match source::copied_audio_mapping(source, streams) {
        Err(error @ Error::Unsupported { .. }) => Err(error),
        _ => Ok(()),
    }
}

/// Refuses, before an encoder starts, an output of more packets than
/// [`write_output`] takes: those it copies of `options`' streams, and
/// one track of each count in `encoded`. Its other failures stay its own.
pub fn packets_fit<S: Source>(
    source: &mut S,
    options: &OutputOptions<'_>,
    encoded: &[usize],
    limits: &Limits,
    mkv_limits: &coreav_mkv::Limits,
) -> Result<(), Error> {
    let mut held = Held::default();
    for packets in encoded {
        held.track(mkv_limits)?;
        held.packets(*packets, mkv_limits)?;
    }
    let mut metadata = MetadataBudget {
        used: 0,
        limit: mkv_limits.max_retained_bytes,
    };
    let copied = if options.streams.as_ref().is_some_and(Vec::is_empty) {
        Ok(Vec::new())
    } else if options.matroska_source {
        source::matroska(source, options, mkv_limits, &[], &mut held, &mut metadata)
    } else {
        let options = source::IsoOptions {
            output: options,
            preserve_opus_edit: false,
            leave_out_early: false,
        };
        source::isobmff(
            source,
            options,
            limits,
            mkv_limits,
            &[],
            &mut held,
            &mut metadata,
        )
    };
    match copied {
        Err(error @ Error::LimitExceeded { .. }) => Err(error),
        _ => Ok(()),
    }
}

/// Plans selected tracks and replacements, then streams their payloads to
/// the output. Media stays in its original source or encoder spool.
pub fn write_output<S: Source, R: Source, W: Write>(
    source: S,
    options: &OutputOptions<'_>,
    limits: &Limits,
    mkv_limits: &coreav_mkv::Limits,
    replacements: Replacements<'_, R>,
    out: W,
) -> Result<OutputSummary, Error> {
    write_output_inner(source, options, limits, mkv_limits, replacements, None, out)
}

/// Writes one replaced AVC stream with caller-established constant cadence.
/// Copied ISO Opus follows its source edit rather than its informative pre-skip.
pub fn write_output_with_video_cadence<S: Source, R: Source, W: Write>(
    source: S,
    options: &OutputOptions<'_>,
    limits: &Limits,
    mkv_limits: &coreav_mkv::Limits,
    replacements: Replacements<'_, R>,
    cadence: VideoCadence,
    out: W,
) -> Result<OutputSummary, Error> {
    write_output_inner(
        source,
        options,
        limits,
        mkv_limits,
        replacements,
        Some(cadence),
        out,
    )
}

fn write_output_inner<S: Source, R: Source, W: Write>(
    mut source: S,
    options: &OutputOptions<'_>,
    limits: &Limits,
    mkv_limits: &coreav_mkv::Limits,
    mut replacements: Replacements<'_, R>,
    video_cadence: Option<VideoCadence>,
    out: W,
) -> Result<OutputSummary, Error> {
    if options
        .streams
        .as_ref()
        .is_some_and(|streams| streams.len() as u64 > u64::from(mkv_limits.max_tracks))
    {
        return Err(unsupported("too many Matroska output tracks"));
    }
    let mut metadata = MetadataBudget {
        used: 0,
        limit: mkv_limits.max_retained_bytes,
    };
    if let Some(v) = &mut replacements.video {
        let codec = replace::validate(v, limits).map_err(iso)?;
        if let Some(cadence) = video_cadence
            && (cadence.stream_index != v.stream_index
                || codec != replace::EntryCodec::H264
                || options.doc_type != DocType::Matroska)
        {
            return Err(unsupported(
                "video cadence needs its selected AVC replacement in Matroska",
            ));
        }
    } else if video_cadence.is_some() {
        return Err(unsupported("video cadence needs an AVC replacement"));
    }
    if let Some(a) = &mut replacements.audio {
        if replace::validate_audio(a, limits).map_err(iso)? == replace::EntryCodec::Pcm {
            return Err(unsupported("a PCM replacement in Matroska output"));
        }
    }
    let mut replacement_headers = Vec::new();
    if let Some(v) = &replacements.video {
        metadata.track(v.sample_entry.len(), 3, 0, 0)?;
        replacement_headers.push(source::Replaced {
            index: v.stream_index,
            header: config::replacement(v.sample_entry, false, options.unknown_shape)?,
            turned: v.rotation == crate::Rotation::Applied,
        });
    }
    if let Some(a) = &replacements.audio {
        if replacement_headers
            .iter()
            .any(|replaced| replaced.index == a.stream_index)
        {
            return Err(unsupported("one stream cannot have two replacements"));
        }
        metadata.track(a.sample_entry.len(), 3, 0, 0)?;
        replacement_headers.push(source::Replaced {
            index: a.stream_index,
            header: config::entry(a.sample_entry, true)?,
            turned: false,
        });
    }
    let mut held = Held::default();
    let mut tracks = if options.matroska_source {
        source::matroska(
            &mut source,
            options,
            mkv_limits,
            &replacement_headers,
            &mut held,
            &mut metadata,
        )?
    } else {
        source::isobmff(
            &mut source,
            source::IsoOptions {
                output: options,
                preserve_opus_edit: video_cadence.is_some(),
                leave_out_early: (replacements.video.as_ref())
                    .is_some_and(|video| video.clock.is_some()),
            },
            limits,
            mkv_limits,
            &replacement_headers,
            &mut held,
            &mut metadata,
        )?
    };
    if replacement_headers
        .iter()
        .any(|replaced| !tracks.iter().any(|t| t.index == replaced.index))
    {
        return Err(unsupported(
            "a replacement names an unselected source stream",
        ));
    }
    for t in &mut tracks {
        if let Some(v) = &replacements.video
            && v.stream_index == t.index
        {
            if let Some(clock) = v.clock {
                t.time_base = Rational::new(1, u64::from(clock.num)).ok_or_else(overflow)?;
                if !options.matroska_source {
                    t.offset = Rational::from_int(0);
                }
            }
            if v.clock.is_none() {
                let second = u64::try_from(t.time_base.num)
                    .ok()
                    .and_then(|num| num.checked_mul(1_000_000_000))
                    .ok_or_else(overflow)?;
                let origin = v.origin_ns * i128::from(t.time_base.den);
                let from = Rational::new(-origin, second)
                    .and_then(|origin| t.offset.checked_add(origin))
                    .ok_or_else(overflow)?;
                // The origin is rounded, which can put it past the first frame.
                let first = v.samples.iter().map(|sample| sample.presentation_time);
                let first = i128::from(first.min().unwrap_or(0));
                let starts = Rational::from_int(first).checked_add(from);
                let early = origin > 0 && starts.ok_or_else(overflow)?.num < 0;
                t.offset = if early {
                    Rational::from_int(-first)
                } else {
                    from
                };
            }
            let mut offset = 0u64;
            for (sample, duration) in replace::durations(v.samples, v.last_duration) {
                let pts = t.presentation_ns(sample.presentation_time)?;
                held.packets(1, mkv_limits)?;
                t.packets.push(Stored {
                    packet: Packet {
                        track: 0,
                        pts_ns: output_pts(pts, t.header.codec_delay_ns)?,
                        duration_ns: Some(media_ns(i128::from(duration), t.time_base)? as u64),
                        size: u64::from(sample.size),
                        keyframe: sample.sync,
                        invisible: false,
                        discard_padding_ns: None,
                    },
                    dts_ns: t.presentation_ns(sample.decode_time)?,
                    offset,
                });
                offset = offset
                    .checked_add(u64::from(sample.size))
                    .ok_or_else(overflow)?;
            }
            if let Some(cadence) = video_cadence {
                let mut presented: Vec<_> = t.packets.iter().map(|p| p.packet.pts_ns).collect();
                presented.sort_unstable();
                if presented.windows(2).any(|w| match w {
                    [a, b] => a >= b,
                    _ => true,
                }) {
                    return Err(unsupported(
                        "video cadence needs distinct millisecond timestamps",
                    ));
                }
                t.header.default_duration_ns = Some(cadence.default_duration_ns);
                let durations = v.clock.map_or(&[][..], |clock| clock.durations);
                let frame = v.clock.map_or(0, |clock| clock.den);
                for (i, packet) in t.packets.iter_mut().enumerate() {
                    let longer = durations.get(i).filter(|own| **own != frame);
                    packet.packet.duration_ns = match longer {
                        Some(own) => {
                            let ns = media_ns(i128::from(*own), t.time_base)?;
                            let ns = milliseconds(ns)?;
                            Some(u64::try_from(ns).map_err(|_| overflow())?)
                        }
                        None => None,
                    };
                }
            } else if options.frame_rate.is_some() {
                t.state_frame_duration(options.frame_rate);
            } else {
                let mut times: Vec<_> = t.packets.iter().map(|s| s.packet.pts_ns).collect();
                times.sort_unstable();
                t.header.default_duration_ns = equal_step(&times);
            }
            t.prefix.clear();
        }
        if let Some(a) = &replacements.audio
            && a.stream_index == t.index
        {
            config::set_delay(&mut t.header, u64::from(a.priming), a.timescale)?;
            let end = u64::from(a.priming)
                .checked_add(a.presented)
                .ok_or_else(overflow)?;
            let mut time = 0u64;
            let mut offset = 0u64;
            for (index, sample) in a.samples.iter().enumerate() {
                if time >= end {
                    break;
                }
                let packet_end = time
                    .checked_add(u64::from(sample.duration))
                    .ok_or_else(overflow)?;
                let pts = ns(
                    i128::from(time) + i128::from(a.start) - i128::from(a.priming),
                    u64::from(a.timescale),
                )?;
                let padding = packet_end
                    .saturating_sub(end)
                    .min(u64::from(sample.duration));
                let ticks = if index + 1 == a.samples.len() {
                    sample.duration
                } else {
                    a.sample_ticks
                };
                held.packets(1, mkv_limits)?;
                t.packets.push(Stored {
                    packet: Packet {
                        track: 0,
                        pts_ns: output_pts(pts, t.header.codec_delay_ns)?,
                        duration_ns: Some(ns_u(u64::from(ticks), u64::from(a.timescale))?),
                        size: u64::from(sample.size),
                        keyframe: true,
                        invisible: false,
                        discard_padding_ns: (padding != 0)
                            .then(|| ns(i128::from(padding), u64::from(a.timescale)))
                            .transpose()?,
                    },
                    dts_ns: pts,
                    offset,
                });
                time = packet_end;
                offset = offset
                    .checked_add(u64::from(sample.size))
                    .ok_or_else(overflow)?;
            }
            t.prefix.clear();
        }
    }
    let origin = origin_ticks(options.origin, Rational::from_int(1_000_000_000))?;
    for (index, t) in tracks.iter_mut().enumerate() {
        // The earliest time that a block of the first cluster can state. A
        // packet that only the origin moves before it stays there.
        let earliest = i128::from(i16::MIN) * 1_000_000 - i128::from(t.header.codec_delay_ns);
        for packet in &mut t.packets {
            let pts = i128::from(packet.packet.pts_ns);
            if t.data == Data::Source
                && pts < earliest
                && pts + i128::from(origin) >= earliest - 1_000_000
            {
                packet.packet.pts_ns = i64::try_from(earliest).map_err(|_| overflow())?;
            }
            packet.packet.track = index;
        }
        t.packets.shrink_to_fit();
    }
    let mut queues: Vec<_> = tracks
        .iter_mut()
        .map(|t| std::mem::take(&mut t.packets).into_iter().peekable())
        .collect();
    let key = |s: &Stored| -> Result<i128, Error> {
        Ok(if options.doc_type == DocType::Webm {
            i128::from(s.packet.pts_ns)
                + i128::from(
                    tracks
                        .get(s.packet.track)
                        .ok_or_else(overflow)?
                        .header
                        .codec_delay_ns,
                )
        } else {
            i128::from(s.dts_ns)
        })
    };
    let mut heads = BTreeSet::new();
    for (index, queue) in queues.iter_mut().enumerate() {
        if let Some(s) = queue.peek() {
            heads.insert((key(s)?, index));
        }
    }
    let mut packets = Vec::with_capacity(held.packets);
    let mut offsets = Vec::with_capacity(held.packets);
    while let Some((_, index)) = heads.pop_first() {
        let queue = queues.get_mut(index).ok_or_else(overflow)?;
        let next = queue.next().ok_or_else(overflow)?;
        packets.push(next.packet);
        offsets.push(next.offset);
        if let Some(s) = queue.peek() {
            heads.insert((key(s)?, index));
        }
    }
    drop(queues);
    let summaries: Vec<_> = tracks
        .iter()
        .map(|t| OutputTrack {
            stream_index: t.index,
            codec: coreav_mkv::Codec::from_codec_id(t.header.codec.as_str()),
            replaced: t.data != Data::Source,
        })
        .collect();
    let (mut headers, places): (Vec<_>, Vec<_>) = tracks
        .into_iter()
        .map(|t| (t.header, (t.data, t.prefix)))
        .unzip();
    for (header, track) in headers.iter_mut().zip(&summaries) {
        let source = options.metadata.filter(|_| !track.replaced);
        let source = source.and_then(|source| source.streams.get(track.stream_index));
        if let Media::Video {
            width,
            height,
            display,
            ..
        } = &mut header.media
        {
            if let Some(source) = source {
                (*width, *height) = source.size.unwrap_or((*width, *height));
                // A shape past 64 bits leaves what the container states.
                *display = config::shown(source.shape, (*width, *height)).unwrap_or(*display);
            }
            if options.doc_type == DocType::Webm {
                *display = config::in_pixels(*display, (*width, *height));
            }
        }
    }
    let (mut metadata, left_out) = options.metadata.as_ref().map_or_else(
        || Ok(Default::default()),
        |source| {
            let doc_type = options.doc_type;
            describe(
                source,
                &summaries,
                options.encoders,
                &mut headers,
                &packets,
                doc_type,
                mkv_limits,
            )
        },
    )?;
    if replacements
        .video
        .as_ref()
        .is_some_and(|v| v.clock.is_some())
    {
        metadata.duration_ns = whole_end(&headers, &packets, |index| {
            let packet = packets.get(index).ok_or_else(overflow)?;
            let offset = *offsets.get(index).ok_or_else(overflow)?;
            let (_, prefix) = places.get(packet.track).ok_or_else(overflow)?;
            let size = usize::try_from(packet.size.min(HEAD)).map_err(|_| overflow())?;
            let mut head = prefix.clone();
            let kept = head.len();
            head.resize(size.max(kept), 0);
            let rest = head.get_mut(kept..).unwrap_or_default();
            source.read_exact_at(offset, rest).map_err(iso)?;
            Ok(head)
        })?;
    }
    let plan = coreav_mkv::write::plan_with_metadata(
        &headers,
        &packets,
        Options {
            doc_type: options.doc_type,
            ..Options::default()
        },
        &metadata,
        &with_room_for(&metadata, &headers, mkv_limits),
    )?;
    let mut buffer = [0u8; 65536];
    let bytes_written = plan.write(out, |index, out| {
        let packet = packets.get(index).ok_or_else(overflow)?;
        let mut offset = *offsets.get(index).ok_or_else(overflow)?;
        let (data, prefix) = places.get(packet.track).ok_or_else(overflow)?;
        out.write_all(prefix).map_err(|e| Error::Io(e.kind()))?;
        let mut left = packet
            .size
            .checked_sub(prefix.len() as u64)
            .ok_or_else(overflow)?;
        while left > 0 {
            let size = usize::try_from(left.min(buffer.len() as u64)).map_err(|_| overflow())?;
            let bytes = buffer.get_mut(..size).ok_or_else(overflow)?;
            match data {
                Data::Source => source.read_exact_at(offset, bytes).map_err(iso)?,
                Data::Video => replacements
                    .video
                    .as_mut()
                    .ok_or_else(overflow)?
                    .data
                    .read_exact_at(offset, bytes)
                    .map_err(iso)?,
                Data::Audio => replacements
                    .audio
                    .as_mut()
                    .ok_or_else(overflow)?
                    .data
                    .read_exact_at(offset, bytes)
                    .map_err(iso)?,
            }
            out.write_all(bytes).map_err(|e| Error::Io(e.kind()))?;
            left -= size as u64;
            offset = offset.checked_add(size as u64).ok_or_else(overflow)?;
        }
        Ok(())
    })?;
    Ok(OutputSummary {
        bytes_written,
        tracks: summaries,
        left_out,
        replaced_texts: options.metadata.map_or(0, |source| {
            metadata.replaced_texts(&headers, &source.replaced_texts)
        }),
    })
}

/// The first bytes of a packet, which hold what tells its samples.
const HEAD: u64 = 16;

/// The end of the last packet as FFmpeg counts it: from block times, which
/// include the codec's delay, and durations without padding, each rounded to a
/// millisecond. `head` reads the first bytes of a copied packet.
fn whole_end(
    headers: &[Track],
    packets: &[Packet],
    mut head: impl FnMut(usize) -> Result<Vec<u8>, Error>,
) -> Result<Option<u64>, Error> {
    let end_of = |packet: &Packet, header: &Track, duration: u64| {
        let whole = |ns: Option<i64>| ns.ok_or_else(overflow).and_then(milliseconds);
        let delay = i64::try_from(header.codec_delay_ns).ok();
        let start = whole(delay.and_then(|delay| packet.pts_ns.checked_add(delay)))?;
        let padding = packet.discard_padding_ns.unwrap_or(0).max(0);
        let shown = i64::try_from(duration).ok();
        let shown = whole(shown.and_then(|duration| duration.checked_sub(padding)))?;
        start.checked_add(shown).ok_or_else(overflow)
    };
    let mut end = 0;
    // The last two packets of each track that states no durations.
    let mut unstated: Vec<Option<(Option<usize>, usize)>> = vec![None; headers.len()];
    for (index, packet) in packets.iter().enumerate() {
        let header = headers.get(packet.track).ok_or_else(overflow)?;
        let stated = packet.duration_ns.or(header.default_duration_ns);
        if let Some(duration) = stated.or_else(|| aac_frame_ns(header)) {
            end = end.max(end_of(packet, header, duration)?);
        } else {
            let last = unstated.get_mut(packet.track).ok_or_else(overflow)?;
            *last = Some((last.map(|(_, before)| before), index));
        }
    }
    for (header, last) in headers.iter().zip(unstated) {
        let Some((before, last)) = last else {
            continue;
        };
        let packet = packets.get(last).ok_or_else(overflow)?;
        let before = before.map(&mut head).transpose()?;
        let Some(duration) = packet_ns(header, before.as_deref(), &head(last)?) else {
            return Ok(None);
        };
        end = end.max(end_of(packet, header, duration)?);
    }
    Ok(u64::try_from(end).ok())
}

/// How long an Opus, Vorbis or FLAC packet lasts, in whole milliseconds as
/// FFmpeg reads it from Matroska. A Vorbis packet's length depends on the one
/// `before` it.
fn packet_ns(header: &Track, before: Option<&[u8]>, packet: &[u8]) -> Option<u64> {
    let Media::Audio { sample_rate, .. } = header.media else {
        return None;
    };
    let (samples, rate) = match header.codec {
        CodecId::Opus => (samples::opus_samples(packet)?, 48_000),
        CodecId::Flac => (samples::flac_samples(packet)?, sample_rate),
        CodecId::Vorbis => {
            let vorbis = samples::vorbis(&header.private)?;
            let block = vorbis.blocksize(packet)?;
            let before = before.and_then(|before| vorbis.blocksize(before));
            (before.unwrap_or(block) / 4 + block / 4, sample_rate)
        }
        _ => return None,
    };
    let milliseconds = (u64::from(samples) * 1_000).checked_div(rate.into())?;
    Some(milliseconds * 1_000_000)
}

/// How long a frame of an AAC track lasts, from its configuration.
fn aac_frame_ns(header: &Track) -> Option<u64> {
    let Media::Audio { sample_rate, .. } = header.media else {
        return None;
    };
    if header.codec != CodecId::Aac {
        return None;
    }
    crate::matroska::aac_frame_length(Some(&header.private))
        .checked_mul(1_000_000_000)?
        .checked_div(u64::from(sample_rate))
}

/// The source's tags, chapters and flags as the pinned FFmpeg copies them, and
/// how many tags and chapters did not fit. A stream's title is its track's
/// name, and each track states its own end. Where that is not known, a
/// source's `DURATION` stays.
///
/// FFmpeg also copies what the source says of the encoding of a stream that is
/// encoded again; that is left out here, as it is false for the output. So is a
/// title that makes its element larger than readers with these limits take,
/// where a stream is encoded.
fn describe(
    source: &SourceMetadata,
    outputs: &[OutputTrack],
    encoders: &[(usize, String)],
    headers: &mut [Track],
    packets: &[Packet],
    doc_type: DocType,
    limits: &coreav_mkv::Limits,
) -> Result<(Metadata, usize), Error> {
    set_flags(source, outputs, headers);
    let (chapters, titles_left_out) =
        fitting_chapters(&source.chapters, doc_type, limits.max_element_bytes);
    let chapters_left_out = source.chapters.len().saturating_sub(chapters.len());
    let streams = outputs.iter().map(|output| {
        let stream = source.streams.get(output.stream_index);
        stream.map_or(&[][..], |s| &s.tags)
    });
    let sections: Vec<_> = std::iter::once(&source.tags[..])
        .chain(streams)
        .map(Section::whole)
        .chain(chapters.iter().copied())
        .collect();
    let used = headers.iter().map(|header| {
        let private = header.private.len();
        let name = header.name.as_ref().map_or(0, String::len);
        (private + name) as u64 + TRACK_CHARGE
    });
    let used = used.sum::<u64>() + chapters.len() as u64 * CHAPTER_CHARGE;
    let left = limits.max_retained_bytes.saturating_sub(used);
    let kept = fitting(&sections, left);
    let tags: usize = sections.iter().map(|section| section.tags().count()).sum();
    let kept_tags = kept.iter().map(Vec::len).sum();
    let left_out_count = chapters_left_out + titles_left_out + tags.saturating_sub(kept_tags);
    let mut kept = kept.into_iter();
    let left_out = [
        "CREATION_TIME",
        "ENCODER",
        "DURATION",
        "ENCODING_TOOL",
        "STEREO_MODE",
    ];
    let encoded = outputs.iter().any(|output| output.replaced);
    let sounds = (headers.iter().zip(outputs))
        .filter(|(header, _)| matches!(header.media, Media::Audio { .. }));
    let mut sounds = sounds.map(|(_, output)| !output.replaced).peekable();
    let sound_copied = sounds.peek().is_some() && sounds.all(|copied| copied);
    let mut file = kept.next().unwrap_or_default();
    file.retain(|(key, _)| {
        !(encoded && describes_encoding(key)) || describes_sound(key.as_bytes()) && sound_copied
    });
    let (mut title, mut out) = source_tags(Target::File, file, &left_out);
    let mut lasts = vec![None; headers.len()];
    let mut ends = vec![0; headers.len()];
    for packet in packets {
        let track = packet.track;
        let header = headers.get(track).ok_or_else(overflow)?;
        let (delay, default) = (header.codec_delay_ns, header.default_duration_ns);
        let last = lasts.get_mut(track).ok_or_else(overflow)?;
        let duration = packet.duration_ns.or(default);
        *last = (*last).max(Some((packet.pts_ns, duration)));
        let shown = i128::from(duration.unwrap_or(0))
            - i128::from(packet.discard_padding_ns.unwrap_or(0).max(0));
        let end = ends.get_mut(track).ok_or_else(overflow)?;
        *end = (i128::from(packet.pts_ns) + i128::from(delay) + shown).max(*end);
    }
    let tracks = sections.iter().skip(1).zip(kept.by_ref()).zip(outputs);
    for (index, (header, ((source, mut kept), output))) in
        headers.iter_mut().zip(tracks).enumerate()
    {
        let mut left_out = vec!["CREATION_TIME", "STEREO_MODE"];
        if output.replaced {
            kept.retain(|(key, _)| !describes_encoding(key));
            let mut encoders = encoders.iter();
            let encoder = encoders.find(|(stream, _)| *stream == output.stream_index);
            out.extend(encoder.map(|(_, encoder)| Tag {
                target: Target::Track(index),
                name: "ENCODER".to_owned(),
                language: None,
                value: encoder.clone(),
            }));
        }
        let mut duration = None;
        if let (Some(Some((_, Some(_)))), Some(end)) = (lasts.get(index), ends.get(index)) {
            let end = u64::try_from((end + 500_000) / 1_000_000).map_err(|_| overflow())?;
            left_out.push("DURATION");
            duration = Some(duration_tag(index, end));
        }
        let mut languages = source.tags();
        match languages.find(|(key, _)| key.eq_ignore_ascii_case("language")) {
            None => "und".clone_into(&mut header.language),
            Some((key, language)) if key == "language" => {
                left_out.push("LANGUAGE");
                // The writer takes the source's own otherwise, or refuses it.
                if language.len() == 3 && language.bytes().all(|b| b.is_ascii_lowercase()) {
                    header.language.clone_from(language);
                }
            }
            // A Matroska tag of that name, which hides the track's language
            // in the source's tags.
            Some(_) => {}
        }
        let (name, tags) = source_tags(Target::Track(index), kept, &left_out);
        header.name = name.or(header.name.take());
        out.extend(tags);
        out.extend(duration);
    }
    let mut left_out_count = left_out_count;
    if encoded {
        let room = limits.max_element_bytes.saturating_sub(HEADER_BYTES);
        let names = headers.iter_mut();
        let names = names.map(|header| (header.private.len(), &mut header.name));
        for (private, name) in names.chain([(0, &mut title)]) {
            let bytes = name.as_ref().map_or(0, String::len) as u64;
            if bytes > 0 && bytes + private as u64 > room {
                *name = None;
                left_out_count += 1;
            }
        }
    }
    // The container has no number 0, and an MP4 source counts from it.
    let chapters = source.chapters.iter().zip(kept);
    let counted = chapters.clone().any(|(chapter, _)| chapter.id == 0);
    let chapters = chapters.enumerate();
    let chapters = chapters.map(|(index, (chapter, kept))| {
        let left_out = ["CREATION_TIME", "DURATION", "ENCODING_TOOL", "STEREO_MODE"];
        let (title, tags) = source_tags(Target::Chapter(index), kept, &left_out);
        out.extend(tags);
        Chapter {
            uid: if counted {
                index as u64 + 1
            } else {
                chapter.id
            },
            start_ns: chapter.start_ns,
            end_ns: chapter.end_ns,
            title,
        }
    });
    let chapters = chapters.collect();
    let metadata = Metadata {
        title,
        tags: out,
        chapters,
        duration_ns: None,
    };
    Ok((metadata, left_out_count))
}

/// The most that an `Info` or a `TrackEntry` takes besides its title and the
/// codec's private data.
const HEADER_BYTES: u64 = 1024;

/// The flags of each track. Of several tracks of a kind, the first is the
/// default where the source names none, as in the pinned FFmpeg.
fn set_flags(source: &SourceMetadata, outputs: &[OutputTrack], headers: &mut [Track]) {
    for (header, output) in headers.iter_mut().zip(outputs) {
        if let Some(stream) = source.streams.get(output.stream_index) {
            header.flags = stream.flags;
        }
    }
    for video in [true, false] {
        let cover = |output: &OutputTrack| {
            let stream = source.streams.get(output.stream_index);
            stream.is_some_and(|stream| stream.cover.is_some())
        };
        let of_kind = |(header, output): &(&mut Track, &OutputTrack)| {
            matches!(header.media, Media::Video { .. }) == video && !cover(output)
        };
        let kind = headers.iter_mut().zip(outputs).filter(of_kind);
        let mut kind: Vec<_> = kind.map(|(header, _)| header).collect();
        if kind.len() > 1 && kind.iter().all(|header| !header.flags.default) {
            if let Some(first) = kind.first_mut() {
                first.flags.default = true;
            }
        }
    }
}

/// The tags of one part of the output.
#[derive(Clone, Copy)]
struct Section<'a> {
    tags: [&'a [(String, String)]; 2],
    /// Whether the title among them is written, and whether the others are.
    title: bool,
    others: bool,
}

impl<'a> Section<'a> {
    fn whole(tags: &'a [(String, String)]) -> Self {
        Self {
            tags: [tags, &[]],
            title: true,
            others: true,
        }
    }

    fn tags(self) -> impl Iterator<Item = &'a (String, String)> {
        let written = move |(key, _): &&(String, String)| {
            if is_title(key) {
                self.title
            } else {
                self.others
            }
        };
        self.tags.into_iter().flatten().filter(written)
    }
}

fn is_title(key: &str) -> bool {
    key.eq_ignore_ascii_case("title")
}

/// The tags of the chapters that fit in one edition of `max` bytes, the most
/// that a reader takes, and how many titles do not. A chapter past the last
/// title that fits has none. WebM has no tags of a chapter besides the title.
fn fitting_chapters(
    chapters: &[SourceChapter],
    doc_type: DocType,
    max: u64,
) -> (Vec<Section<'_>>, usize) {
    let fits = usize::try_from(max / ATOM_BYTES).unwrap_or(usize::MAX);
    let count = chapters.len().min(fits);
    let mut left = max.saturating_sub(count as u64 * ATOM_BYTES);
    let mut left_out = 0;
    let sections = chapters.iter().take(count).map(|chapter| {
        let shared = chapter.shared_tags.as_deref();
        let tags = [&chapter.tags[..], shared.map_or(&[], Vec::as_slice)];
        let titles = tags.into_iter().flatten().filter(|(key, _)| is_title(key));
        let bytes = titles.map(|(_, title)| title.len() as u64).sum();
        let rest = left.checked_sub(bytes);
        left = rest.unwrap_or(0);
        left_out += usize::from(rest.is_none());
        Section {
            tags,
            title: rest.is_some(),
            others: doc_type == DocType::Matroska,
        }
    });
    (sections.collect(), left_out)
}

/// What one tag counts besides its text, and a track besides its codec private
/// data and name. A reader takes an element of a long `Tag` for each 128 bytes
/// of its limit, and a tag has up to four.
const TAG_CHARGE: u64 = 4 * 128;
const TRACK_CHARGE: u64 = 1_024;

/// The most that a chapter takes in its edition besides its title, and what it
/// counts besides its tags.
const ATOM_BYTES: u64 = 64;
const CHAPTER_CHARGE: u64 = 512;

/// The tags of each section that fit in `left` bytes together: those of up to
/// 1 MiB first, then the longer ones, each in order until one does not fit. A
/// stream selected again repeats its tags, so a source within the reader's
/// limits can go past them here.
fn fitting<'a>(sections: &[Section<'a>], mut left: u64) -> Vec<Vec<&'a (String, String)>> {
    let text = |(key, value): &(String, String)| (key.len() + value.len()) as u64;
    let is_long = |tag: &(String, String)| text(tag) > 1 << 20;
    let (mut short, mut long) = (0usize, 0usize);
    for (class, count) in [(false, &mut short), (true, &mut long)] {
        let mut tags = sections.iter().copied().flat_map(Section::tags);
        let all = tags.all(|tag| {
            if is_long(tag) != class {
                return true;
            }
            let Some(rest) = left.checked_sub(text(tag) + TAG_CHARGE) else {
                return false;
            };
            left = rest;
            *count += 1;
            true
        });
        if !all {
            break;
        }
    }
    let sections = sections.iter().map(|section| {
        let mut tags = Vec::new();
        for tag in section.tags() {
            let count = if is_long(tag) { &mut long } else { &mut short };
            if *count > 0 {
                *count -= 1;
                tags.push(tag);
            } else if short + long == 0 {
                break;
            }
        }
        tags
    });
    sections.collect()
}

/// `limits` with room for the titles and the tags of one element, which
/// [`fitting`] bounds.
fn with_room_for(
    metadata: &Metadata,
    headers: &[Track],
    limits: &coreav_mkv::Limits,
) -> coreav_mkv::Limits {
    let names = headers.iter().map(|header| &header.name);
    let titles = names.chain([&metadata.title]).flatten().map(String::len);
    let tags = metadata.tags.iter().flat_map(|tag| {
        let language = tag.language.as_ref().map_or(0, String::len);
        [tag.name.len(), tag.value.len(), language]
    });
    let room: u64 = titles.chain(tags).map(|bytes| bytes as u64 + 64).sum();
    coreav_mkv::Limits {
        max_element_bytes: limits.max_element_bytes.saturating_add(room),
        max_retained_bytes: limits.max_retained_bytes.saturating_add(room),
        ..*limits
    }
}

/// Whether `ticks` is `length / steps` ticks, or that rounded up or down where
/// it is no whole number.
fn rounded(ticks: i128, length: i128, steps: i128) -> bool {
    (ticks * steps - length).abs() < steps
}

/// The step between presentation times that are all equally far apart.
fn equal_step(times: &[i64]) -> Option<u64> {
    let mut steps = times.windows(2).map(|pair| match pair {
        [a, b] => b.checked_sub(*a),
        _ => None,
    });
    let step = steps.next()?.filter(|step| *step > 0)?;
    steps
        .all(|other| other == Some(step))
        .then_some(step as u64)
}

/// States the frame duration of a video track whose frames are evenly spaced:
/// exactly where the clock of `time_base` can hold their duration, otherwise
/// up to its rounding, from 10 ticks a frame. A 90 kHz clock has 23.976
/// frames a second 3,753 or 3,754 ticks apart. `packets` are the track's in
/// decode order, each with its decode time in nanoseconds. The presentation
/// times are rounded to milliseconds already, so the decode times give the
/// step: with the last frame's duration as FFmpeg averages them, or without
/// it where that frame lasts longer or shorter than the others. A known `rate`
/// comes first, in a clock of any resolution, if every frame is in its place
/// up to the clock's rounding; frames that don't keep to it and are even in
/// milliseconds get that step. So do frames that are even only in
/// milliseconds, and they keep their own durations where those differ.
/// Without a known rate, frames may be missing between the presentation times:
/// a cut that copies packets ends without some of its last B pictures. These
/// would be decoded next, so none of them is shown before that time, and the
/// last packet lasts one step too: a real gap follows a longer one. With a
/// known rate, no step below a millisecond is stated, which readers of a
/// clock in milliseconds would round to nothing, and the last frame shown
/// keeps its own duration, which ends the file. Without `average` only the
/// known rate is stated. A track that states no duration leaves its packets'
/// as they are.
pub fn state_frame_duration<'a>(
    track: &mut Track,
    time_base: Rational,
    rate: Option<(u32, u32)>,
    average: bool,
    packets: impl IntoIterator<Item = (&'a mut Packet, i64)>,
) {
    const SECOND: i128 = 1_000_000_000;
    if !matches!(track.media, Media::Video { .. }) {
        return;
    }
    let mut packets: Vec<_> = packets.into_iter().collect();
    let mut times: Vec<_> = packets.iter().map(|(packet, _)| packet.pts_ns).collect();
    times.sort_unstable();
    let frame = rate
        .filter(|(frames, _)| *frames > 0)
        .map(|(frames, seconds)| u64::from(seconds) * 1_000_000_000 / u64::from(frames));
    let equal = equal_step(&times).filter(|step| average || Some(*step) == frame);
    track.default_duration_ns = equal;
    let (num, den) = (time_base.num, i128::from(time_base.den));
    let ticks = |ns: i64| (i128::from(ns) * den + num * SECOND / 2).div_euclid(num * SECOND);
    let (Some((_, first)), Some((last, last_dts))) = (packets.first(), packets.last()) else {
        return;
    };
    let (first, steps) = (ticks(*first), packets.len() as i128 - 1);
    let length = ticks(*last_dts) - first;
    let own = last.duration_ns.and_then(|d| i64::try_from(d).ok());
    let whole = own.map(|own| (length + ticks(own), steps + 1));
    let places: Vec<_> = packets.iter().map(|(_, dts)| ticks(*dts) - first).collect();
    let even = |&(length, steps): &(i128, i128)| {
        length > 0
            && places
                .iter()
                .zip(0..)
                .all(|(at, n)| rounded(*at, length * n, steps))
            && places
                .windows(2)
                .all(|pair| matches!(pair, [a, b] if rounded(b - a, length, steps)))
    };
    let known = rate
        .filter(|(frames, _)| *frames > 0 && num <= SECOND)
        .map(|(frames, seconds)| (i128::from(seconds) * den, i128::from(frames) * num));
    let averaged = whole.into_iter().chain([(length, steps)]);
    let mut averaged = averaged
        .filter(|(length, steps)| *steps > 0 && (*length >= 10 * steps || length % steps == 0));
    let known = known.filter(even);
    let average = average && times.len() > 1 && (rate.is_none() || equal.is_none());
    let averaged = || averaged.find(even).filter(|_| average);
    let Some((length, steps)) = known.or_else(averaged) else {
        return;
    };
    let step = length * num * SECOND / (steps * den);
    let tick = i128::from(length >= 10 * steps) * num * SECOND / den + 1;
    if step == 0 || rate.is_some() && step < 1_000_000 {
        return;
    }
    let start = times.first().map_or(0, |start| i128::from(*start));
    let slack = (tick + 1_000_000).min(step / 2);
    let gaps = rate.is_none()
        && (tick + 1_000_000) * 2 < step
        && steps == i128::try_from(packets.len()).unwrap_or(0);
    // A missing frame is decoded after the last packet, so not shown before.
    let missing = i128::from(*last_dts) - start + step - slack;
    let mut next = 0;
    let presented = times.iter().all(|time| {
        let time = i128::from(*time) - start;
        let at = |place: i128| Some(length.checked_mul(place * num * SECOND)? / (steps * den));
        if gaps && at(next).is_some_and(|place| place >= missing) {
            let steps = (time + slack).checked_mul(steps * den);
            next = next.max(steps.map_or(0, |steps| steps / (length * num * SECOND)));
        }
        let place = at(next);
        next += 1;
        place.is_some_and(|place| (time - place).abs() <= slack)
    });
    let Some(step) = u64::try_from(step).ok().filter(|_| presented) else {
        return;
    };
    track.default_duration_ns = Some(step);
    let last = times.last().filter(|_| rate.is_some());
    for (packet, _) in &mut packets {
        let own = packet.duration_ns.and_then(|own| i64::try_from(own).ok());
        if Some(&packet.pts_ns) != last && own.is_some_and(|own| rounded(ticks(own), length, steps))
        {
            packet.duration_ns = Some(step);
        }
    }
}

fn ns(value: i128, scale: u64) -> Result<i64, Error> {
    if scale == 0 {
        return Err(unsupported("zero media timescale"));
    }
    i64::try_from(
        (value.checked_mul(1_000_000_000).ok_or_else(overflow)? + i128::from(scale / 2))
            .div_euclid(i128::from(scale)),
    )
    .map_err(|_| overflow())
}
fn ns_u(value: u64, scale: u64) -> Result<u64, Error> {
    u64::try_from(ns(i128::from(value), scale)?).map_err(|_| overflow())
}
fn media_ns(value: i128, base: Rational) -> Result<i64, Error> {
    ns(value.checked_mul(base.num).ok_or_else(overflow)?, base.den)
}
fn milliseconds(value: i64) -> Result<i64, Error> {
    let magnitude = i128::from(value).abs();
    let rounded = (magnitude + 500_000) / 1_000_000 * 1_000_000;
    i64::try_from(if value < 0 { -rounded } else { rounded }).map_err(|_| overflow())
}
/// `time` seconds in ticks of `1 / rate` seconds, to the nearest.
fn origin_ticks(time: Rational, rate: Rational) -> Result<i64, Error> {
    let ticks = time.num.checked_mul(rate.num).and_then(|num| {
        let den = time.den.checked_mul(rate.den)?;
        Rational::new(num, den)
    });
    ticks
        .and_then(|ticks| i64::try_from(ticks.round()).ok())
        .ok_or_else(overflow)
}

fn output_pts(value: i64, delay: u64) -> Result<i64, Error> {
    let delay = i64::try_from(delay).map_err(|_| overflow())?;
    milliseconds(value)?
        .checked_add(milliseconds(delay)?)
        .and_then(|v| v.checked_sub(delay))
        .ok_or_else(overflow)
}
impl InputTrack {
    fn state_frame_duration(&mut self, rate: Option<(u32, u32)>) {
        let packets = self.packets.iter_mut().map(|s| (&mut s.packet, s.dts_ns));
        state_frame_duration(&mut self.header, self.time_base, rate, true, packets);
    }

    fn presentation_ns(&self, value: i64) -> Result<i64, Error> {
        let shifted = Rational::from_int(i128::from(value))
            .checked_add(self.offset)
            .ok_or_else(overflow)?;
        ns(
            shifted
                .num
                .checked_mul(self.time_base.num)
                .ok_or_else(overflow)?,
            shifted
                .den
                .checked_mul(self.time_base.den)
                .ok_or_else(overflow)?,
        )
    }
}
fn overflow() -> Error {
    Error::Overflow { offset: 0 }
}
fn unsupported(reason: &'static str) -> Error {
    Error::Unsupported { reason }
}
fn iso(error: coreav_isobmff::Error) -> Error {
    match error {
        coreav_isobmff::Error::Unsupported { reason } => unsupported(reason),
        other => other.into(),
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn retained_metadata_is_charged_at_the_boundary_before_copying() {
        let mut budget = MetadataBudget {
            used: 0,
            limit: 4096 + 3 + 4096 + 256,
        };
        assert!(budget.track(4096, 3, 4096, 0).is_ok());
        assert_eq!(budget.used, budget.limit);
        assert!(matches!(
            budget.charge(1),
            Err(Error::LimitExceeded {
                limit: coreav_mkv::LimitKind::RetainedBytes,
                ..
            })
        ));
        assert_eq!(budget.used, budget.limit);
    }
}
