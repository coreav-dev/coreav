//! The replaced-stream remux (`docs/design/remux.md`, "Replaced streams"):
//! the caller's description of the samples that take the place of one
//! source video stream ([`Replacement`]) and of one source audio stream
//! ([`AudioReplacement`]), and their validation. The remuxes themselves are
//! [`crate::remux_mp4_replacing`] and [`crate::remux_matroska_replacing`].

use coreav_isobmff::{Error, FourCc, LimitKind, Limits, Source};

use crate::mux::{Edit, Muxer, RawBox, Sample};

/// One sample of a [`Replacement`], in decode order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplacementSample {
    /// Size in bytes. The sample's bytes follow the previous sample's in
    /// [`Replacement::data`], the first at offset 0.
    pub size: u32,
    /// Sync sample (`stss`): for H.264, an IDR access unit.
    pub sync: bool,
    /// Decode time, in the units and on the timeline of the replaced
    /// stream's own timestamps (see [`Replacement`]). Strictly increasing
    /// from sample to sample; may be negative.
    pub decode_time: i64,
    /// Presentation (composition) time, in the same units and on the same
    /// timeline; at least `decode_time`.
    pub presentation_time: i64,
}

/// What the output states of the rotation of a replaced video stream, which is
/// the source's matrix or Matroska projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    /// The source's. A translation in its matrix follows a new size, or the
    /// stream is refused.
    #[default]
    Follow,
    /// The source's as it stands, whatever the size.
    Keep,
    /// None, because the samples show the pictures turned already.
    Applied,
}

/// Samples that replace one video stream of a remuxed source: what
/// [`crate::remux_mp4_replacing`] and [`crate::remux_matroska_replacing`]
/// write in that stream's place.
///
/// # Time units and timeline
///
/// Sample times are in the units, and on the timeline, of the replaced
/// source stream's own sample timestamps:
///
/// - **MP4 and MOV:** media ticks of the source track's media timescale
///   (`mdhd`), on its media timeline: the decode times and composition
///   times its sample tables give (`coreav_isobmff::Packet::dts` and
///   `coreav_isobmff::Packet::cts`, the decode time plus the composition
///   offset). The source track's edit list keeps mapping that timeline to
///   the movie: a frame with presentation time `P` is presented at the
///   movie time at which the plain [`crate::remux_mp4`] presents a copied
///   source sample whose composition time is `P`.
/// - **Matroska and WebM:** Segment Ticks (units of the segment's
///   `TimestampScale`, nanoseconds × `TimestampScale`) on the segment's
///   timeline: the blocks' timestamps as `coreav_mkv::Packet::pts` reports
///   them for a video track (block timestamp; no `CodecDelay` for video).
///   A frame with presentation time `P` is presented at segment time `P`,
///   as [`crate::remux_matroska`] presents a copied frame with that
///   timestamp.
///
/// Decode times may start anywhere (negative included), and presentation
/// times need not start at the source's first one: frames the source does
/// not present can be left out. The output's decode times start at 0; the
/// writer moves the edit list by the difference.
#[derive(Clone, Copy, Debug)]
pub struct Replacement<'a, R> {
    /// The source stream replaced: its position among all tracks of the
    /// source (`Track::stream_index`), which must be a video stream.
    pub stream_index: usize,
    /// One complete sample entry box, header included, for example from
    /// [`crate::mux::avc1_sample_entry`]. Its type must be `avc1` or
    /// `avc3` (H.264), `hvc1` or `hev1` (HEVC), `av01` (AV1) or `vp09`
    /// (VP9), and it must be a visual sample entry (ISO/IEC 14496-12
    /// 12.1.3) with data reference index 1; its contents are written as
    /// given.
    pub sample_entry: &'a [u8],
    /// The track header's presentation width, 16.16 fixed point.
    pub width: u32,
    /// The track header's presentation height, 16.16 fixed point.
    pub height: u32,
    /// What the output states of the source's rotation.
    pub rotation: Rotation,
    /// The samples, in decode order; at least one.
    pub samples: &'a [ReplacementSample],
    /// Duration of the last sample (in decode order), in the units of the
    /// sample times; at least 1.
    pub last_duration: u32,
    /// `Some` when the sample times count from the start of the output's
    /// presentation, which ends as it says, instead of on the source's
    /// timeline (MP4 only): for samples that are part of the source's. The
    /// source's edit list does not move them, and no presentation time may
    /// be negative.
    pub own_timeline: Option<OwnEnd>,
    /// `Some` when the sample times and [`Self::last_duration`] are counted
    /// in frames of a constant rate instead of the source's units (Matroska
    /// sources only).
    pub clock: Option<FrameClock<'a>>,
    /// The source's time at which the output starts, in nanoseconds: 0 for
    /// the source's own timeline. The sample times stay the source's, unless
    /// they are counted on a [`Self::clock`], whose 0 this is, and the copied
    /// streams move with them. An [`AudioReplacement`] counts from it already.
    /// In MP4 output from an MP4 source a time above 0 is left out where a
    /// copied stream can't move, and one below 0 is not accepted. No output
    /// takes one of more than 2^63 - 1 microseconds in either direction.
    pub origin_ns: i128,
    /// The samples' bytes back to back from offset 0, in decode order (the
    /// transcoder's spool file). Bytes after the last sample are ignored.
    pub data: R,
}

/// A clock of `num / den` frames a second: its times are in units of
/// `1 / num` seconds, and each is a multiple of `den`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameClock<'a> {
    /// The frame rate's numerator, above 0.
    pub num: u32,
    /// The frame rate's denominator, above 0.
    pub den: u32,
    /// How long the frame of each of [`Replacement::samples`] lasts, above 0.
    pub durations: &'a [u32],
}

/// Where the presentation of a [`Replacement::own_timeline`] ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnEnd {
    /// With the frame presented last.
    LastFrame,
    /// With the frame presented last or, when that is sooner, after the
    /// duration of the source's media edit: for the source's first samples.
    SourceEdit,
}

/// The codec a replacement's sample entry type names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryCodec {
    H264,
    Hevc,
    Av1,
    Vp9,
    Opus,
    Aac,
    Pcm,
}

impl EntryCodec {
    pub(crate) fn isobmff(self) -> coreav_isobmff::Codec {
        match self {
            Self::H264 => coreav_isobmff::Codec::H264,
            Self::Hevc => coreav_isobmff::Codec::Hevc,
            Self::Av1 => coreav_isobmff::Codec::Av1,
            Self::Vp9 => coreav_isobmff::Codec::Vp9,
            Self::Opus => coreav_isobmff::Codec::Opus,
            Self::Aac => coreav_isobmff::Codec::Aac,
            Self::Pcm => coreav_isobmff::Codec::Pcm,
        }
    }

    pub(crate) fn matroska(self) -> coreav_mkv::Codec {
        match self {
            Self::H264 => coreav_mkv::Codec::H264,
            Self::Hevc => coreav_mkv::Codec::Hevc,
            Self::Av1 => coreav_mkv::Codec::Av1,
            Self::Vp9 => coreav_mkv::Codec::Vp9,
            Self::Opus => coreav_mkv::Codec::Opus,
            Self::Aac => coreav_mkv::Codec::Aac,
            Self::Pcm => coreav_mkv::Codec::Pcm,
        }
    }
}

/// The largest [`Replacement::origin_ns`] in either direction: 2^63 - 1
/// microseconds. Times this far apart still fit an `i128` in the units of
/// every 32-bit timescale.
const MAX_ORIGIN_NS: u128 = i64::MAX.unsigned_abs() as u128 * 1_000;

/// Checks a replacement against itself, its data and `limits`, before
/// anything is written: a sample entry of a known type that is one box,
/// an origin in range, at least one sample, decode times strictly increasing with differences
/// that fit a 32-bit duration, presentation times at or after their decode
/// times, a last duration of at least 1, and every sample's bytes within
/// the data. Returns the codec of the sample entry.
pub(crate) fn validate<R: Source>(
    replacement: &mut Replacement<'_, R>,
    limits: &Limits,
) -> Result<EntryCodec, Error> {
    let entry = replacement.sample_entry;
    let size = entry
        .get(..4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_be_bytes);
    if size.is_none_or(|s| s < 8 || usize::try_from(s).ok() != Some(entry.len())) {
        return Err(unsupported("the replacement sample entry is not one box"));
    }
    if u64::try_from(entry.len()).unwrap_or(u64::MAX) > limits.max_box_bytes {
        return Err(Error::LimitExceeded {
            limit: LimitKind::BoxBytes,
            offset: 0,
        });
    }
    if replacement.origin_ns.unsigned_abs() > MAX_ORIGIN_NS {
        return Err(unsupported("a replacement whose origin is out of range"));
    }
    if replacement
        .clock
        .is_some_and(|clock| clock.num == 0 || clock.den == 0)
    {
        return Err(unsupported("a replacement with a frame rate of 0"));
    }
    if replacement.clock.is_some_and(|clock| {
        clock.durations.len() != replacement.samples.len() || clock.durations.contains(&0)
    }) {
        return Err(unsupported(
            "a replacement without the duration of every frame",
        ));
    }
    let kind = entry
        .get(4..8)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(FourCc);
    let codec = match kind.map(|k| k.0) {
        Some(ref k) if k == b"avc1" || k == b"avc3" => EntryCodec::H264,
        Some(ref k) if k == b"hvc1" || k == b"hev1" => EntryCodec::Hevc,
        Some(ref k) if k == b"av01" => EntryCodec::Av1,
        Some(ref k) if k == b"vp09" => EntryCodec::Vp9,
        _ => {
            return Err(unsupported(
                "the replacement sample entry is not avc1, avc3, hvc1, hev1, av01 or vp09",
            ));
        }
    };
    // A visual sample entry (ISO/IEC 14496-12 12.1.3): 78 bytes of fields
    // after the header, six reserved zero bytes, then data reference 1 (the
    // output's one `dref` entry).
    if entry.len() < 86
        || entry.get(8..14) != Some(&[0u8; 6][..])
        || entry.get(14..16) != Some(&[0, 1][..])
    {
        return Err(unsupported(
            "the replacement sample entry is not a visual sample entry with data reference 1",
        ));
    }
    let samples = replacement.samples;
    if samples.is_empty() {
        return Err(unsupported("the replacement has no samples"));
    }
    if u32::try_from(samples.len()).is_err() {
        return Err(unsupported("more than 2^32 - 1 samples in one track"));
    }
    if replacement.last_duration == 0 {
        return Err(unsupported("the replacement's last sample lasts 0"));
    }
    let mut bytes = 0u64;
    let mut previous: Option<i64> = None;
    for sample in samples {
        if let Some(previous) = previous {
            let step = sample
                .decode_time
                .checked_sub(previous)
                .filter(|d| *d > 0)
                .ok_or(unsupported(
                    "the replacement's decode times do not strictly increase",
                ))?;
            if u32::try_from(step).is_err() {
                return Err(unsupported(
                    "a replacement sample lasts too long for a 32-bit duration",
                ));
            }
        }
        previous = Some(sample.decode_time);
        if sample.presentation_time < sample.decode_time {
            return Err(unsupported(
                "a replacement sample is presented before it is decoded",
            ));
        }
        if u64::from(sample.size) > limits.max_packet_bytes {
            return Err(Error::LimitExceeded {
                limit: LimitKind::PacketBytes,
                offset: bytes,
            });
        }
        bytes = bytes
            .checked_add(u64::from(sample.size))
            .ok_or(Error::Overflow { offset: bytes })?;
    }
    // The end of the last sample's presentation must be representable.
    let last = samples
        .iter()
        .map(|s| s.presentation_time)
        .max()
        .unwrap_or(0);
    let first = samples.first().map_or(0, |s| s.decode_time);
    last.checked_add(i64::from(replacement.last_duration))
        .and_then(|end| end.checked_sub(first))
        .ok_or(Error::Overflow { offset: 0 })?;
    if bytes > replacement.data.len()? {
        return Err(unsupported(
            "the replacement's samples run past the end of its data",
        ));
    }
    Ok(codec)
}

/// The replacement's samples as (decode time, duration) pairs: each lasts
/// up to the next one's decode time, the last [`Replacement::last_duration`].
/// [`validate`] has checked that every duration fits.
pub(crate) fn durations<'s>(
    samples: &'s [ReplacementSample],
    last_duration: u32,
) -> impl Iterator<Item = (&'s ReplacementSample, u32)> + 's {
    samples.iter().enumerate().map(move |(i, s)| {
        let duration = samples
            .get(i.saturating_add(1))
            .and_then(|next| next.decode_time.checked_sub(s.decode_time))
            .and_then(|d| u32::try_from(d).ok())
            .unwrap_or(last_duration);
        (s, duration)
    })
}

/// The streams a replacing remux writes in place of the source's: at most
/// one video stream and one audio stream, each optional.
#[derive(Clone, Copy, Debug)]
pub struct Replacements<'a, R> {
    /// The video stream's replacement.
    pub video: Option<Replacement<'a, R>>,
    /// The audio stream's replacement.
    pub audio: Option<AudioReplacement<'a, R>>,
}

/// One sample of an [`AudioReplacement`], in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSample {
    /// Size in bytes. The sample's bytes follow the previous sample's in
    /// [`AudioReplacement::data`], the first at offset 0.
    pub size: u32,
    /// Duration in media ticks; at least 1.
    pub duration: u32,
}

/// Samples for an MP4 audio track. For AAC and MP3, `mp4a_end` is the media end
/// (`priming + presented`); a partially presented final sample ends there.
/// Wholly padded final samples and other codecs (`None`) keep their durations.
pub fn mp4_audio_samples(
    samples: &[AudioSample],
    mut mp4a_end: Option<u64>,
) -> impl Iterator<Item = AudioSample> + '_ {
    samples.iter().enumerate().map(move |(index, sample)| {
        let duration = if index + 1 == samples.len() {
            mp4a_end
                .and_then(|end| u32::try_from(end).ok())
                .filter(|&end| end > 0 && end <= sample.duration)
                .unwrap_or(sample.duration)
        } else {
            sample.duration
        };
        mp4a_end = mp4a_end.and_then(|end| end.checked_sub(u64::from(sample.duration)));
        AudioSample {
            duration,
            ..*sample
        }
    })
}

/// Samples that replace one audio stream of a remuxed source: an encoded
/// stream on a timeline of its own (Opus in ISOBMFF, opus-codec.org
/// "Encapsulation of Opus in ISO Base Media File Format", 4.3 and 4.4; AAC
/// or MP3 in `mp4a`, ISO/IEC 14496-14 and 14496-3 1.6; PCM in `ipcm`,
/// ISO/IEC 23003-5).
///
/// With an `ipcm` entry each of `samples` is a run of PCM frames, as many as
/// its `duration`, and every frame is an MP4 sample of its own. The runs
/// last the same except the last, which may be shorter, and a chunk holds
/// whole runs.
///
/// The output track keeps the source track's place in the track order and
/// its language and flags (MP4 sources also keep its volume and
/// `udta`/`meta` boxes, or what the metadata option keeps of them); it
/// takes the replacement's sample entry, media timescale and samples, every
/// one a sync sample. Its edit list presents, from movie time 0, `start`
/// media ticks of silence (an empty edit, when above 0), then the media
/// from `priming` for `presented` ticks: the stream's priming samples and
/// its padding at the end are not presented. Its sample table carries a
/// `roll` sample group (ISO/IEC 14496-12 10.1, `AudioRollRecoveryEntry`)
/// of `roll` samples: every sample needs the `roll` before it decoded
/// first, and the first `roll` samples, which have fewer before them, are
/// left out of the group. A `roll` of 0 writes no group.
#[derive(Clone, Copy, Debug)]
pub struct AudioReplacement<'a, R> {
    /// The source stream replaced: its position among all tracks of the
    /// source, which must be an audio stream.
    pub stream_index: usize,
    /// One complete sample entry box, header included, for example from
    /// [`crate::mux::audio_sample_entry`]. Its type must be `Opus`, `mp4a` or `ipcm`, and it
    /// must be an audio sample entry (ISO/IEC 14496-12 12.2.3) with data
    /// reference index 1; its contents are written as given.
    pub sample_entry: &'a [u8],
    /// The media timescale; at least 1.
    pub timescale: u32,
    /// The samples, in order; at least one. Each lasts to the start of the
    /// next one.
    pub samples: &'a [AudioSample],
    /// Media ticks that a sample before the last one plays: less than it
    /// lasts where a gap follows it. A Matroska block states them.
    pub sample_ticks: u32,
    /// Media ticks of silence before the presentation (an empty edit).
    pub start: u64,
    /// Media ticks at the start of the media that are not presented (the
    /// edit's media time).
    pub priming: u32,
    /// Media ticks presented from `priming` on; at least 1, and at most
    /// what the samples hold after `priming`.
    pub presented: u64,
    /// Shorten a partially presented final AAC or MP3 sample in MP4 to the media
    /// end. Other codecs and Matroska output keep the supplied durations.
    pub aac_mp4_tail: bool,
    /// The samples a decoder must decode before any one it starts at, at
    /// most 32,767: the `roll` group's distance (written negative), or 0
    /// for no group.
    pub roll: u16,
    /// The samples' bytes back to back from offset 0. Bytes after the last
    /// sample are ignored.
    pub data: R,
}

/// Checks an audio replacement against itself, its data and `limits`,
/// before anything is written: a sample entry of type `Opus`, `mp4a` or `ipcm`
/// that is one audio sample entry box with data reference 1, a timescale, at least one
/// sample, durations of at least 1, a presentation of at least one tick
/// within the samples, a roll distance that fits, and every sample's bytes
/// within the data. Returns the codec of the sample entry.
pub(crate) fn validate_audio<R: Source>(
    replacement: &mut AudioReplacement<'_, R>,
    limits: &Limits,
) -> Result<EntryCodec, Error> {
    let entry = replacement.sample_entry;
    let size = entry
        .get(..4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_be_bytes);
    if size.is_none_or(|s| s < 8 || usize::try_from(s).ok() != Some(entry.len())) {
        return Err(unsupported("the replacement sample entry is not one box"));
    }
    if u64::try_from(entry.len()).unwrap_or(u64::MAX) > limits.max_box_bytes {
        return Err(Error::LimitExceeded {
            limit: LimitKind::BoxBytes,
            offset: 0,
        });
    }
    let codec = match entry.get(4..8) {
        Some(b"Opus") => EntryCodec::Opus,
        Some(b"mp4a") => EntryCodec::Aac,
        Some(b"ipcm") => EntryCodec::Pcm,
        _ => {
            return Err(unsupported(
                "the audio replacement's sample entry is not Opus, mp4a or ipcm",
            ));
        }
    };
    // An audio sample entry (ISO/IEC 14496-12 12.2.3): 28 bytes of fields
    // after the header, six reserved zero bytes, then data reference 1.
    if entry.len() < 36
        || entry.get(8..14) != Some(&[0u8; 6][..])
        || entry.get(14..16) != Some(&[0, 1][..])
    {
        return Err(unsupported(
            "the replacement sample entry is not an audio sample entry with data reference 1",
        ));
    }
    if replacement.timescale == 0 {
        return Err(unsupported("the audio replacement's timescale is 0"));
    }
    let samples = replacement.samples;
    if samples.is_empty() {
        return Err(unsupported("the replacement has no samples"));
    }
    if u32::try_from(samples.len()).is_err() {
        return Err(unsupported("more than 2^32 - 1 samples in one track"));
    }
    if i16::try_from(replacement.roll).is_err() {
        return Err(unsupported(
            "the audio replacement's roll distance is above 32767",
        ));
    }
    let run = samples.first().copied().unwrap_or(AudioSample {
        size: 0,
        duration: 0,
    });
    let (mut bytes, mut ticks) = (0u64, 0u64);
    for (index, sample) in samples.iter().enumerate() {
        if sample.duration == 0 {
            return Err(unsupported("a replacement sample lasts 0"));
        }
        if codec == EntryCodec::Pcm
            && (sample.duration > run.duration
                || sample.duration < run.duration && index + 1 != samples.len()
                || pcm_frame(sample).is_none()
                || pcm_frame(sample) != pcm_frame(&run))
        {
            return Err(unsupported("PCM runs of unequal frames or lengths"));
        }
        if u64::from(sample.size) > limits.max_packet_bytes {
            return Err(Error::LimitExceeded {
                limit: LimitKind::PacketBytes,
                offset: bytes,
            });
        }
        bytes = bytes
            .checked_add(u64::from(sample.size))
            .ok_or(Error::Overflow { offset: bytes })?;
        ticks = ticks
            .checked_add(u64::from(sample.duration))
            .ok_or(Error::Overflow { offset: 0 })?;
    }
    let end = u64::from(replacement.priming)
        .checked_add(replacement.presented)
        .ok_or(Error::Overflow { offset: 0 })?;
    replacement
        .start
        .checked_add(replacement.presented)
        .ok_or(Error::Overflow { offset: 0 })?;
    if replacement.presented == 0 || end > ticks {
        return Err(unsupported(
            "the audio replacement presents nothing, or more than its samples hold",
        ));
    }
    if bytes > replacement.data.len()? {
        return Err(unsupported(
            "the replacement's samples run past the end of its data",
        ));
    }
    Ok(codec)
}

/// The bytes of one frame of a run of PCM frames, when they are whole.
fn pcm_frame(run: &AudioSample) -> Option<u32> {
    (run.size.checked_rem(run.duration) == Some(0))
        .then(|| run.size / run.duration)
        .filter(|bytes| *bytes > 0)
}

/// Pass 1 for an audio replacement: pushes its MP4 samples, every one a sync
/// sample, to `track`.
pub(crate) fn list_audio<R>(
    muxer: &mut Muxer,
    track: usize,
    audio: &AudioReplacement<'_, R>,
) -> Result<(), Error> {
    let kind = audio.sample_entry.get(4..8);
    let pcm = kind == Some(b"ipcm");
    if let Some(run) = audio.samples.first().filter(|_| pcm) {
        let bytes = pcm_frame(run).ok_or(Error::Unsupported {
            reason: "PCM runs that do not hold whole frames",
        })?;
        muxer.pcm_frames(track, bytes, run.duration)?;
    }
    let mp4a_end = (audio.aac_mp4_tail && kind == Some(b"mp4a"))
        .then(|| u64::from(audio.priming) + audio.presented);
    for sample in mp4_audio_samples(audio.samples, mp4a_end) {
        let (count, size, duration) = match pcm_frame(&sample).filter(|_| pcm) {
            Some(frame) => (sample.duration, frame, 1),
            None => (1, sample.size, sample.duration),
        };
        for _ in 0..count {
            muxer.push_sample(
                track,
                Sample {
                    size,
                    duration,
                    sync: true,
                    composition_offset: 0,
                },
            )?;
        }
    }
    Ok(())
}

/// The audio replacement's edit list in `movie_timescale` ticks, each
/// boundary rounded to the nearest tick: an empty edit for `start` when it
/// is above 0, then the media edit.
pub(crate) fn audio_edits<R>(
    replacement: &AudioReplacement<'_, R>,
    movie_timescale: u32,
) -> Result<Vec<Edit>, Error> {
    let ticks = |media: u64| crate::moov::rescale(media, replacement.timescale, movie_timescale);
    let start = ticks(replacement.start)?;
    let end = ticks(replacement.start.saturating_add(replacement.presented))?;
    let mut edits = Vec::new();
    if start > 0 {
        edits.push(Edit {
            duration: start,
            media_time: -1,
            rate: Edit::UNIT_RATE,
        });
    }
    edits.push(Edit {
        duration: end.saturating_sub(start).max(1),
        media_time: i64::from(replacement.priming),
        rate: Edit::UNIT_RATE,
    });
    Ok(edits)
}

/// Whether the audio replacement's edits are exact in `movie_timescale`.
pub(crate) fn audio_edits_exact<R>(
    replacement: &AudioReplacement<'_, R>,
    movie_timescale: u32,
) -> bool {
    let exact = |media: u64| {
        u128::from(media)
            .saturating_mul(u128::from(movie_timescale))
            .checked_rem(u128::from(replacement.timescale))
            == Some(0)
    };
    exact(replacement.start) && exact(replacement.presented)
}

pub(crate) fn roll_boxes_all(samples: u32, roll: u16) -> Vec<RawBox> {
    let mut boxes = roll_boxes(samples, roll);
    for entry in &mut boxes {
        if entry.kind.0 == *b"sbgp" {
            let mut payload = vec![0, 0, 0, 0];
            payload.extend_from_slice(b"roll");
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&samples.to_be_bytes());
            payload.extend_from_slice(&1u32.to_be_bytes());
            entry.payload = payload;
        }
    }
    boxes
}

/// The audio replacement's `roll` sample group (ISO/IEC 14496-12 8.9.3
/// and 8.9.2): a version 1 description of one `AudioRollRecoveryEntry`,
/// and the first `roll` of `samples` samples outside the group, every
/// later one in it. No boxes for a `roll` of 0, which the entry reserves
/// (10.1.1.3).
pub fn roll_boxes(samples: u32, roll: u16) -> Vec<RawBox> {
    if roll == 0 {
        return Vec::new();
    }
    let distance = i16::try_from(roll).unwrap_or(i16::MAX);
    let mut sgpd = vec![1, 0, 0, 0];
    sgpd.extend_from_slice(b"roll");
    sgpd.extend_from_slice(&2u32.to_be_bytes());
    sgpd.extend_from_slice(&1u32.to_be_bytes());
    sgpd.extend_from_slice(&distance.saturating_neg().to_be_bytes());
    let outside = samples.min(u32::from(roll));
    let runs: Vec<(u32, u32)> = [(outside, 0), (samples - outside, 1)]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .collect();
    let mut sbgp = vec![0, 0, 0, 0];
    sbgp.extend_from_slice(b"roll");
    sbgp.extend_from_slice(&u32::try_from(runs.len()).unwrap_or(0).to_be_bytes());
    for (count, group) in runs {
        sbgp.extend_from_slice(&count.to_be_bytes());
        sbgp.extend_from_slice(&group.to_be_bytes());
    }
    vec![
        RawBox {
            kind: FourCc(*b"sgpd"),
            payload: sgpd,
        },
        RawBox {
            kind: FourCc(*b"sbgp"),
            payload: sbgp,
        },
    ]
}

fn unsupported(reason: &'static str) -> Error {
    Error::Unsupported { reason }
}
