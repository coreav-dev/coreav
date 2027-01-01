//! Full-file remux of an MP4/MOV source to MP4 by stream copy
//! (`docs/design/remux.md`): every stream that MP4 can carry, all of its
//! samples, the movie box first. Written from ISO/IEC 14496-12 (boxes,
//! sample tables, edit lists), ISO/IEC 14496-14 (MP4), ISO/IEC 14496-15
//! (AVC and HEVC sample entries), the AV1 and VP codec ISO media file
//! format bindings, the Opus in ISOBMFF encapsulation, the FLAC-in-ISOBMFF
//! mapping, Apple's ALAC magic cookie description, ETSI TS 102 366 Annex F
//! (AC-3 and E-AC-3) and the QuickTime File Format (its sound sample entry
//! versions and language codes).

use crate::audio;
use crate::chapters::{self, ChapterTrack};
use crate::copy::Shared;
use crate::covers::{self, Covers, LARGE_BOX};
use crate::item_list;
use crate::matroska::{clock_edits, movie_timescale_beside, rate_timescale};
use crate::moov::UNITY;
use crate::moov::{TRACK_ENABLED, TrackFlags, fine, language, overflow, rescale, rescale_up};
use crate::mux::{
    CopyWindow, Edit, FileType, MovieHeader, Muxer, RawBox, Sample, TrackHeader, TrackMedia,
    audio_sample_entry, visual_sample_entry,
};
use crate::replace::{
    OwnEnd, Replacement, ReplacementSample, Replacements, Rotation, audio_edits, audio_edits_exact,
    durations, list_audio, roll_boxes, validate, validate_audio,
};
use crate::sanitize::{AUDIO_KEPT, EntryBox, Removed, VISUAL_KEPT, describe, entry_box, rewrite};
use crate::scan::{FileScan, MAX_PATH, Path, Skipped, TrakScan, read_elst, scan};
use crate::{
    BoxDropReason, Cleared, ClearedField, DroppedBox, DroppedTrack, ExtractError, InputStream,
    Keep, MAX_REMUX_INPUTS, Metadata, MetadataKind, OnUnsupported, RemuxInputsOptions,
    RemuxOptions, RemuxSummary, RemuxTrack, TrackDropReason,
};
use core::cell::RefCell;
use core::ops::Range;
use coreav_isobmff::{
    Allowlist, BoxHeader, Budget, Codec, EditList, Error, FourCc, LimitKind, Limits, Movie,
    Packets, Parsed, Rational, SliceSource, Source, Track, TrackKind, metadata, multiplied,
    parse_box_header, probe,
};
use coreav_mkv::write::{describes_extent, describes_sound};
use std::collections::BTreeSet;
use std::io::Write;

/// Reads at least this large are handed straight to the caller's buffer by
/// a `BufferedSource` (`coreav_isobmff::BufferedSource`).
const DIRECT_READ: usize = 64 << 10;

/// Boxes this small are read through a buffered source's window as is.
const SMALL_BOX: usize = 4 << 10;

/// Most dropped boxes listed in the summary.
const MAX_REPORTED: usize = 256;

/// Rewrites `source` as an MP4 file written to `out`, by stream copy.
///
/// The source is probed with `limits` and `allowlist`. Every stream that
/// MP4 can carry is kept, or those `options` names: H.264, HEVC, AV1 and
/// VP9 video, AAC, MP3, Opus, FLAC, ALAC, AC-3 and E-AC-3 audio. Other streams (ProRes, PCM, timed
/// text, timecode, data) are dropped and listed in the summary, or fail
/// the remux under [`OnUnsupported::Fail`]. Every sample of a kept stream
/// is copied unchanged, with its duration, composition offset and sync
/// flag; the edit list, the media and movie timescales, the declared media
/// duration, the language, the track header flags and matrix, the sample
/// entry's child boxes and the movie's and tracks' `udta` and `meta` boxes
/// are copied as stored, less the cover pictures `options` leaves out. A
/// fragmented source becomes an unfragmented file.
/// Every other box is listed in the summary as dropped.
///
/// The source is listed twice per kept stream, once for the sample tables
/// and once to copy the samples, so `out` receives `ftyp`, `moov` and
/// `mdat` in that order without seeking. Memory is the output tables plus
/// one 64 KiB copy window, plus the copied metadata and edit lists
/// (bounded by `max_retained_bytes`). `out` gets many small writes; give it
/// a buffered writer.
///
/// Fails before writing anything when the file cannot be probed or no
/// stream can be copied; fails with a partial output when the source cannot
/// be read later on, changes between the passes, or the writer fails.
pub fn remux_mp4<S: Source, W: Write>(
    source: S,
    limits: &Limits,
    allowlist: &Allowlist,
    options: &RemuxOptions,
    out: W,
) -> Result<RemuxSummary, ExtractError> {
    let none = Replacements::<SliceSource<'static>> {
        video: None,
        audio: None,
    };
    let streams = options.streams.as_ref().map(|streams| {
        streams
            .iter()
            .map(|stream| InputStream {
                input: 0,
                stream: *stream,
            })
            .collect()
    });
    let origins: Vec<Rational> = options.origin.into_iter().collect();
    remux(
        vec![source],
        streams,
        limits,
        allowlist,
        options,
        &origins,
        None,
        false,
        none,
        out,
    )
}

/// Copies mapped streams from up to sixteen MP4/MOV sources, in map order.
/// The sources must be unfragmented, and their movie timescales must divide
/// input zero's.
/// Movie metadata comes from input zero; track metadata follows its stream.
/// Summary tracks follow `streams`, with stream indexes local to that input.
/// Dropped-track and dropped-box reports describe input zero only.
pub fn remux_mp4_inputs<S: Source, W: Write>(
    inputs: Vec<S>,
    streams: &[InputStream],
    left_out_covers: &[u64],
    limits: &Limits,
    allowlist: &Allowlist,
    out: W,
) -> Result<RemuxSummary, ExtractError> {
    remux_mp4_inputs_with_options(
        inputs,
        streams,
        left_out_covers,
        limits,
        allowlist,
        &RemuxInputsOptions::default(),
        out,
    )
}

/// [`remux_mp4_inputs`] with explicit packet-layout and duration policies.
/// Input limits, the rule for movie clocks and metadata ownership are unchanged.
pub fn remux_mp4_inputs_with_options<S: Source, W: Write>(
    inputs: Vec<S>,
    streams: &[InputStream],
    left_out_covers: &[u64],
    limits: &Limits,
    allowlist: &Allowlist,
    options: &RemuxInputsOptions,
    out: W,
) -> Result<RemuxSummary, ExtractError> {
    let origins = options.origins.clone();
    let movie_timescale = options.movie_timescale;
    let encoded_sound = options.encoded_sound;
    let options = RemuxOptions {
        timecodes: options.timecodes.clone(),
        chapters: options.chapters.clone(),
        interleave_packets: options.interleave_packets,
        round_delays: options.round_delays,
        rebuild_durations: options.rebuild_durations,
        enable_first_tracks: options.enable_first_tracks,
        ffmpeg_brands: options.ffmpeg_brands,
        on_unsupported: OnUnsupported::Fail,
        left_out_covers: left_out_covers.to_vec(),
        ..RemuxOptions::default()
    };
    let none = Replacements::<SliceSource<'static>> {
        video: None,
        audio: None,
    };
    remux(
        inputs,
        Some(streams.to_vec()),
        limits,
        allowlist,
        &options,
        &origins,
        movie_timescale,
        encoded_sound,
        none,
        out,
    )
}

/// [`remux_mp4`] with one video stream of the source, one audio stream, or
/// one of each, replaced by the samples of `replacements`
/// (`docs/design/remux.md`, "Replaced streams"); every other stream is
/// written exactly as [`remux_mp4`] writes it. A replaced audio stream is
/// written as [`AudioReplacement`] describes, on a timeline of its own; the
/// rest of this description is the video stream's.
///
/// The replaced stream keeps the source track's place in the track order,
/// its language, matrix (rotation), flags, layer, alternate group,
/// creation times and `udta`/`meta` boxes (or what `options.metadata`
/// keeps of them), and its media timescale. It takes the replacement's
/// sample entry, presentation width and height (`tkhd`) and samples; its
/// media duration is the sum of the replacement's durations, and its track
/// duration the sum of its edits. The source track's per-sample boxes
/// (`sdtp`, `sgpd`, `sbgp`, ...) describe the old samples: they are left
/// out and listed as dropped (`not_carried`). None of the source track's
/// samples is read, so its codec need not be one MP4 carries.
///
/// Sample times are media ticks of the source track on its media timeline
/// ([`Replacement`]). The source track's edit list must be of the simple
/// model (at most one empty edit, then one media edit at rate 1) or absent;
/// any other fails with `Unsupported`. The output's decode times start at
/// 0, so the edit list's media time moves by the replacement's first
/// decode time instead of the source's, and a frame with presentation time
/// `P` is presented at the movie time at which [`remux_mp4`] presents a
/// source sample with composition time `P`. A source media edit that lasts
/// to the end of the media (duration 0) lasts to the end of the
/// replacement's. Where the output needs an empty edit longer than the
/// source's (the replacement's first decode time after the edit's media
/// time, or above 0 without an edit list), the movie timescale becomes a
/// common multiple of the source's and the media timescale when one fits
/// 32 bits, so that the edit stays exact; otherwise it is rounded to the
/// movie timescale. Without an edit list and with a first decode time of
/// 0, none is written.
///
/// Where an audio replacement's edits would round in the movie timescale,
/// it becomes a common multiple of it and the replacement's timescale, as
/// for the video stream's empty edit.
///
/// Fails before writing anything when a replacement is invalid
/// ([`Replacement`]: a sample entry box of a known type, decode times
/// strictly increasing, presentation at or after decode, every sample
/// within `replacement.data`; [`AudioReplacement`]), when a
/// `stream_index` is not a stream of its kind in the source (or the
/// allowlist dropped it, or `options.streams` leaves it out), when nothing
/// of the video replacement would be presented, or when the output tables
/// exceed `limits`; later failures are those of [`remux_mp4`], and a read
/// error of a replacement's data.
pub fn remux_mp4_replacing<S: Source, R: Source, W: Write>(
    source: S,
    limits: &Limits,
    allowlist: &Allowlist,
    options: &RemuxOptions,
    replacements: Replacements<'_, R>,
    out: W,
) -> Result<RemuxSummary, ExtractError> {
    let streams = options.streams.as_ref().map(|streams| {
        streams
            .iter()
            .map(|stream| InputStream {
                input: 0,
                stream: *stream,
            })
            .collect()
    });
    let origins: Vec<Rational> = options.origin.into_iter().collect();
    remux(
        vec![source],
        streams,
        limits,
        allowlist,
        options,
        &origins,
        None,
        false,
        replacements,
        out,
    )
}

/// The samples of a [`Replacement::clock`] in ticks of the timescale that FFmpeg
/// gives such a track.
struct OnRateClock {
    samples: Vec<ReplacementSample>,
    last_duration: u32,
    timescale: u32,
    /// The movie timescale that FFmpeg gives the output, and the edits in it.
    movie_timescale: u32,
    edits: Vec<Edit>,
}

fn on_rate_clock<R>(
    replacement: &Replacement<'_, R>,
    audio: impl Iterator<Item = u32>,
) -> Result<Option<OnRateClock>, Error> {
    let Some(clock) = replacement.clock else {
        return Ok(None);
    };
    let timescale = rate_timescale(clock.num);
    let factor = timescale / clock.num.max(1);
    let scaled = |time: i64| time.checked_mul(i64::from(factor)).ok_or_else(overflow);
    let samples = replacement.samples.iter().map(|sample| {
        Ok(ReplacementSample {
            decode_time: scaled(sample.decode_time)?,
            presentation_time: scaled(sample.presentation_time)?,
            ..*sample
        })
    });
    let last = clock.durations.last().unwrap_or(&replacement.last_duration);
    let movie_timescale = movie_timescale_beside(clock.num, audio);
    Ok(Some(OnRateClock {
        samples: samples.collect::<Result<_, Error>>()?,
        last_duration: last.checked_mul(factor).ok_or_else(overflow)?,
        timescale,
        movie_timescale,
        edits: clock_edits(replacement, movie_timescale)?,
    }))
}

/// Which replacement a stream's samples are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Replaced {
    Video,
    Audio,
}

/// The full-file remux, with or without replaced streams. `origins` are
/// the sources' origins ([`RemuxOptions::origin`]), in input order, and
/// `movie_timescale` and `encoded_sound` are those of [`RemuxInputsOptions`].
#[allow(clippy::too_many_arguments)]
fn remux<S: Source, R: Source, W: Write>(
    inputs: Vec<S>,
    selected: Option<Vec<InputStream>>,
    limits: &Limits,
    allowlist: &Allowlist,
    options: &RemuxOptions,
    origins: &[Rational],
    movie_timescale: Option<u32>,
    encoded_sound: bool,
    replacements: Replacements<'_, R>,
    mut out: W,
) -> Result<RemuxSummary, ExtractError> {
    if inputs.is_empty() || inputs.len() > MAX_REMUX_INPUTS {
        return Err(unsupported("a remux needs one to sixteen input sources").into());
    }
    let multiple = inputs.len() > 1;
    if options.interleave_packets && (replacements.video.is_some() || replacements.audio.is_some())
    {
        return Err(unsupported("packet ordering with replacements").into());
    }
    let shifted = origins.iter().any(|o| o.num != 0);
    let rebuild_durations = options.rebuild_durations || shifted || options.origin.is_some();
    if options.rebuild_durations && (replacements.video.is_some() || replacements.audio.is_some()) {
        return Err(unsupported("rebuilt durations with replacements").into());
    }
    if (shifted || options.origin.is_some())
        && (replacements.video.is_some() || replacements.audio.is_some())
    {
        return Err(unsupported("an origin with replacements").into());
    }
    if !options.timecodes.is_empty()
        && (replacements.video.is_some() || replacements.audio.is_some())
    {
        return Err(unsupported("a timecode with replacements").into());
    }
    if options.origin.is_some_and(|o| o.num <= 0) || origins.iter().any(|o| o.num < 0 || o.den == 0)
    {
        return Err(unsupported("an origin that is not a positive time").into());
    }
    if multiple
        && (replacements.video.is_some()
            || replacements.audio.is_some()
            || options.metadata != Metadata::Copy)
    {
        return Err(unsupported("replacements or sanitization with several input sources").into());
    }
    let Replacements {
        video: mut replacement,
        mut audio,
    } = replacements;
    let replaced_codec = match replacement.as_mut() {
        Some(r) if r.origin_ns < 0 => {
            return Err(unsupported("an origin that is not a positive time").into());
        }
        Some(r) => Some(validate(r, limits)?),
        None => None,
    };
    let audio_codec = match audio.as_mut() {
        Some(a) => Some(validate_audio(a, limits)?),
        None => None,
    };
    let mut inputs = inputs.into_iter();
    let mut source = inputs
        .next()
        .ok_or_else(|| unsupported("no input source"))?;
    let mut other_sources: Vec<S> = inputs.collect();
    let mut movie = probe(&mut source, limits, allowlist)?;
    // The boxes this copies are read from the file's movie box, which in a
    // compressed movie holds only the compressed data
    // (docs/design/compressed-movie.md).
    if movie.compressed {
        return Err(Error::Unsupported {
            reason: "compressed movie box (cmov): its boxes cannot be copied",
        }
        .into());
    }
    let file = scan(&mut source, limits)?;
    let streams = movie.tracks.len().saturating_add(movie.dropped.len());
    if file.traks.len() != streams {
        return Err(Error::InvalidBox {
            offset: 0,
            kind: FourCc(*b"moov"),
            reason: "track boxes that probe did not count",
        }
        .into());
    }
    let mut other_movies = Vec::new();
    let mut other_files = Vec::new();
    if multiple && movie.has_fragments() {
        return Err(unsupported("fragmented sources in a multiple-input remux").into());
    }
    let clock = movie_timescale.unwrap_or(movie.timescale);
    let mut capped = movie_timescale.is_some();
    if movie_timescale.is_some() && clock.checked_rem(movie.timescale) != Some(0) {
        return Err(unsupported("a movie timescale that is no multiple of the source's").into());
    }
    for source in &mut other_sources {
        let other = probe(&mut *source, limits, allowlist)?;
        if other.compressed
            || other.has_fragments()
            || clock.checked_rem(other.timescale) != Some(0)
        {
            return Err(unsupported(
                "multiple-input remux needs unfragmented sources whose movie timescales divide the output's",
            )
            .into());
        }
        capped |= other.timescale != movie.timescale;
        let scanned = scan(source, limits)?;
        if scanned.traks.len() != other.tracks.len().saturating_add(other.dropped.len()) {
            return Err(unsupported("track boxes that probe did not count").into());
        }
        other_movies.push(other);
        other_files.push(scanned);
    }
    if let Some(wanted) = &selected {
        if u64::try_from(wanted.len()).unwrap_or(u64::MAX) > u64::from(limits.max_tracks) {
            return Err(Error::LimitExceeded {
                limit: LimitKind::Tracks,
                offset: 0,
            }
            .into());
        }
        for selected in wanted {
            let input = if selected.input == 0 {
                &movie
            } else {
                other_movies
                    .get(selected.input.saturating_sub(1))
                    .ok_or(Error::NoSuchTrack)?
            };
            if selected.stream >= input.tracks.len().saturating_add(input.dropped.len()) {
                return Err(Error::NoSuchTrack.into());
            }
            if let Some(d) = input
                .dropped
                .iter()
                .find(|d| d.stream_index == selected.stream)
            {
                return Err(Error::CodecNotAllowed {
                    track_id: d.track_id,
                    fourcc: d.fourcc,
                }
                .into());
            }
        }
    }
    if let Some(r) = &replacement {
        check_replaced(&movie, r.stream_index, TrackKind::Video, options)?;
    }
    if let Some(a) = &audio {
        check_replaced(&movie, a.stream_index, TrackKind::Audio, options)?;
        if replacement
            .as_ref()
            .is_some_and(|r| r.stream_index == a.stream_index)
        {
            return Err(unsupported("one stream replaced twice").into());
        }
    }
    let numbered = match &replacement {
        Some(r) => {
            let written = |t: &&Track| match &selected {
                Some(wanted) => wanted.iter().any(|w| w.stream == t.stream_index),
                None => true,
            };
            let tracks = movie.tracks.iter().filter(written);
            let copied = tracks.filter(|t| t.kind == TrackKind::Audio && audio.is_none());
            let encoded = audio.iter().map(|a| a.timescale);
            on_rate_clock(r, copied.map(|t| t.timescale).chain(encoded))?
        }
        None => None,
    };
    if let (Some(r), Some(numbered)) = (&mut replacement, &numbered) {
        r.samples = &numbered.samples;
        r.last_duration = numbered.last_duration;
        let index = r.stream_index;
        if let Some(track) = movie.tracks.iter_mut().find(|t| t.stream_index == index) {
            track.timescale = numbered.timescale;
            track.edit_list = EditList::None;
        }
    }
    let mut retained = Retained::new(limits);
    let mut dropped_tracks = Vec::new();
    let drop_unsupported = options.on_unsupported == OnUnsupported::Drop && selected.is_none();
    // The output's tracks, in the order named: a stream named twice is
    // written twice.
    let order: Vec<(usize, &Track)> = match &selected {
        None => movie.tracks.iter().map(|track| (0, track)).collect(),
        Some(wanted) => {
            for track in &movie.tracks {
                if !wanted.contains(&InputStream {
                    input: 0,
                    stream: track.stream_index,
                }) {
                    dropped_tracks.push(dropped(track, TrackDropReason::NotSelected));
                }
            }
            if (replacement.is_some() || audio.is_some())
                && wanted
                    .iter()
                    .enumerate()
                    .any(|(n, i)| wanted.iter().skip(n.saturating_add(1)).any(|j| j == i))
            {
                return Err(unsupported("a stream named twice beside a replaced stream").into());
            }
            wanted
                .iter()
                .map(|i| {
                    let input = if i.input == 0 {
                        &movie
                    } else {
                        other_movies
                            .get(i.input.saturating_sub(1))
                            .ok_or(Error::NoSuchTrack)?
                    };
                    input
                        .tracks
                        .iter()
                        .find(|t| t.stream_index == i.stream)
                        .map(|track| (i.input, track))
                        .ok_or(Error::NoSuchTrack)
                })
                .collect::<Result<_, _>>()?
        }
    };
    // What every kept stream needs (its sample entry and edit list) is read
    // first; the optional metadata gets what `max_retained_bytes` leaves.
    let mut plans = Vec::new();
    for (input, track) in order {
        retained.report = input == 0;
        let (file, source) = if input == 0 {
            (&file, &mut source)
        } else {
            (
                other_files
                    .get(input.saturating_sub(1))
                    .ok_or_else(overflow)?,
                other_sources
                    .get_mut(input.saturating_sub(1))
                    .ok_or_else(overflow)?,
            )
        };
        let trak = file.traks.get(track.stream_index).ok_or_else(overflow)?;
        let before = retained.left;
        let replace = match (&replacement, &audio) {
            (Some(r), _) if r.stream_index == track.stream_index => Some(Replace::Video {
                entry: r.sample_entry,
                width: r.width,
                height: r.height,
                matrix: match r.rotation {
                    Rotation::Follow => replaced_matrix(track, &movie.matrix, (r.width, r.height))?,
                    Rotation::Keep => track.display_matrix,
                    Rotation::Applied => UNITY,
                },
            }),
            (_, Some(a)) if a.stream_index == track.stream_index => Some(Replace::Audio {
                entry: a.sample_entry,
                timescale: a.timescale,
            }),
            _ => None,
        };
        match plan(
            track,
            trak,
            options.metadata,
            source,
            limits,
            &mut retained,
            replace,
        ) {
            Ok(mut plan) => {
                plan.input = input;
                plans.push(plan);
            }
            Err(Error::Unsupported { reason }) if drop_unsupported && replace.is_none() => {
                retained.left = before;
                dropped_tracks.push(dropped(track, TrackDropReason::Unsupported { reason }));
            }
            Err(error) => return Err(error.into()),
        }
    }
    for d in &movie.dropped {
        dropped_tracks.push(DroppedTrack {
            stream_index: d.stream_index,
            track_id: d.track_id,
            reason: TrackDropReason::CodecNotAllowed,
        });
    }

    if options.enable_first_tracks {
        for kind in [TrackKind::Video, TrackKind::Audio] {
            let mut tracks = plans.iter_mut().filter(|p| p.track.kind == kind);
            if let Some(first) = tracks.next()
                && tracks.all(|p| p.header.flags & TRACK_ENABLED == 0)
            {
                first.header.flags |= TRACK_ENABLED;
            }
        }
    }
    if options.rebuild_durations
        && plans
            .iter()
            .any(|p| !matches!(p.track.edit_list, EditList::None | EditList::Simple { .. }))
    {
        return Err(unsupported("rebuilt durations need supported source edit timing").into());
    }
    if shifted {
        if movie.has_fragments() {
            return Err(unsupported("an origin of a fragmented source").into());
        }
        let edits = plans.len().saturating_mul(2 * core::mem::size_of::<Edit>());
        retained.charge(edits as u64, 0)?;
    }

    // Pass 1: the output tables, one stream at a time.
    let mut cleared = Vec::new();
    let movie_created = match options.metadata {
        Metadata::Sanitize(keep) if !keep.creation_times => {
            if movie.creation_time != 0 {
                cleared.push(Cleared {
                    stream_index: None,
                    field: ClearedField::CreationTime,
                });
            }
            0
        }
        _ => movie.creation_time,
    };
    let mut muxer = Muxer::new(
        FileType {
            major: FourCc(*b"isom"),
            minor: 0,
            compatible: Vec::new(),
        },
        MovieHeader {
            timescale: movie.timescale,
            creation_time: movie_created,
            boxes: Vec::new(),
        },
        limits,
    )?;
    let mut budget = Budget::new(limits);
    if options.interleave_packets
        && plans.len() > 1
        && plans.iter().any(|plan| plan.track.kind == TrackKind::Video)
    {
        muxer.interleave_packets()?;
        if options.round_delays {
            muxer.round_delays();
        }
    }
    let mut kept: Vec<Kept<'_>> = Vec::new();
    for mut plan in plans {
        let (input_movie, input_source) = if plan.input == 0 {
            (&movie, &mut source)
        } else {
            (
                other_movies
                    .get(plan.input.saturating_sub(1))
                    .ok_or_else(overflow)?,
                other_sources
                    .get_mut(plan.input.saturating_sub(1))
                    .ok_or_else(overflow)?,
            )
        };
        let before = budget.used();
        let index = muxer.add_track(plan.header)?;
        let listed = match (plan.replaced, &replacement, &audio) {
            (Some(Replaced::Video), Some(r), _) => {
                list_replaced(&mut muxer, index, r.samples, r.last_duration)
                    .map(|first| (first, 0, 0, None))
            }
            (Some(Replaced::Audio), _, Some(a)) => {
                list_audio(&mut muxer, index, a)?;
                muxer.finish_track(index);
                Ok((0, 0, 0, None))
            }
            (Some(_), _, _) => Err(overflow().into()),
            (None, _, _) => list(
                input_movie,
                plan.track,
                &mut plan.edits,
                plan.declared,
                rebuild_durations,
                &mut muxer,
                index,
                input_source,
                limits,
                &mut budget,
            ),
        };
        match listed {
            Ok((first_dts, composition_end, shown_end, composition_start)) => {
                cleared.extend(plan.cleared);
                let codec = match (plan.replaced, replaced_codec) {
                    (Some(Replaced::Video), Some(codec)) => codec.isobmff(),
                    (Some(Replaced::Audio), _) => {
                        audio_codec.map_or(plan.track.description.codec, |c| c.isobmff())
                    }
                    _ => plan.track.description.codec,
                };
                kept.push(Kept {
                    input: plan.input,
                    track: plan.track,
                    trak: plan.trak,
                    work: budget.used().saturating_sub(before),
                    gone: plan.gone,
                    gone_more: 0,
                    edits: plan.edits,
                    first_dts,
                    composition_end,
                    shown_end,
                    composition_start,
                    codec,
                    replaced: plan.replaced,
                    declared: plan
                        .declared
                        .filter(|_| plan.replaced.is_none() && !rebuild_durations),
                });
            }
            Err(ExtractError::Source(Error::Unsupported { reason }))
                if drop_unsupported && plan.replaced.is_none() && !rebuild_durations =>
            {
                muxer.pop_track();
                retained.left = retained.left.saturating_add(plan.retained);
                dropped_tracks.push(dropped(plan.track, TrackDropReason::Unsupported { reason }));
            }
            Err(error) => return Err(error),
        }
    }
    if kept.is_empty() {
        // The reason of the first stream that could not be copied, if any.
        let reason = dropped_tracks
            .iter()
            .find_map(|d| match d.reason {
                TrackDropReason::Unsupported { reason } => Some(reason),
                _ => None,
            })
            .unwrap_or("no stream can be copied to MP4");
        return Err(Error::Unsupported { reason }.into());
    }
    dropped_tracks.sort_by_key(|d| d.stream_index);

    // The edit lists, in the movie timescale. A fragmented source's track
    // durations and some of its edits are computed from media ticks; where
    // one would round in the source's movie timescale, the movie timescale
    // becomes a common multiple of it and that stream's media timescale,
    // when one fits 32 bits. Most files keep theirs (and 32-bit headers).
    let mut movie_timescale = clock;
    if let Some(numbered) = &numbered {
        // Copied streams keep edits that count in the source's.
        let copied = kept.iter().any(|k| k.replaced.is_none());
        movie_timescale = match lcm(clock, numbered.movie_timescale) {
            _ if !copied => numbered.movie_timescale,
            Some(both) if i32::try_from(both).is_ok() => both,
            _ => clock,
        };
    }
    let movie_of = |k: &Kept<'_>| match k.input.checked_sub(1) {
        None => Ok(&movie),
        Some(rest) => other_movies.get(rest).ok_or_else(overflow),
    };
    // Beside a replaced video a copied stream that can't move keeps them all on
    // the source's timeline.
    let replaced_origin = replacement
        .as_ref()
        .filter(|r| r.origin_ns != 0)
        .and_then(|r| Rational::new(r.origin_ns, 1_000_000_000))
        .filter(|origin| {
            kept.iter()
                .filter(|k| k.replaced.is_none())
                .all(|k| !movie.has_fragments() && delay(&movie, k, *origin).is_ok())
        });
    if replaced_origin.is_none()
        && audio.is_some()
        && replacement.as_ref().is_some_and(|r| r.origin_ns != 0)
    {
        return Err(
            unsupported("an origin that a copied stream beside new audio cannot take").into(),
        );
    }
    if replaced_origin.is_some() {
        for (index, k) in kept.iter_mut().enumerate() {
            if k.replaced.is_none() {
                k.declared = None;
                muxer.set_duration(index, None)?;
            }
        }
    }
    let origin_of = |k: &Kept<'_>| {
        let origin = replaced_origin.or_else(|| origins.get(k.input).copied());
        origin.filter(|o| o.num != 0 && k.replaced.is_none())
    };
    for k in &kept {
        let Some(origin) = origin_of(k) else {
            continue;
        };
        let common = lcm(movie_timescale, k.track.timescale);
        if k.edits.is_empty() {
            movie_timescale = common.ok_or(unsupported(
                "an origin needs an exact 32-bit movie timescale",
            ))?;
        } else if u128::from(delay(movie_of(k)?, k, origin)?)
            .saturating_mul(u128::from(movie_timescale))
            .checked_rem(u128::from(k.track.timescale))
            .is_some_and(|r| r != 0)
        {
            movie_timescale = common.unwrap_or(movie_timescale);
        }
    }
    if movie.has_fragments() {
        for (index, k) in kept
            .iter()
            .enumerate()
            .filter(|(_, k)| k.replaced.is_none())
        {
            let sum = muxer.duration(index).ok_or_else(overflow)?;
            let computed = computed_ticks(&k.edits, k.first_dts, sum, k.composition_end);
            let rounds = computed.iter().flatten().any(|ticks| {
                u128::from(*ticks)
                    .saturating_mul(u128::from(movie_timescale))
                    .checked_rem(u128::from(k.track.timescale))
                    .is_some_and(|r| r != 0)
            });
            if rounds {
                movie_timescale =
                    lcm(movie_timescale, k.track.timescale).unwrap_or(movie_timescale);
            }
        }
    }
    // The replaced stream's edits, in media ticks where they are computed;
    // where one would round, the movie timescale grows the same way.
    let mut replaced_edits = None;
    for (index, k) in kept
        .iter()
        .enumerate()
        .filter(|(_, k)| k.replaced == Some(Replaced::Video) && numbered.is_none())
    {
        let Some(r) = replacement.as_ref() else {
            continue;
        };
        // The end of the frame presented last (the last of them on a tie).
        let end = durations(r.samples, r.last_duration)
            .max_by_key(|(s, _)| s.presentation_time)
            .and_then(|(s, duration)| {
                s.presentation_time
                    .checked_add(i64::from(duration))?
                    .checked_sub(k.first_dts)
            })
            .and_then(|end| u64::try_from(end).ok())
            .ok_or_else(overflow)?;
        let p_min = r
            .samples
            .iter()
            .map(|s| s.presentation_time)
            .min()
            .ok_or_else(overflow)?;
        let source_first = match k.track.edit_list {
            EditList::Simple { .. } if r.own_timeline.is_none() => {
                first_composition(&movie, k.track, &mut source, limits, &mut budget)?
            }
            _ => None,
        };
        let planned = match r.own_timeline {
            Some(own) => {
                let source = match (own, k.track.edit_list) {
                    (OwnEnd::SourceEdit, EditList::Simple { segment, .. }) => Some(segment),
                    _ => None,
                };
                Some(ReplacedEdits::own(k.first_dts, p_min, end, source)?)
            }
            None => match ReplacedEdits::plan(k.track, k.first_dts, p_min, source_first, end)? {
                None if replaced_origin.is_some() => {
                    Some(ReplacedEdits::own(k.first_dts, p_min, end, None)?)
                }
                planned => planned,
            },
        };
        // A switch would move the computed values of a fragmented source's
        // other tracks that round in the movie timescale (the plain remux
        // rounds them there): it is left out then, and the replaced
        // stream's empty edit rounds instead.
        let others_round = others_round(&movie, &kept, &muxer, movie_timescale);
        if !others_round
            && planned
                .as_ref()
                .is_some_and(|p| p.rounds(movie_timescale, k.track.timescale))
        {
            movie_timescale = lcm(movie_timescale, k.track.timescale).unwrap_or(movie_timescale);
        }
        replaced_edits = Some((index, planned));
    }
    // The audio replacement's edits, the same way.
    if let Some(a) = &audio {
        if numbered.is_none()
            && !audio_edits_exact(a, movie_timescale)
            && !others_round(&movie, &kept, &muxer, movie_timescale)
        {
            movie_timescale = lcm(movie_timescale, a.timescale).unwrap_or(movie_timescale);
        }
    }
    // The lengths of edits to the end of the fragments come last: they may
    // round, and the timescale that every other time got stays a factor.
    for k in kept.iter().filter(|k| k.replaced.is_none()) {
        let Some(length) = open_length(&movie, &k.edits, k.first_dts, k.shown_end) else {
            continue;
        };
        let rounds = u128::from(length)
            .saturating_mul(u128::from(movie_timescale))
            .checked_rem(u128::from(k.track.timescale))
            .is_some_and(|r| r != 0);
        if rounds {
            movie_timescale = lcm(movie_timescale, k.track.timescale)
                .filter(|common| !capped || i32::try_from(*common).is_ok())
                .unwrap_or(movie_timescale);
        }
    }
    if capped && i32::try_from(movie_timescale).is_err() {
        return Err(unsupported("a movie timescale above 31 bits").into());
    }
    muxer.set_movie_timescale(movie_timescale)?;
    if movie_timescale != clock {
        muxer.readable_timescale();
    }
    if !movie.has_fragments() {
        // The declared track durations, set in the source's movie ticks.
        for (index, k) in kept.iter().enumerate() {
            let factor = movie_timescale / movie_of(k)?.timescale.max(1);
            if let Some(declared) = k.declared.filter(|_| factor != 1) {
                let scaled = declared
                    .checked_mul(u64::from(factor))
                    .ok_or_else(overflow)?;
                muxer.set_duration(index, Some(scaled))?;
            }
        }
    }
    for (index, k) in kept.iter().enumerate() {
        let factor = movie_timescale / movie_of(k)?.timescale.max(1);
        if let Some(origin) = origin_of(k) {
            muxer.set_edits(
                index,
                shifted_edits(movie_of(k)?, k, origin, factor, movie_timescale)?,
            )?;
            continue;
        }
        if k.replaced == Some(Replaced::Audio) {
            let edits = match &audio {
                Some(a) => audio_edits(a, movie_timescale)?,
                None => Vec::new(),
            };
            muxer.set_edits(index, edits)?;
            continue;
        }
        if k.replaced.is_some() {
            let edits = match (&numbered, &replaced_edits) {
                (Some(n), _) => {
                    let scaled = n.edits.iter().map(|edit| {
                        Ok(Edit {
                            duration: rescale(edit.duration, n.movie_timescale, movie_timescale)?,
                            ..*edit
                        })
                    });
                    scaled.collect::<Result<_, Error>>()?
                }
                (_, Some((i, Some(planned)))) if *i == index => {
                    let mut edits = planned.edits(factor, movie_timescale, k.track.timescale)?;
                    if let (Some(origin), Some(first)) = (replaced_origin, edits.first_mut())
                        && first.media_time == -1
                    {
                        let ticks = origin.num.checked_mul(i128::from(movie_timescale));
                        let origin = ticks
                            .and_then(|ticks| Rational::new(ticks, origin.den))
                            .and_then(|ticks| u64::try_from(ticks.round()).ok())
                            .ok_or_else(overflow)?;
                        first.duration = first.duration.saturating_sub(origin);
                        edits.retain(|edit| edit.duration > 0);
                    }
                    edits
                }
                _ => Vec::new(),
            };
            muxer.set_edits(index, edits)?;
            continue;
        }
        let source_edits = k
            .edits
            .iter()
            .map(|e| {
                Ok(Edit {
                    duration: e
                        .duration
                        .checked_mul(u64::from(factor))
                        .ok_or_else(overflow)?,
                    ..*e
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let edits = edits(
            &movie,
            k.track,
            movie_timescale,
            &source_edits,
            k.first_dts,
            k.shown_end,
            k.composition_end,
        );
        muxer.set_edits(index, edits?)?;
    }

    // The optional boxes of the kept streams and of the movie.
    let fragmented = movie.has_fragments();
    let sanitize = match options.metadata {
        Metadata::Copy => None,
        Metadata::Sanitize(keep) => Some(keep),
    };
    let mut described = file.boxes;
    // Apple's gapless item describes the packets of the first input. Readers
    // would cut any other audio by it, beside its own edit list.
    let mut sounds = kept.iter().filter(|k| k.track.kind == TrackKind::Audio);
    let encoded_sound =
        encoded_sound || sounds.clone().any(|k| k.replaced == Some(Replaced::Audio));
    let false_tags = if encoded_sound {
        FalseTags::Extent
    } else if sounds.any(|k| k.input != 0 || k.replaced.is_some()) {
        FalseTags::Gapless
    } else {
        FalseTags::None
    };
    for (index, k) in kept.iter_mut().enumerate() {
        retained.report = k.input == 0;
        let source = if k.input == 0 {
            &mut source
        } else {
            other_sources
                .get_mut(k.input.saturating_sub(1))
                .ok_or_else(overflow)?
        };
        let stream = Some(k.track.stream_index);
        let trak_path = Path::top().with(FourCc(*b"moov")).with(FourCc(*b"trak"));
        if let Some(keep) = sanitize {
            let rewritten = describe(
                &mut *source,
                limits,
                keep,
                &mut described,
                trak_path,
                &k.trak.tags,
                &mut |r| note(&mut k.gone, &mut k.gone_more, Gone::removed(r)),
            )?;
            muxer.set_boxes(index, rewrite(&rewritten)?.into_iter().collect())?;
        } else {
            let tags = tags_without(
                stream,
                &k.trak.tags,
                Exclude::Values {
                    values: &BTreeSet::new(),
                    false_tags: match k.replaced {
                        Some(Replaced::Audio) => FalseTags::Extent,
                        _ if encoded_sound => FalseTags::Gapless,
                        _ => FalseTags::None,
                    },
                },
                &mut *source,
                &mut retained,
                &mut Covers::default(),
                &mut |g| note(&mut k.gone, &mut k.gone_more, g),
            )?;
            muxer.set_boxes(index, tags)?;
            if let Some(name) = &k.track.handler_name {
                muxer.set_handler_name(index, name.clone())?;
            }
        }
        // Per-sample information stays valid when every sample is copied in
        // order; a fragmented source has more of it in its fragments, which
        // the output does not carry, so there it is left out.
        let stbl_path = trak_path
            .with(FourCc(*b"mdia"))
            .with(FourCc(*b"minf"))
            .with(FourCc(*b"stbl"));
        // A replaced stream's per-sample information describes the old
        // samples.
        if fragmented || k.replaced.is_some() {
            for header in &k.trak.sample_info {
                k.gone.push(Gone::not_carried(stbl_path, *header));
            }
            if let (Some(Replaced::Audio), Some(a)) = (k.replaced, &audio) {
                let samples = muxer.samples(index).ok_or_else(overflow)?;
                muxer.set_sample_table_boxes(index, roll_boxes(samples, a.roll))?;
            }
        } else {
            let info = copy_boxes(
                stream,
                stbl_path,
                &k.trak.sample_info,
                &mut *source,
                &mut retained,
            )?;
            muxer.set_sample_table_boxes(index, info)?;
        }
    }
    let (mut movie_gone, mut movie_more) = (Vec::new(), 0u64);
    let mut covers = Covers::default();
    retained.report = true;
    if let Some(keep) = sanitize {
        let rewritten = describe(
            &mut source,
            limits,
            keep,
            &mut described,
            Path::top().with(FourCc(*b"moov")),
            &file.tags,
            &mut |r| note(&mut movie_gone, &mut movie_more, Gone::removed(r)),
        )?;
        muxer.set_movie_boxes(rewrite(&rewritten)?.into_iter().collect())?;
    } else {
        // Boxes past the last copied one are left out with their pictures.
        let more = file.more_tags.clone().unwrap_or_default();
        let left_out = options.left_out_covers.iter().copied();
        let left_out = left_out.filter(|at| !more.contains(at));
        let movie_tags = tags_without(
            None,
            &file.tags,
            Exclude::Values {
                values: &left_out.collect(),
                false_tags,
            },
            &mut source,
            &mut retained,
            &mut covers,
            &mut |g| note(&mut movie_gone, &mut movie_more, g),
        )?;
        muxer.set_movie_boxes(movie_tags)?;
    }
    if options.ffmpeg_brands {
        muxer.set_ffmpeg_file_type()?;
    } else {
        muxer.set_file_type(file_type(&kept))?;
    }

    // The copy pass lists every kept stream again, with the work the first
    // listing took; both passes together stay within `max_sample_work`.
    let copy_work = kept
        .iter()
        .try_fold(0u64, |sum, k| sum.checked_add(k.work))
        .ok_or_else(overflow)?;
    if copy_work > limits.max_sample_work.saturating_sub(budget.used()) {
        return Err(Error::LimitExceeded {
            limit: LimitKind::SampleWork,
            offset: 0,
        }
        .into());
    }
    if let Some(policy) = options.copied_audio_bit_rate {
        let mut spare = limits
            .max_sample_work
            .saturating_sub(budget.used())
            .saturating_sub(copy_work);
        for (index, k) in kept.iter().enumerate() {
            if k.replaced.is_some() {
                continue;
            }
            let clock = match k.track.description.codec {
                Codec::Aac | Codec::Opus => None,
                Codec::Mp3 if k.input == 0 && k.work <= spare => {
                    spare -= k.work;
                    let Some(clock) = mp3_clock(
                        &movie,
                        k.track,
                        &mut source,
                        limits,
                        k.work,
                        muxer.samples(index).unwrap_or(0),
                    ) else {
                        continue;
                    };
                    Some(clock)
                }
                _ => continue,
            };
            let growth = muxer.set_audio_bit_rate(index, policy, clock, retained.left, limits)?;
            retained.charge(growth, 0)?;
        }
    }
    let (dropped_boxes, not_listed) = report(&file, &movie_gone, &kept, &retained);
    let not_listed = kept
        .iter()
        .filter(|k| k.input == 0)
        .fold(not_listed.saturating_add(movie_more), |n, k| {
            n.saturating_add(k.gone_more)
        });
    let metadata_too_large = retained.movie_too_large();
    let mut uncopied_metadata = retained.uncopied();
    uncopied_metadata.extend(file.more_tags.clone());
    drop(retained);

    // `ffmpeg` writes the chapters before the timecodes.
    let clock = chapters::clock(kept.iter().map(|k| k.track.timescale));
    let chapters =
        ChapterTrack::add_that_fits(&options.chapters, &mut muxer, clock, movie_timescale)?;
    let replaced_titles = chapters.as_ref().map_or(0, |track| track.replaced_titles);
    let first_timecode = muxer.track_count();
    let mut timecodes = Vec::new();
    for (n, t) in options.timecodes.iter().enumerate() {
        if kept
            .get(t.stream)
            .is_none_or(|k| k.track.kind != TrackKind::Video)
            || options
                .timecodes
                .iter()
                .take(n)
                .any(|other| other.stream == t.stream)
        {
            return Err(Error::NoSuchTrack.into());
        }
        match t.timecode.add(&mut muxer, t.stream) {
            Ok(track) => timecodes.push((t.stream, track)),
            Err(Error::LimitExceeded { .. } | Error::Overflow { .. }) => {
                timecodes.clear();
                while muxer.track_count() > first_timecode {
                    muxer.pop_track();
                }
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    for (video, track) in timecodes {
        muxer.refer(video, *b"tmcd", track)?;
    }

    let head = muxer.write_head_with(&mut out, &covers, &mut |out, offset, len| {
        covers::fill(&mut source, out, (offset, len))
    })?;

    // Pass 2: the samples, in the order of the chunks in `mdat`.
    let shared: Vec<RefCell<S>> = std::iter::once(source)
        .chain(other_sources)
        .map(RefCell::new)
        .collect();
    let mut budgets: Vec<(Limits, Budget)> = Vec::new();
    budgets
        .try_reserve_exact(kept.len())
        .map_err(|_| overflow())?;
    for k in &kept {
        let copy_limits = Limits {
            max_sample_work: k.work,
            ..*limits
        };
        budgets.push((copy_limits, Budget::new(&copy_limits)));
    }
    if replacement.is_some() || audio.is_some() {
        // Its own loop, so that the plain remux's stays as it was.
        copy_replaced(
            &movie,
            &kept,
            &muxer,
            shared.first().ok_or_else(overflow)?,
            &mut budgets,
            replacement.map(|r| r.data),
            audio.map(|a| a.data),
            chapters.as_ref(),
            &mut out,
        )?;
    } else {
        let mut cursors: Vec<Cursor<'_, S>> = Vec::new();
        cursors
            .try_reserve_exact(kept.len())
            .map_err(|_| overflow())?;
        for (k, (copy_limits, budget)) in kept.iter().zip(budgets.iter_mut()) {
            let input_movie = if k.input == 0 {
                &movie
            } else {
                other_movies
                    .get(k.input.saturating_sub(1))
                    .ok_or_else(overflow)?
            };
            let input_source = shared.get(k.input).ok_or_else(overflow)?;
            cursors.push(Cursor {
                input: k.input,
                packets: input_movie.packets(
                    k.track.index,
                    Shared(input_source),
                    copy_limits,
                    budget,
                )?,
                copied: 0,
            });
        }
        let mut windows: Vec<CopyWindow> = shared.iter().map(|_| CopyWindow::new()).collect();
        let mut chapter_samples = chapters.as_ref().map(ChapterTrack::cursor);
        muxer.for_each_chunk(|track, samples| -> Result<(), ExtractError> {
            if let Some(chapters) = chapter_samples.as_mut().filter(|_| track == kept.len()) {
                let next = chapters.next(samples).ok_or_else(overflow)?;
                return Ok(out.write_all(next)?);
            }
            if let Some(t) = track
                .checked_sub(first_timecode)
                .and_then(|i| options.timecodes.get(i))
            {
                out.write_all(&t.timecode.sample())?;
                return Ok(());
            }
            let cursor = cursors.get_mut(track).ok_or_else(overflow)?;
            for _ in 0..samples {
                let packet = cursor.packets.next().ok_or(ExtractError::SourceChanged)??;
                if muxer.sample_size(track, cursor.copied) != Some(packet.size) {
                    return Err(ExtractError::SourceChanged);
                }
                let window = windows.get_mut(cursor.input).ok_or_else(overflow)?;
                let input_source = shared.get(cursor.input).ok_or_else(overflow)?;
                window.copy(
                    &mut Shared(input_source),
                    packet.offset,
                    packet.size,
                    &mut out,
                )?;
                cursor.copied = cursor
                    .copied
                    .checked_add(1)
                    .ok_or(ExtractError::SourceChanged)?;
            }
            Ok(())
        })?;
        for (index, cursor) in cursors.iter().enumerate() {
            if muxer.samples(index) != Some(cursor.copied) {
                return Err(ExtractError::SourceChanged);
            }
        }
        drop((cursors, windows));
    }
    out.flush()?;

    let mut tracks = Vec::new();
    for (index, k) in kept.iter().enumerate() {
        tracks.push(RemuxTrack {
            stream_index: k.track.stream_index,
            source_track_id: k.track.track_id,
            track_id: u32::try_from(index)
                .ok()
                .and_then(|i| i.checked_add(1))
                .ok_or_else(overflow)?,
            kind: k.track.kind,
            codec: k.codec,
            samples: muxer.samples(index).ok_or_else(overflow)?,
            timescale: muxer.header(index).ok_or_else(overflow)?.timescale,
            duration: muxer.duration(index).ok_or_else(overflow)?,
            replaced: k.replaced.is_some(),
        });
    }
    Ok(RemuxSummary {
        tracks,
        dropped_tracks,
        dropped_boxes,
        dropped_boxes_not_listed: not_listed,
        uncopied_metadata,
        metadata_too_large,
        replaced_titles,
        cleared,
        source_moov_first: file.moov_first,
        bytes_written: head.total(),
    })
}

/// Rewrites `source` as an MP4 file written to `out` keeping only
/// allowlisted boxes (`docs/design/sanitize.md`): [`remux_mp4`] with
/// [`Metadata::Sanitize`]. No `udta` or `meta` box of the movie or a track is
/// written, only allowlisted sample entry children, no compressor name, and
/// the header fields `keep` does not keep are cleared. The summary lists
/// every box removed, with what a metadata item describes, and every field
/// cleared. Every stream that MP4 can carry is kept, with every sample.
pub fn sanitize_mp4<S: Source, W: Write>(
    source: S,
    limits: &Limits,
    allowlist: &Allowlist,
    keep: Keep,
    out: W,
) -> Result<RemuxSummary, ExtractError> {
    let options = RemuxOptions {
        metadata: Metadata::Sanitize(keep),
        ..RemuxOptions::default()
    };
    remux_mp4(source, limits, allowlist, &options, out)
}

fn mp3_clock<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
    work: u64,
    expected: u32,
) -> Option<(u64, u32)> {
    let limits = Limits {
        max_sample_work: work,
        ..*limits
    };
    let mut budget = Budget::new(&limits);
    let mut packets = movie
        .packets(track.index, source, &limits, &mut budget)
        .ok()?;
    let (mut clock, mut samples, mut count) = (None, 0u64, 0u32);
    while let Some(packet) = packets.next() {
        let packet = packet.ok()?;
        if packet.size < 4 || count >= expected {
            return None;
        }
        let mut bytes = [0; 4];
        packets
            .source_mut()
            .read_exact_at(packet.offset, &mut bytes)
            .ok()?;
        let header = coreav_audio::mp3::Header::parse(&bytes).ok()?;
        if header.frame_bytes()? != usize::try_from(packet.size).ok()? {
            return None;
        }
        let current = (header.version, header.sample_rate);
        if clock.is_some_and(|previous| previous != current) {
            return None;
        }
        clock = Some(current);
        samples = samples.checked_add(u64::try_from(header.samples()).ok()?)?;
        count = count.checked_add(1)?;
    }
    let (_, rate) = clock?;
    (count == expected && samples != 0).then_some((samples, rate))
}

fn dropped(track: &Track, reason: TrackDropReason) -> DroppedTrack {
    DroppedTrack {
        stream_index: track.stream_index,
        track_id: track.track_id,
        reason,
    }
}

/// One kept stream's listing in the copy pass.
struct Cursor<'a, S: Source> {
    input: usize,
    packets: Packets<'a, Shared<'a, S>>,
    copied: u32,
}

/// A replacement's data in the copy pass: its next sample, that sample's
/// offset, and a window of its own.
struct Feed<R> {
    data: R,
    copied: u32,
    offset: u64,
    window: CopyWindow,
}

/// Pass 2 with replaced streams: the source's kept streams are listed
/// again as in the plain remux; each replacement's samples are read from
/// its data (`video`, `audio`) in order, through a window of their own.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn copy_replaced<S: Source, R: Source, W: Write>(
    movie: &Movie,
    kept: &[Kept<'_>],
    muxer: &Muxer,
    shared: &RefCell<S>,
    budgets: &mut [(Limits, Budget)],
    video: Option<R>,
    audio: Option<R>,
    chapters: Option<&ChapterTrack>,
    out: &mut W,
) -> Result<(), ExtractError> {
    let feed = |data| Feed {
        data,
        copied: 0,
        offset: 0,
        window: CopyWindow::new(),
    };
    let (mut video, mut audio) = (video.map(feed), audio.map(feed));
    // `None` for a replaced stream.
    let mut cursors: Vec<Option<Cursor<'_, S>>> = Vec::new();
    cursors
        .try_reserve_exact(kept.len())
        .map_err(|_| overflow())?;
    for (k, (copy_limits, budget)) in kept.iter().zip(budgets.iter_mut()) {
        cursors.push(if k.replaced.is_some() {
            None
        } else {
            Some(Cursor {
                input: 0,
                packets: movie.packets(k.track.index, Shared(shared), copy_limits, budget)?,
                copied: 0,
            })
        });
    }
    let mut window = CopyWindow::new();
    let mut chapters = chapters.map(ChapterTrack::cursor);
    muxer.for_each_chunk(|track, samples| -> Result<(), ExtractError> {
        if let Some(chapters) = chapters.as_mut().filter(|_| track == kept.len()) {
            let next = chapters.next(samples).ok_or_else(overflow)?;
            return Ok(out.write_all(next)?);
        }
        let cursor = cursors.get_mut(track).ok_or_else(overflow)?;
        for _ in 0..samples {
            let Some(cursor) = cursor.as_mut() else {
                let feed = match kept.get(track).and_then(|k| k.replaced) {
                    Some(Replaced::Video) => video.as_mut(),
                    Some(Replaced::Audio) => audio.as_mut(),
                    None => None,
                }
                .ok_or(ExtractError::SourceChanged)?;
                let size = muxer
                    .sample_size(track, feed.copied)
                    .ok_or(ExtractError::SourceChanged)?;
                feed.window
                    .copy(&mut feed.data, feed.offset, size, &mut *out)?;
                feed.offset = feed
                    .offset
                    .checked_add(u64::from(size))
                    .ok_or(ExtractError::SourceChanged)?;
                feed.copied = feed
                    .copied
                    .checked_add(1)
                    .ok_or(ExtractError::SourceChanged)?;
                continue;
            };
            let packet = cursor.packets.next().ok_or(ExtractError::SourceChanged)??;
            if muxer.sample_size(track, cursor.copied) != Some(packet.size) {
                return Err(ExtractError::SourceChanged);
            }
            window.copy(&mut Shared(shared), packet.offset, packet.size, &mut *out)?;
            cursor.copied = cursor
                .copied
                .checked_add(1)
                .ok_or(ExtractError::SourceChanged)?;
        }
        Ok(())
    })?;
    for (index, cursor) in cursors.iter().enumerate() {
        let copied = match (cursor, kept.get(index).and_then(|k| k.replaced)) {
            (Some(c), _) => Some(c.copied),
            (None, Some(Replaced::Video)) => video.as_ref().map(|f| f.copied),
            (None, Some(Replaced::Audio)) => audio.as_ref().map(|f| f.copied),
            (None, None) => None,
        };
        if copied.is_none() || muxer.samples(index) != copied {
            return Err(ExtractError::SourceChanged);
        }
    }
    Ok(())
}

/// A stream that will be copied, before its samples are listed.
struct Plan<'m> {
    input: usize,
    track: &'m Track,
    trak: &'m TrakScan,
    header: TrackHeader,
    /// The source's edit list as stored.
    edits: Vec<Edit>,
    /// The track header duration as stored, when it is used.
    declared: Option<u64>,
    /// Metadata bytes charged for the plan, refunded if the stream is
    /// dropped later.
    retained: u64,
    /// Boxes of the sample entry that the output leaves out.
    gone: Vec<Gone>,
    /// Header fields that sanitization clears.
    cleared: Vec<Cleared>,
    /// The stream's samples are a replacement's.
    replaced: Option<Replaced>,
}

/// A box of the source that the output leaves out, and why.
pub(crate) struct Gone {
    skipped: Skipped,
    reason: BoxDropReason,
    kind: Option<MetadataKind>,
    name: Option<String>,
}

impl Gone {
    /// Where the box is in the source.
    pub(crate) fn place(&self) -> Range<u64> {
        self.skipped.header.offset..self.skipped.header.end()
    }

    /// Whether it is a whole `udta` or `meta` box.
    pub(crate) fn is_metadata_box(&self) -> bool {
        matches!(&self.skipped.header.kind.0, b"udta" | b"meta")
    }

    fn not_carried(parent: Path, header: BoxHeader) -> Self {
        Self {
            skipped: Skipped { parent, header },
            reason: BoxDropReason::NotCarried,
            kind: None,
            name: None,
        }
    }

    fn removed(r: Removed) -> Self {
        Self {
            skipped: r.skipped,
            reason: BoxDropReason::Sanitized,
            kind: r.kind,
            name: r.name,
        }
    }

    fn sanitized(parent: Path, header: BoxHeader) -> Self {
        Self {
            skipped: Skipped { parent, header },
            reason: BoxDropReason::Sanitized,
            kind: Some(MetadataKind::Other),
            name: None,
        }
    }
}

/// Adds `gone` to `list` while it is shorter than [`MAX_REPORTED`], else
/// counts it in `more`: the summary lists no more than that, and a source
/// with many metadata items keeps no more in memory.
fn note(list: &mut Vec<Gone>, more: &mut u64, gone: Gone) {
    if list.len() < MAX_REPORTED {
        list.push(gone);
    } else {
        *more = more.saturating_add(1);
    }
}

/// A stream whose tables are built.
struct Kept<'m> {
    input: usize,
    track: &'m Track,
    trak: &'m TrakScan,
    /// Sample work of its listing.
    work: u64,
    gone: Vec<Gone>,
    /// Removed metadata beyond those in `gone`.
    gone_more: u64,
    /// The source's edit list as stored, and the first decode time.
    edits: Vec<Edit>,
    first_dts: i64,
    /// Where the frame presented last ends, in media ticks from the first
    /// decode time (0 for a replacement's samples).
    composition_end: u64,
    /// The same with [`shown_last`]'s duration for that frame, for an edit
    /// that lasts to the end of the fragments.
    shown_end: u64,
    composition_start: Option<i64>,
    /// The output's codec: the source's, or the replacement's.
    codec: Codec,
    /// The stream's samples are a replacement's.
    replaced: Option<Replaced>,
    /// The track header duration set from the source, in its movie ticks.
    declared: Option<u64>,
}

/// Metadata bytes kept so far, against `max_retained_bytes`, and the
/// optional boxes left out for size.
pub(crate) struct Retained {
    report: bool,
    left: u64,
    too_large: Vec<(Option<usize>, Skipped)>,
    /// Whether an extraction cut a box where its children stop parsing.
    cut: bool,
}

impl Retained {
    /// Where the movie's own boxes left out for size are in the source.
    pub(crate) fn uncopied(&self) -> Vec<Range<u64>> {
        let movie = self.too_large.iter().filter(|(stream, _)| stream.is_none());
        movie
            .map(|(_, skipped)| skipped.header.offset..skipped.header.end())
            .collect()
    }

    /// Whether one of the movie's own boxes was left out for size.
    pub(crate) fn movie_too_large(&self) -> bool {
        self.too_large.iter().any(|(stream, _)| stream.is_none())
    }

    /// Whether no box was left out for size or cut.
    pub(crate) fn copied_all(&self) -> bool {
        self.too_large.is_empty() && !self.cut
    }

    pub(crate) fn new(limits: &Limits) -> Self {
        Self {
            report: true,
            left: limits.max_retained_bytes,
            too_large: Vec::new(),
            cut: false,
        }
    }

    /// Charges `bytes`, or fails when they exceed what is left.
    fn charge(&mut self, bytes: u64, offset: u64) -> Result<(), Error> {
        self.left = self.left.checked_sub(bytes).ok_or(Error::LimitExceeded {
            limit: LimitKind::RetainedBytes,
            offset,
        })?;
        Ok(())
    }

    /// The payload of `header` (with a `uuid` box's extended type), or
    /// `None` when it is larger than what is left.
    fn read<S: Source>(
        &mut self,
        source: &mut S,
        header: &BoxHeader,
    ) -> Result<Option<Vec<u8>>, Error> {
        let uuid = if header.kind.0 == *b"uuid" { 16 } else { 0 };
        let start = header.payload_offset().saturating_sub(uuid);
        let len = header.end().saturating_sub(start);
        if len > self.left {
            return Ok(None);
        }
        let size = usize::try_from(len).map_err(|_| overflow())?;
        // A read of at least 64 KiB, or to the end of the source, goes
        // straight to this buffer through a `BufferedSource`; a smaller one
        // would grow its window and leave a second copy of the box there
        // for the rest of the remux. So a box above 4 KiB is read with that
        // much and trimmed, before the copy window exists.
        let available = source.len()?.saturating_sub(start);
        let read = if size > SMALL_BOX {
            usize::try_from(available.min(DIRECT_READ as u64))
                .map_err(|_| overflow())?
                .max(size)
        } else {
            size
        };
        let mut payload = Vec::new();
        if payload.try_reserve_exact(read).is_err() {
            return Ok(None);
        }
        payload.resize(read, 0);
        source.read_exact_at(start, &mut payload)?;
        payload.truncate(size);
        payload.shrink_to_fit();
        self.left = self.left.saturating_sub(len);
        Ok(Some(payload))
    }
}

/// Which items a remux leaves out as they are false for its sound.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FalseTags {
    None,
    /// Every `iTunSMPB` item ([`describes_sound`]), which counts the samples of
    /// other sound.
    Gapless,
    /// Those that measure the source ([`describes_extent`]), for sound that
    /// was encoded.
    Extent,
}

/// Which item list entries [`tags_without`] leaves out.
#[derive(Clone, Copy)]
pub(crate) enum Exclude<'a> {
    /// The `data` values that start at the offsets `values` (the cover
    /// pictures of streams a remux does not carry), each of which must be
    /// found, and the `false_tags`.
    Values {
        values: &'a BTreeSet<u64>,
        false_tags: FalseTags,
    },
    /// Every cover entry ([`metadata::is_cover_entry`]: `covr`, or keyed
    /// artwork), whole, and the item box that starts at `item`. A `meta`
    /// box whose `keys` box does not hold every key it counts is left out.
    /// A user data, metadata or item list box whose children do not parse
    /// to its end is cut where they stop, so that no such item is copied
    /// unseen, and a box `item` lies in is left out when the walk does not
    /// reach the item. A cover whose value starts at an offset of `keep`
    /// stays.
    Extraction {
        item: Option<u64>,
        keep: &'a BTreeSet<u64>,
    },
    /// As [`Exclude::Extraction`] with no cover to keep, and everything that
    /// is not known to be true for a part of the source: boxes other than those
    /// of [`Level::holds_for_a_part`], and items that measure the whole
    /// ([`describes_extent`]). Nothing is left of a box without tags.
    Cut,
}

impl Exclude<'_> {
    /// Whether the cover picture at `value` stays.
    fn keeps(self, value: u64) -> bool {
        match self {
            Self::Values { values, .. } => !values.contains(&value),
            Self::Extraction { keep, .. } => keep.contains(&value),
            Self::Cut => false,
        }
    }
}

/// The `udta` and `meta` boxes `tags` of the track of stream `stream`, or of
/// the movie, as stored, without the item list entries
/// `exclude` names ([`without_covers`]); each box left out goes to
/// `gone`, and a box larger than what `retained` leaves is left out and
/// listed there. Fails with [`Error::NoSuchTrack`] when an offset of
/// [`Exclude::Values`] starts no `data` value of those boxes, unless it
/// lies in a box left out for size.
pub(crate) fn tags_without<S: Source>(
    stream: Option<usize>,
    tags: &[BoxHeader],
    exclude: Exclude<'_>,
    source: &mut S,
    retained: &mut Retained,
    covers: &mut Covers,
    gone: &mut dyn FnMut(Gone),
) -> Result<Vec<RawBox>, Error> {
    let movie = Path::top().with(FourCc(*b"moov"));
    let parent = stream.map_or(movie, |_| movie.with(FourCc(*b"trak")));
    let mut boxes = Vec::new();
    let mut left = Left {
        found: BTreeSet::new(),
        cut: 0,
        tails: false,
        gone,
    };
    for header in tags {
        // Those of the movie: a track has no cover pictures.
        let reduced = if stream.is_none() && header.size > LARGE_BOX {
            covers.reduce(source, header, |value| exclude.keeps(value), retained.left)?
        } else {
            None
        };
        let marked = reduced.is_some();
        let tags = match reduced {
            Some(payload) => {
                retained.charge(payload.len() as u64, header.offset)?;
                vec![RawBox {
                    kind: header.kind,
                    payload,
                }]
            }
            None => copy_boxes(
                stream,
                parent,
                core::slice::from_ref(header),
                source,
                retained,
            )?,
        };
        left.cut = 0;
        for tag in tags {
            let at = header.payload_offset();
            let inside = |offset: &u64| at < *offset && *offset < header.end();
            let edited = match exclude {
                Exclude::Values { values, false_tags }
                    if false_tags == FalseTags::None
                        && !marked
                        && values.range(at..header.end()).next().is_none() =>
                {
                    Edited::Same
                }
                _ => without_covers(
                    Level::of(tag.kind),
                    &tag.payload,
                    at,
                    parent.with(tag.kind),
                    exclude,
                    marked.then_some(&*covers),
                    &[],
                    &mut left,
                )?,
            };
            let removed = matches!(edited, Edited::Removed(_));
            let unreached = match exclude {
                Exclude::Extraction {
                    item: Some(item), ..
                } => inside(&item) && !left.found.contains(&item),
                _ => false,
            };
            if removed || unreached {
                (left.gone)(Gone::not_carried(parent, *header));
                continue;
            }
            if marked {
                covers.marked.push(boxes.len());
            }
            let mut tag = match edited {
                Edited::Changed(payload) => RawBox {
                    kind: tag.kind,
                    payload,
                },
                Edited::Same | Edited::Removed(_) => tag,
            };
            if tag.kind.0 == *b"udta" && !marked {
                make_names_readable(&mut tag.payload);
            }
            boxes.push(tag);
        }
    }
    retained.cut |= left.tails;
    if let Exclude::Values { values, .. } = exclude {
        // A cover inside a box too large to copy is left out with it.
        let too_large = |offset: u64| {
            retained.too_large.iter().any(|(s, skipped)| {
                *s == stream && skipped.header.offset < offset && offset < skipped.header.end()
            })
        };
        if values
            .iter()
            .any(|o| !left.found.contains(o) && !too_large(*o))
        {
            return Err(Error::NoSuchTrack);
        }
    }
    Ok(boxes)
}

/// Writes the names of a user data box as [`item_list::readable_name`] does.
fn make_names_readable(user_data: &mut Vec<u8>) {
    let mut out = Vec::new();
    let (mut copied, mut pos) = (0, 0);
    while let Some(rest) = user_data.get(pos..)
        && let Ok(Parsed::Done(child)) = parse_box_header(rest, 0, rest.len() as u64)
        && let Ok(size) = usize::try_from(child.size)
        && let Some(stored) = rest.get(..size).filter(|stored| !stored.is_empty())
    {
        let end = pos.saturating_add(size);
        let name = stored.get(usize::from(child.header_len)..);
        let name = name.filter(|_| child.kind.0 == *b"name");
        if let Some(name) = name.and_then(item_list::readable_name) {
            out.extend_from_slice(user_data.get(copied..pos).unwrap_or_default());
            out.extend((name.len() as u32 + 8).to_be_bytes());
            out.extend(child.kind.0);
            out.extend(name);
            copied = end;
        }
        pos = end;
    }
    if copied > 0 {
        out.extend_from_slice(user_data.get(copied..).unwrap_or_default());
        *user_data = out;
    }
}

/// Boxes as stored; a box larger than what `max_retained_bytes` leaves is
/// listed as dropped instead.
pub(crate) fn copy_boxes<S: Source>(
    stream: Option<usize>,
    parent: Path,
    tags: &[BoxHeader],
    source: &mut S,
    retained: &mut Retained,
) -> Result<Vec<RawBox>, Error> {
    let mut boxes = Vec::new();
    for header in tags {
        match retained.read(source, header)? {
            Some(payload) => boxes.push(RawBox {
                kind: header.kind,
                payload,
            }),
            None if retained.report => retained.too_large.push((
                stream,
                Skipped {
                    parent,
                    header: *header,
                },
            )),
            None => {}
        }
    }
    Ok(boxes)
}

/// Where a box sits in the item list layout that [`without_covers`] walks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// A user data box (`udta`, ISO/IEC 14496-12 8.10.1).
    UserData,
    /// A metadata box (`meta`, 8.11.1, or QuickTime's without version and
    /// flags).
    Meta,
    /// An item list (`ilst`).
    List,
    /// One entry of an item list: its `data` boxes and others.
    Item,
    /// Anything else, copied as stored.
    Other,
}

impl Level {
    /// The level of a child of the movie box.
    pub(crate) fn of(kind: FourCc) -> Self {
        match &kind.0 {
            b"udta" => Self::UserData,
            b"meta" => Self::Meta,
            _ => Self::Other,
        }
    }

    /// The level of a child of `kind` at this level.
    pub(crate) fn child(self, kind: FourCc) -> Self {
        match (self, &kind.0) {
            (Self::UserData, b"meta") => Self::Meta,
            (Self::UserData | Self::Meta, b"ilst") => Self::List,
            (Self::List, kind) if kind != b"uuid" => Self::Item,
            _ => Self::Other,
        }
    }

    /// Whether a box of `kind` at this level is known to say nothing that a
    /// part of the source makes false, such as a time or an offset.
    fn holds_for_a_part(self, kind: FourCc) -> bool {
        match self {
            Self::UserData => matches!(&kind.0, b"meta" | b"ilst") || PART_ATOMS.contains(&kind.0),
            Self::Meta => matches!(&kind.0, b"hdlr" | b"keys" | b"ilst"),
            Self::List | Self::Item | Self::Other => true,
        }
    }
}

/// The user data boxes that a cut keeps: the text of QuickTime and 3GPP TS
/// 26.244, the item list types that `ffprobe` also reads here, a track's name,
/// the location, and a track's kind (ISO/IEC 14496-12 8.10.4).
#[rustfmt::skip]
const PART_ATOMS: [[u8; 4]; 103] = [
    *b"\xa9ART", *b"\xa9PRD", *b"\xa9alb", *b"\xa9arg", *b"\xa9ark", *b"\xa9aut",
    *b"\xa9chp", *b"\xa9cmt", *b"\xa9cok", *b"\xa9com", *b"\xa9cpy", *b"\xa9day",
    *b"\xa9dir", *b"\xa9dis", *b"\xa9ed1", *b"\xa9ed2", *b"\xa9ed3", *b"\xa9ed4",
    *b"\xa9ed5", *b"\xa9ed6", *b"\xa9ed7", *b"\xa9ed8", *b"\xa9ed9", *b"\xa9enc",
    *b"\xa9fmt", *b"\xa9gen", *b"\xa9grp", *b"\xa9hst", *b"\xa9inf", *b"\xa9isr",
    *b"\xa9lab", *b"\xa9lal", *b"\xa9lyr", *b"\xa9mak", *b"\xa9mal", *b"\xa9mod",
    *b"\xa9nak", *b"\xa9nam", *b"\xa9ope", *b"\xa9pdk", *b"\xa9phg", *b"\xa9prd",
    *b"\xa9prf", *b"\xa9prk", *b"\xa9prl", *b"\xa9req", *b"\xa9snk", *b"\xa9snm",
    *b"\xa9src", *b"\xa9st3", *b"\xa9swf", *b"\xa9swk", *b"\xa9swr", *b"\xa9too",
    *b"\xa9trk", *b"\xa9url", *b"\xa9wrn", *b"\xa9wrt", *b"\xa9xyz",
    *b"aART", *b"akID", *b"apID", *b"catg", *b"cpil", *b"desc", *b"disk", *b"egid",
    *b"FIRM", *b"hdvd", *b"keyw", *b"ldes", *b"manu", *b"modl", *b"pcst", *b"pgap",
    *b"purd", *b"soaa", *b"soal", *b"soar", *b"soco", *b"sonm", *b"sosn", *b"stik",
    *b"trkn", *b"tven", *b"tves", *b"tvnn", *b"tvsh", *b"tvsn",
    *b"albm", *b"auth", *b"clsf", *b"cprt", *b"dscp", *b"gnre", *b"kywd", *b"perf",
    *b"rtng", *b"titl", *b"yrrc",
    *b"kind", *b"loci", *b"name",
];

/// What [`without_covers`] did to a box.
enum Edited {
    Same,
    Removed(BoxDropReason),
    Changed(Vec<u8>),
}

/// What a walk of [`without_covers`] leaves out: the offsets it found, and
/// each box, given to `gone`.
struct Left<'g> {
    found: BTreeSet<u64>,
    /// How much shorter the markers so far are than their `data` boxes.
    cut: u64,
    /// Whether bytes that do not parse were left out.
    tails: bool,
    gone: &'g mut dyn FnMut(Gone),
}

/// The payload of a box at `level` that starts at `at` in the file
/// (under `path`, its own type included), without the item list entries
/// `exclude` names: with [`Exclude::Values`], the `data` boxes whose
/// values start at one of its offsets, an item left with no `data` box, and
/// `iTunSMPB` items unless it keeps them; with [`Exclude::Extraction`], the
/// items without a `data` box that it keeps, a list's entries keyed
/// by `keys` (its `meta` box's) as [`metadata::is_cover_entry`] reads
/// them. Each offset it leaves out is added to `left.found`, and each box
/// to `left.gone`: the item, or the `data` box of an item that stays. A child
/// list that does not parse ends the walk; the bytes after it are kept as
/// stored, except that an extraction cuts them when they could hold a box,
/// and leaves out a `meta` box whose `keys` box does not hold every key it
/// counts. With `covers`, the payload has their markers in place of the `data`
/// boxes of cover pictures, and `at` is short of the offset in the file by
/// `left.cut`; a picture over the limit is left out.
#[allow(clippy::too_many_arguments)]
fn without_covers(
    level: Level,
    payload: &[u8],
    at: u64,
    path: Path,
    exclude: Exclude<'_>,
    covers: Option<&Covers>,
    keys: &[(FourCc, &[u8])],
    left: &mut Left<'_>,
) -> Result<Edited, Error> {
    let start = match level {
        Level::Meta if payload.get(4..8) != Some(b"hdlr".as_slice()) => 4.min(payload.len()),
        Level::UserData | Level::Meta | Level::List | Level::Item => 0,
        Level::Other => return Ok(Edited::Same),
    };
    let mut children = Vec::new();
    let mut pos = start;
    while let Some(child) = payload.get(pos..).and_then(|rest| {
        let offset = at.checked_add(u64::try_from(pos).ok()?)?;
        let room = u64::try_from(rest.len()).ok()?;
        match parse_box_header(rest, offset, room) {
            Ok(Parsed::Done(header)) => Some(header),
            _ => None,
        }
    }) {
        let end = usize::try_from(child.size)
            .ok()
            .and_then(|size| pos.checked_add(size))
            .ok_or_else(overflow)?;
        #[cfg(test)]
        covers::tests::step(1);
        children.push((child, payload.get(pos..end).ok_or_else(overflow)?));
        pos = end;
    }
    let extraction = !matches!(exclude, Exclude::Values { .. });
    let by_name = match exclude {
        Exclude::Values { false_tags, .. } => false_tags != FalseTags::None,
        _ => true,
    };
    let meta_keys = match children.iter().find(|(c, _)| c.kind.0 == *b"keys") {
        Some((child, bytes)) if by_name && level == Level::Meta => {
            let body = bytes
                .get(usize::from(child.header_len)..)
                .ok_or_else(overflow)?;
            match covers::listed_keys(body) {
                Some(keys) => keys,
                // Without every key, a keyed cover could not be told apart.
                None if extraction => return Ok(Edited::Removed(BoxDropReason::NotCarried)),
                None => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    let mut out = payload.get(..start).ok_or_else(overflow)?.to_vec();
    let mut removed = Vec::new();
    let (mut changed, mut data_kept, mut tags) = (false, false, false);
    for (child, bytes) in children {
        let before = left.cut;
        // The box as the source holds it, from its marker or not.
        let marker = covers
            .filter(|_| level == Level::Item)
            .and_then(|covers| covers.place(child.kind));
        let mut stored = child;
        stored.offset = child.offset.saturating_add(before);
        if marker.is_some() {
            stored.kind = FourCc(*b"data");
        }
        let cover_item = || level == Level::List && metadata::is_cover_entry(child.kind, keys);
        let edited = match exclude {
            Exclude::Cut if !level.holds_for_a_part(child.kind) => {
                Edited::Removed(BoxDropReason::NotCarried)
            }
            Exclude::Values { false_tags, .. }
                if match false_tags {
                    FalseTags::None => false,
                    FalseTags::Gapless => is_named(level, &child, bytes, keys, describes_sound),
                    FalseTags::Extent => is_named(level, &child, bytes, keys, describes_extent),
                } =>
            {
                Edited::Removed(BoxDropReason::NotCarried)
            }
            Exclude::Cut
                if cover_item() || is_named(level, &child, bytes, keys, describes_extent) =>
            {
                Edited::Removed(BoxDropReason::NotCarried)
            }
            Exclude::Extraction { item, .. }
                if level == Level::List && item == Some(stored.offset) =>
            {
                left.found.insert(stored.offset);
                Edited::Removed(BoxDropReason::NotCarried)
            }
            Exclude::Extraction { keep, .. }
                if keep.is_empty() && covers.is_none() && cover_item() =>
            {
                Edited::Removed(BoxDropReason::NotCarried)
            }
            _ if level == Level::Item && stored.kind.0 == *b"data" => {
                let value = marker.map_or(stored.payload_offset().saturating_add(8), |place| {
                    left.cut = left.cut.saturating_add(place.cut);
                    place.offset
                });
                if exclude.keeps(value) && marker.is_none_or(|place| !place.over) {
                    data_kept = true;
                    Edited::Same
                } else {
                    left.found.insert(value);
                    let over = marker.is_some_and(|place| place.over);
                    Edited::Removed(if over {
                        BoxDropReason::TooLarge
                    } else {
                        BoxDropReason::NotCarried
                    })
                }
            }
            // Only the items of cover pictures lose `data` boxes.
            Exclude::Extraction { .. } | Exclude::Cut if level == Level::List && !cover_item() => {
                Edited::Same
            }
            _ => {
                let body = bytes
                    .get(usize::from(child.header_len)..)
                    .ok_or_else(overflow)?;
                without_covers(
                    level.child(child.kind),
                    body,
                    child.payload_offset(),
                    path.with(child.kind),
                    exclude,
                    covers,
                    &meta_keys,
                    left,
                )?
            }
        };
        stored.size = child.size.saturating_add(left.cut.saturating_sub(before));
        changed |= !matches!(edited, Edited::Same);
        tags |=
            !matches!(edited, Edited::Removed(_)) && !matches!(&child.kind.0, b"hdlr" | b"keys");
        match edited {
            Edited::Same => out.extend_from_slice(bytes),
            Edited::Removed(reason) => removed.push((stored, reason)),
            Edited::Changed(body) => {
                let size = u32::try_from(body.len().saturating_add(8)).map_err(|_| overflow())?;
                out.extend(size.to_be_bytes());
                out.extend(child.kind.0);
                out.extend(body);
            }
        }
    }
    let tail = payload.get(pos..).unwrap_or_default();
    // Bytes that could hold a box but do not parse may hide an item an
    // extraction leaves out.
    let cut = extraction && level != Level::Item && tail.len() >= 8;
    left.tails |= cut;
    if matches!(exclude, Exclude::Cut) && !tags {
        return Ok(Edited::Removed(BoxDropReason::NotCarried));
    }
    if !changed && !cut {
        return Ok(Edited::Same);
    }
    if level == Level::Item && !data_kept {
        let reason = removed.last().map(|(_, reason)| *reason);
        return Ok(Edited::Removed(reason.unwrap_or(BoxDropReason::NotCarried)));
    }
    for (header, reason) in removed {
        (left.gone)(Gone {
            reason,
            ..Gone::not_carried(path, header)
        });
    }
    if !cut {
        out.extend_from_slice(tail);
    }
    Ok(Edited::Changed(out))
}

/// Whether `item`, stored in `bytes`, is an item list entry with a name, its
/// own or its key's in `keys`, that `wanted` takes.
fn is_named(
    level: Level,
    item: &BoxHeader,
    bytes: &[u8],
    keys: &[(FourCc, &[u8])],
    wanted: fn(&[u8]) -> bool,
) -> bool {
    if level != Level::List {
        return false;
    }
    match metadata::keyed(item.kind, keys) {
        Some((_, name)) => wanted(name),
        None => is_free_form(item, bytes, wanted),
    }
}

/// Whether the item list entry `item`, stored in `bytes`, is a free-form
/// item (`----`) with a name that `wanted` takes.
fn is_free_form(item: &BoxHeader, bytes: &[u8], wanted: impl Fn(&[u8]) -> bool) -> bool {
    let mut rest = bytes
        .get(usize::from(item.header_len)..)
        .filter(|_| item.kind.0 == *b"----")
        .unwrap_or_default();
    while let Ok(Parsed::Done(part)) = parse_box_header(rest, 0, rest.len() as u64) {
        let Some((part_bytes, after)) = usize::try_from(part.size)
            .ok()
            .and_then(|size| rest.split_at_checked(size))
        else {
            return false;
        };
        let value = usize::from(part.header_len) + 4;
        if part.kind.0 == *b"name" && part_bytes.get(value..).is_some_and(&wanted) {
            return true;
        }
        rest = after;
    }
    false
}

/// A required box's payload as stored (a sample entry child): it is copied
/// whole or the remux fails.
fn required<S: Source>(
    source: &mut S,
    header: &BoxHeader,
    retained: &mut Retained,
) -> Result<Vec<u8>, Error> {
    retained.read(source, header)?.ok_or(Error::LimitExceeded {
        limit: LimitKind::RetainedBytes,
        offset: header.offset,
    })
}

/// Checks that `track` can be copied to MP4 and builds its header from what
/// it needs: its sample entry and edit list.
fn plan<'m, S: Source>(
    track: &'m Track,
    trak: &'m TrakScan,
    policy: Metadata,
    source: &mut S,
    limits: &Limits,
    retained: &mut Retained,
    replace: Option<Replace<'_>>,
) -> Result<Plan<'m>, Error> {
    let start = retained.left;
    let keep = match policy {
        Metadata::Copy => None,
        Metadata::Sanitize(keep) => Some(keep),
    };
    let mut cleared = Vec::new();
    let mut clear = |field| {
        cleared.push(Cleared {
            stream_index: Some(track.stream_index),
            field,
        });
    };
    // None of a replaced stream's samples or sample entry is read.
    if replace.is_none() {
        crate::clip::conforming(track)?;
        if track.descriptions != 1 {
            return Err(unsupported("more than one sample description"));
        }
        if track.external_data {
            return Err(unsupported("the track's data is in another file"));
        }
        if !track.tables_valid {
            return Err(unsupported("the track's sample tables are invalid"));
        }
    }
    if track.timescale == 0 {
        return Err(unsupported("media timescale 0"));
    }
    if replace.is_none()
        && (trak.entry_children.len() >= crate::scan::MAX_LISTED
            || trak.wave_children.len() >= crate::scan::MAX_LISTED)
    {
        return Err(unsupported("too many boxes in the sample entry"));
    }
    let description = &track.description;
    let flags = trak.flags.unwrap_or(TrackFlags::DEFAULT);
    let mut gone = Vec::new();
    let entry_path = Path::top()
        .with(FourCc(*b"moov"))
        .with(FourCc(*b"trak"))
        .with(FourCc(*b"mdia"))
        .with(FourCc(*b"minf"))
        .with(FourCc(*b"stbl"))
        .with(FourCc(*b"stsd"))
        .with(description.fourcc);
    let (media, entry) = match (replace, track.kind) {
        (
            Some(Replace::Video {
                entry,
                width,
                height,
                matrix,
            }),
            TrackKind::Video,
        ) => (
            TrackMedia::Video {
                matrix,
                width,
                height,
            },
            entry.to_vec(),
        ),
        (Some(Replace::Audio { entry, .. }), TrackKind::Audio) => (
            TrackMedia::Audio {
                volume: flags.volume,
            },
            entry.to_vec(),
        ),
        (Some(Replace::Video { .. }), _) => {
            return Err(unsupported("the replaced stream is not a video stream"));
        }
        (Some(Replace::Audio { .. }), _) => {
            return Err(unsupported("the replaced stream is not an audio stream"));
        }
        (None, TrackKind::Video) => {
            let config: &[u8; 4] = match (description.codec, &description.fourcc.0) {
                (Codec::H264, b"avc1" | b"avc3") => b"avcC",
                (Codec::Hevc, b"hvc1" | b"hev1") => b"hvcC",
                (Codec::Av1, b"av01") => b"av1C",
                (Codec::Vp9, b"vp09") => b"vpcC",
                (Codec::ProRes, _) => {
                    return Err(unsupported("ProRes has no MP4 sample entry"));
                }
                _ => {
                    return Err(unsupported(
                        "video other than H.264, HEVC, AV1 or VP9 in their MP4 sample entries",
                    ));
                }
            };
            if !description
                .codec_config
                .as_ref()
                .is_some_and(|c| &c.kind.0 == config)
            {
                return Err(unsupported(
                    "the video sample entry has no codec configuration",
                ));
            }
            let (Some(width), Some(height)) = (description.width, description.height) else {
                return Err(unsupported("the video sample entry has no dimensions"));
            };
            // Every child as stored: the codec configuration and whatever
            // else describes the coded video (HDR, Dolby Vision, field
            // order, ...); when sanitizing, only the allowlisted ones.
            let mut children = Vec::new();
            for child in &trak.entry_children {
                if keep.is_some() && !VISUAL_KEPT.contains(&&child.kind.0) {
                    gone.push(Gone::sanitized(entry_path, *child));
                    continue;
                }
                let mut payload = required(source, child, retained)?;
                if keep.is_some() {
                    // Allowlisted boxes written with only their defined fields.
                    match entry_box(child.kind, payload) {
                        EntryBox::Write(out, field) => {
                            if let Some(field) = field {
                                clear(field);
                            }
                            payload = out;
                        }
                        EntryBox::Remove => {
                            gone.push(Gone::sanitized(entry_path, *child));
                            continue;
                        }
                        EntryBox::Unsupported(reason) => return Err(unsupported(reason)),
                    }
                }
                children.push(RawBox {
                    kind: child.kind,
                    payload,
                });
            }
            if !children.iter().any(|c| &c.kind.0 == config) {
                return Err(unsupported(
                    "the codec configuration is not among the sample entry's boxes",
                ));
            }
            let mut compressor = trak.compressor_name.unwrap_or([0; 32]);
            if keep.is_some() && compressor != [0; 32] {
                // The compressor name often names the device or encoder.
                compressor = [0; 32];
                clear(ClearedField::CompressorName);
            }
            let depth = trak.depth.unwrap_or(0x0018);
            let entry = visual_sample_entry(
                description.fourcc,
                width,
                height,
                &compressor,
                depth,
                &children,
            )?;
            let media = TrackMedia::Video {
                matrix: track.display_matrix,
                width: track.presentation_size.0,
                height: track.presentation_size.1,
            };
            (media, entry)
        }
        (None, TrackKind::Audio) => {
            if description.codec == Codec::Pcm {
                return Err(unsupported("PCM audio is not copied to MP4"));
            }
            let fourcc = description.fourcc;
            let config = audio::config_kind(fourcc)
                .filter(|_| description.codec != Codec::Other)
                .ok_or(unsupported(
                    "audio other than AAC, MP3, Opus, FLAC, ALAC, AC-3 or E-AC-3 in their MP4 \
                     sample entries",
                ))?;
            let codec_config = description
                .codec_config
                .as_ref()
                .filter(|c| c.kind == config)
                .ok_or(unsupported(
                    "the audio sample entry has no codec configuration",
                ))?;
            let channels = description
                .channels
                .and_then(|c| u16::try_from(c).ok())
                .ok_or(unsupported(
                    "channel count outside the version 0 sound entry",
                ))?;
            let mut rate = description
                .sample_rate
                .ok_or(unsupported("the audio sample entry has no sample rate"))?;
            if matches!(description.codec, Codec::Flac | Codec::Alac) {
                rate = audio::entry_rate(rate);
            }
            // An ISO version 0 entry: the configuration box first, then the
            // other children as stored. QuickTime's `wave` wrapper holds the
            // configuration box (and its format, `frma`); anything else in
            // it is reported, as is QuickTime's channel layout `chan`, which
            // MP4 does not define (ISO/IEC 14496-12 has `chnl`).
            retained.charge(
                u64::try_from(codec_config.data.len()).unwrap_or(u64::MAX),
                0,
            )?;
            let mut payload = codec_config.data.clone();
            if keep.is_some() && config.0 == *b"dfLa" {
                let (only, changed) = audio::dfla_streaminfo_only(&payload)
                    .ok_or(unsupported("the FLAC configuration does not parse"))?;
                if changed {
                    clear(ClearedField::SampleEntryExtras);
                }
                payload = only;
            }
            let mut children = vec![RawBox {
                kind: config,
                payload,
            }];
            for child in &trak.entry_children {
                match &child.kind.0 {
                    kind if *kind == config.0 => {}
                    b"wave" => {
                        let wave_path = entry_path.with(child.kind);
                        for inner in &trak.wave_children {
                            if !matches!(&inner.kind.0, b"frma" | b"esds" | b"\0\0\0\0")
                                && inner.kind != description.fourcc
                            {
                                gone.push(Gone::not_carried(wave_path, *inner));
                            }
                        }
                    }
                    b"chan" => gone.push(Gone::not_carried(entry_path, *child)),
                    kind if keep.is_some() && !AUDIO_KEPT.contains(&kind) => {
                        gone.push(Gone::sanitized(entry_path, *child));
                    }
                    _ => {
                        let mut payload = required(source, child, retained)?;
                        if keep.is_some() {
                            match entry_box(child.kind, payload) {
                                EntryBox::Write(out, field) => {
                                    if let Some(field) = field {
                                        clear(field);
                                    }
                                    payload = out;
                                }
                                EntryBox::Remove => {
                                    gone.push(Gone::sanitized(entry_path, *child));
                                    continue;
                                }
                                EntryBox::Unsupported(reason) => return Err(unsupported(reason)),
                            }
                        }
                        children.push(RawBox {
                            kind: child.kind,
                            payload,
                        });
                    }
                }
            }
            let entry = audio_sample_entry(
                fourcc,
                channels,
                audio::sample_size(description)
                    .ok_or(unsupported("the FLAC or ALAC configuration does not parse"))?,
                rate,
                &children,
            )?;
            (
                TrackMedia::Audio {
                    volume: flags.volume,
                },
                entry,
            )
        }
        (None, TrackKind::Subtitle) => return Err(unsupported("timed text is not copied to MP4")),
        (None, TrackKind::Timecode) => {
            return Err(unsupported("timecode tracks are not copied to MP4"));
        }
        (None, TrackKind::Data) => return Err(unsupported("data tracks are not copied to MP4")),
    };
    // The source's, or for a replaced stream its translation for the new
    // size (`replaced_matrix`).
    let mut matrix = match media {
        TrackMedia::Video { matrix, .. } => matrix,
        TrackMedia::Audio { .. } | TrackMedia::Timecode | TrackMedia::Chapters => track.matrix,
    };
    let mut language = language(track);
    let (mut created, mut media_created) = (track.creation_time, track.media_creation_time);
    if let Some(keep) = keep {
        if !keep.rotation && matrix != UNITY {
            matrix = UNITY;
            clear(ClearedField::Rotation);
        }
        if !keep.language && language != *b"und" {
            language = *b"und";
            clear(ClearedField::Language);
        }
        if !keep.creation_times && (created != 0 || media_created != 0) {
            (created, media_created) = (0, 0);
            clear(ClearedField::CreationTime);
        }
    }
    let media = match media {
        TrackMedia::Video { width, height, .. } => TrackMedia::Video {
            matrix,
            width,
            height,
        },
        other @ (TrackMedia::Audio { .. } | TrackMedia::Timecode | TrackMedia::Chapters) => other,
    };
    // A replaced stream's edits are computed from the probe's model of the
    // source's (`ReplacedEdits`).
    let edits = match &trak.elst {
        Some(elst) if replace.is_none() => read_elst(source, elst, limits, &mut |bytes| {
            retained.charge(bytes, elst.offset)
        })?,
        _ => Vec::new(),
    };
    Ok(Plan {
        input: 0,
        track,
        trak,
        header: TrackHeader {
            media,
            timescale: match replace {
                Some(Replace::Audio { timescale, .. }) => timescale,
                _ => track.timescale,
            },
            language,
            creation_time: created,
            media_creation_time: media_created,
            flags: flags.flags,
            layer: flags.layer,
            alternate_group: flags.alternate_group,
            edits: Vec::new(),
            duration: None,
            media_duration: None,
            sample_entry: entry,
            sample_table_boxes: Vec::new(),
            boxes: Vec::new(),
        },
        edits,
        declared: trak.duration.filter(|d| *d != 0),
        retained: start.saturating_sub(retained.left),
        gone,
        cleared,
        replaced: replace.map(|r| match r {
            Replace::Video { .. } => Replaced::Video,
            Replace::Audio { .. } => Replaced::Audio,
        }),
    })
}

/// What a replacement gives a stream's header.
#[derive(Clone, Copy, Debug)]
enum Replace<'r> {
    Video {
        entry: &'r [u8],
        width: u32,
        height: u32,
        matrix: [i32; 9],
    },
    Audio {
        entry: &'r [u8],
        timescale: u32,
    },
}

/// Checks that `stream_index` names a stream of `kind` of `movie` that a
/// replacement can take the place of: one the allowlist keeps, among
/// `options.streams` when they are named; a video stream with an edit list
/// of the simple model or none.
fn check_replaced(
    movie: &Movie,
    stream_index: usize,
    kind: TrackKind,
    options: &RemuxOptions,
) -> Result<(), Error> {
    if let Some(d) = movie
        .dropped
        .iter()
        .find(|d| d.stream_index == stream_index)
    {
        return Err(Error::CodecNotAllowed {
            track_id: d.track_id,
            fourcc: d.fourcc,
        });
    }
    let track = movie
        .tracks
        .iter()
        .find(|t| t.stream_index == stream_index)
        .ok_or(Error::NoSuchTrack)?;
    if track.kind != kind {
        return Err(unsupported(if kind == TrackKind::Video {
            "the replaced stream is not a video stream"
        } else {
            "the replaced stream is not an audio stream"
        }));
    }
    if options
        .streams
        .as_ref()
        .is_some_and(|s| !s.contains(&stream_index))
    {
        return Err(unsupported(
            "the replaced stream is not among the selected streams",
        ));
    }
    if kind == TrackKind::Audio {
        return Ok(());
    }
    match track.edit_list {
        EditList::None | EditList::Simple { .. } => Ok(()),
        EditList::Multiple | EditList::Unsupported => Err(unsupported(
            "the replaced stream's edit list is outside the simple model \
             (at most one empty edit, then one media edit at rate 1)",
        )),
    }
}

/// The smallest composition time of `track`'s samples, from its sample
/// tables (no sample is read), charged against `budget` like any listing;
/// `None` when the tables are invalid or the data is in another file, so
/// that the edit's media time stands for it. A failure of the listing (a
/// limit, a read error) fails the remux.
fn first_composition<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<Option<i64>, Error> {
    if !track.tables_valid || track.external_data {
        return Ok(None);
    }
    let mut first: Option<i64> = None;
    for packet in movie.packets(track.index, &mut *source, limits, budget)? {
        let cts = packet?.cts;
        first = Some(first.map_or(cts, |f| f.min(cts)));
    }
    Ok(first)
}

/// The replaced stream's matrix: [`moved_matrix`] of the matrix that shows
/// the source track in its movie, or without the translation of the `movie`
/// header's where that one does not follow the new size.
fn replaced_matrix(track: &Track, movie: &[i32; 9], new: (u32, u32)) -> Result<[i32; 9], Error> {
    let old = track.presentation_size;
    moved_matrix(track.display_matrix, old, new).or_else(|_| {
        let own = moved_matrix(track.matrix, old, new)?;
        let [a, b, u, c, d, v, _, _, w] = *movie;
        Ok(multiplied(&own, &[a, b, u, c, d, v, 0, 0, w]))
    })
}

/// `matrix` for a picture of another presentation size. Its translation
/// (`x`, `y`) places the picture for the source's presentation size. When
/// the size changes and the matrix is a quarter turn or a flip (`a`, `b`,
/// `c`, `d` each 0 or ±1, no perspective) whose translation is the one
/// that keeps that size's picture in the positive quadrant (ISO/IEC
/// 14496-12 6.2.2: what a rotation tag writes), the translation is
/// computed again for the new size; any other translated matrix fails
/// with `Unsupported`, as its meaning for another size is unknown.
fn moved_matrix(matrix: [i32; 9], old: (u32, u32), new: (u32, u32)) -> Result<[i32; 9], Error> {
    let [a, b, u, c, d, v, x, y, w] = matrix;
    if old == new || (x == 0 && y == 0) {
        return Ok(matrix);
    }
    const ONE: i32 = 0x0001_0000;
    let unit = |m: i32| m == 0 || m == ONE || m == -ONE;
    // A coefficient of -1 maps that axis to negative coordinates, which the
    // translation moves back by that axis's size (16.16 fixed point).
    let translation = |(width, height): (u32, u32)| -> Option<(i32, i32)> {
        let back = |m: i32, size: u32| if m < 0 { u64::from(size) } else { 0 };
        let tx = back(a, width).checked_add(back(c, height))?;
        let ty = back(b, width).checked_add(back(d, height))?;
        Some((i32::try_from(tx).ok()?, i32::try_from(ty).ok()?))
    };
    let axis_aligned = [a, b, c, d].into_iter().all(unit) && u == 0 && v == 0 && w == 0x4000_0000;
    if axis_aligned && translation(old) == Some((x, y)) {
        if let Some((x, y)) = translation(new) {
            return Ok([a, b, u, c, d, v, x, y, w]);
        }
    }
    Err(unsupported(
        "the replaced stream's matrix has a translation that does not follow a new size",
    ))
}

/// Pass 1 for the replaced stream: pushes the replacement's samples, each
/// lasting up to the next one's decode time; returns the first decode time.
fn list_replaced(
    muxer: &mut Muxer,
    index: usize,
    samples: &[ReplacementSample],
    last_duration: u32,
) -> Result<i64, ExtractError> {
    for (sample, duration) in durations(samples, last_duration) {
        muxer.push_sample(
            index,
            Sample {
                size: sample.size,
                duration,
                sync: sample.sync,
                composition_offset: sample
                    .presentation_time
                    .checked_sub(sample.decode_time)
                    .ok_or_else(overflow)?,
            },
        )?;
    }
    muxer.finish_track(index);
    Ok(samples
        .first()
        .ok_or(unsupported("the replacement has no samples"))?
        .decode_time)
}

/// A media edit's duration: the source's, in its movie ticks, or computed,
/// in media ticks.
#[derive(Clone, Copy, Debug)]
enum Span {
    Movie(u64),
    Media(u64),
}

/// The replaced stream's edit list before it is put in movie ticks: the
/// source's empty edit (movie ticks) plus `extra` media ticks, then one
/// media edit at rate 1 from `media_time` (output media ticks).
#[derive(Clone, Copy, Debug)]
struct ReplacedEdits {
    empty: u64,
    extra: u64,
    media_time: i64,
    segment: Span,
    /// The media ticks from `media_time` the media edit lasts at most.
    cap: Option<u64>,
}

impl ReplacedEdits {
    /// The edits of [`Replacement::own_timeline`]: an empty edit up to the
    /// first frame's time `p_min`, then the media from that frame to `end`,
    /// in output media ticks (the presentation time less `first`), but no
    /// longer than `source` movie ticks when that is given and not 0, which
    /// stands for an edit to the end of the media.
    fn own(first: i64, p_min: i64, end: u64, source: Option<u64>) -> Result<Self, Error> {
        let media_time = p_min.checked_sub(first).ok_or_else(overflow)?;
        let (Ok(extra), Ok(before)) = (u64::try_from(p_min), u64::try_from(media_time)) else {
            return Err(unsupported(
                "a replacement on its own timeline that starts before it",
            ));
        };
        let length = end
            .checked_sub(before)
            .filter(|length| *length > 0)
            .ok_or(unsupported("nothing of the replacement is presented"))?;
        let (segment, cap) = match source.filter(|ticks| *ticks > 0) {
            Some(ticks) => (Span::Movie(ticks), Some(length)),
            None => (Span::Media(length), None),
        };
        Ok(Self {
            empty: 0,
            extra,
            media_time,
            segment,
            cap,
        })
    }

    /// The edits that present the replacement's time `P` (output media
    /// time `P - first`) at the movie time where the source's edit list
    /// presents its media time `P`; `None` for no edit list, when the
    /// output's media time is the source's (`first` is 0).
    ///
    /// A frame at `P` is presented at the empty edit plus `P` less the
    /// media edit's start, so the start may move by any amount the empty
    /// edit grows by. It moves to keep the gap the source's own edit leaves
    /// before its first frame: the source's media edit starts at media time
    /// `M`, its first frame is presented at `s0` (its smallest composition
    /// time `source_first` from the sample tables, or `M` when that is
    /// later or unknown), and the replacement's media edit starts as far
    /// before its first frame `p_min` as that, `M + max(0, p_min - s0)`, but
    /// never before its first decode time `first`. A player that shows the
    /// first frame of a gap at the edit's start (`ffmpeg`, observed as a
    /// black box) then shows the replacement where it shows the source;
    /// the identity replacement gives the source's edit list. Without an
    /// edit list there is no such gap (media time 0 is movie time 0), and
    /// the media edit starts at the first frame.
    ///
    /// `end` is where the replacement's presentation ends, in output media
    /// ticks: the presentation time of the frame presented last plus its
    /// duration, less `first`; a media edit computed here lasts to it, so
    /// that every frame is presented as without an edit list.
    fn plan(
        track: &Track,
        first: i64,
        p_min: i64,
        source_first: Option<i64>,
        end: u64,
    ) -> Result<Option<Self>, Error> {
        let nothing = || unsupported("nothing of the replacement is presented");
        let ticks = |v: i64| u64::try_from(v).map_err(|_| overflow());
        let (empty, media_time, segment, s0) = match track.edit_list {
            // Media time is movie time.
            EditList::None if first == 0 => return Ok(None),
            EditList::None => (0, 0, 0, 0),
            EditList::Simple {
                empty,
                media_time,
                segment,
            } => (
                empty,
                media_time,
                segment,
                source_first.map_or(media_time, |c| c.max(media_time)),
            ),
            EditList::Multiple | EditList::Unsupported => {
                return Err(unsupported(
                    "the replaced stream's edit list is outside the simple model",
                ));
            }
        };
        let later = p_min.checked_sub(s0).ok_or_else(overflow)?.max(0);
        let start = media_time
            .checked_add(later)
            .ok_or_else(overflow)?
            .max(first);
        let extra = ticks(start.checked_sub(media_time).ok_or_else(overflow)?)?;
        let media_time = start.checked_sub(first).ok_or_else(overflow)?;
        let segment = if segment == 0 {
            // To the end of the presentation.
            Span::Media(
                end.checked_sub(ticks(media_time)?)
                    .filter(|r| *r > 0)
                    .ok_or_else(nothing)?,
            )
        } else {
            Span::Movie(segment)
        };
        Ok(Some(Self {
            empty,
            extra,
            media_time,
            segment,
            cap: None,
        }))
    }

    /// Whether a value computed in media ticks rounds in `movie_timescale`.
    fn rounds(&self, movie_timescale: u32, timescale: u32) -> bool {
        let media = match self.segment {
            Span::Media(m) => Some(m),
            Span::Movie(_) => None,
        };
        [Some(self.extra), media, self.cap]
            .into_iter()
            .flatten()
            .any(|v| {
                u128::from(v)
                    .saturating_mul(u128::from(movie_timescale))
                    .checked_rem(u128::from(timescale))
                    .is_some_and(|r| r != 0)
            })
    }

    /// The edit list in `movie_timescale` ticks, `factor` times the
    /// source's.
    fn edits(&self, factor: u32, movie_timescale: u32, timescale: u32) -> Result<Vec<Edit>, Error> {
        let extra = rescale(self.extra, timescale, movie_timescale)?;
        let empty = self
            .empty
            .checked_mul(u64::from(factor))
            .and_then(|e| e.checked_add(extra))
            .ok_or_else(overflow)?;
        let segment = match self.segment {
            Span::Media(m) => rescale(m, timescale, movie_timescale)?,
            Span::Movie(s) => {
                let s = s
                    .checked_mul(u64::from(factor))
                    .ok_or_else(overflow)?
                    .checked_sub(extra)
                    .filter(|s| *s > 0)
                    .ok_or(unsupported("nothing of the replacement is presented"))?;
                match self.cap {
                    Some(cap) => s.min(rescale(cap, timescale, movie_timescale)?),
                    None => s,
                }
            }
        };
        let mut list = Vec::with_capacity(2);
        if empty > 0 {
            list.push(Edit {
                duration: empty,
                media_time: -1,
                rate: Edit::UNIT_RATE,
            });
        }
        list.push(Edit {
            duration: segment,
            media_time: self.media_time,
            rate: Edit::UNIT_RATE,
        });
        Ok(list)
    }
}

/// Pass 1 for one stream: pushes every sample to the muxer and sets the
/// declared durations; returns the first decode time, the last frame's
/// composition end relative to it and the minimum composition time.
#[allow(clippy::too_many_arguments)]
fn list<S: Source>(
    movie: &Movie,
    track: &Track,
    source_edits: &mut [Edit],
    declared: Option<u64>,
    rebuild_durations: bool,
    muxer: &mut Muxer,
    index: usize,
    source: &mut S,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<(i64, u64, u64, Option<i64>), ExtractError> {
    let mut first_dts = None;
    let mut first_cts = None;
    let mut last_cts = None;
    let mut start: Option<i64> = None;
    let mut next_dts: Option<i64> = None;
    // The latest composition end, a frame's composition time plus its
    // duration (ISO/IEC 14496-12 8.6.1.3).
    let mut end: Option<i64> = None;
    // The sample with the greatest composition time, and the last duration
    // above 0.
    let mut latest: Option<(i64, u32)> = None;
    let mut decoded = 0;
    let mut left = track.table_samples();
    for packet in movie.packets(track.index, &mut *source, limits, budget)? {
        let packet = packet?;
        if rebuild_durations
            && track.kind == TrackKind::Video
            && packet.cts < *first_cts.get_or_insert(packet.cts)
        {
            return Err(
                unsupported("a later sample precedes the video's first composition time").into(),
            );
        }
        // The output stores durations only, so each sample must start where
        // the previous one ends; fragments set their own base decode time.
        if next_dts.is_some_and(|next| next != packet.dts) {
            return Err(unsupported("a gap or an overlap between decode times").into());
        }
        next_dts = Some(
            packet
                .dts
                .checked_add(i64::from(packet.duration))
                .ok_or_else(overflow)?,
        );
        first_dts.get_or_insert(packet.dts);
        last_cts = Some(packet.cts);
        start = Some(start.map_or(packet.cts, |s| s.min(packet.cts)));
        let ends = packet
            .cts
            .checked_add(i64::from(packet.duration))
            .ok_or_else(overflow)?;
        end = Some(end.map_or(ends, |e| e.max(ends)));
        if latest.is_none_or(|(cts, _)| cts <= packet.cts) {
            latest = Some((packet.cts, packet.duration));
        }
        if packet.duration > 0 {
            decoded = packet.duration;
        }
        muxer.push_sample(
            index,
            Sample {
                size: packet.size,
                duration: packet.duration,
                sync: packet.keyframe,
                composition_offset: packet.cts.checked_sub(packet.dts).ok_or_else(overflow)?,
            },
        )?;
        if left > 0 {
            left -= 1;
            if left == 0 {
                muxer.order_earlier(index, track.composition_shift());
            }
        }
    }
    muxer.finish_track(index);
    let first = first_dts.ok_or(unsupported("the track has no samples"))?;
    if first < 0 {
        return Err(unsupported("a negative first decode time").into());
    }
    // The edits are written once every stream is listed, in the movie
    // timescale chosen then; whether they fit this stream is known now.
    let sum = muxer.duration(index).ok_or_else(overflow)?;
    // Frames that all end before the first decode time (offsets below
    // the durations) present nothing; the decode durations' sum stands in
    // rather than a media edit of length 0.
    let from_first = |end: Option<i64>| {
        end.and_then(|e| e.checked_sub(first))
            .and_then(|e| u64::try_from(e).ok())
            .filter(|e| *e > 0)
            .unwrap_or(sum)
    };
    let composition_end = from_first(end);
    let shown_end =
        from_first(latest.and_then(|(cts, own)| cts.checked_add(shown_last(own, decoded).into())));
    if rebuild_durations
        && let EditList::Simple {
            media_time,
            segment,
            ..
        } = track.edit_list
        && !(movie.has_fragments() && segment == 0)
    {
        let end = end.ok_or_else(overflow)?;
        // The end of the last packet can be the encoder's padding.
        let padded = matches!(track.description.codec, Codec::Aac | Codec::Opus);
        let lower = if padded {
            let last = last_cts.ok_or_else(overflow)?;
            if (last..end).contains(&media_time) {
                media_time
            } else {
                last
            }
        } else {
            end
        };
        let relative = |time: i64| {
            time.checked_sub(media_time)
                .and_then(|time| u64::try_from(time).ok())
                .ok_or_else(|| unsupported("an edit does not cover the copied media"))
        };
        let scale = u128::from(track.timescale);
        let movie_scale = u128::from(movie.timescale);
        let boundary = u128::from(segment) * scale;
        let lower = u128::from(relative(lower)?) * movie_scale;
        let end = u128::from(relative(end)?) * movie_scale;
        let upper = end.div_ceil(scale) * scale;
        let slack = if fine(movie.timescale) { scale } else { 0 };
        let shown = boundary + slack;
        if shown < lower || (padded && shown == lower) {
            return Err(unsupported("an edit changes the copied media's presentation end").into());
        }
        if boundary > upper + slack {
            if track.description.codec != Codec::Aac || (end % scale != 0 && slack == 0) {
                return Err(unsupported("an edit extends beyond the copied media").into());
            }
            source_edits.last_mut().ok_or_else(overflow)?.duration =
                u64::try_from(upper / scale).map_err(|_| overflow())?;
        }
    }
    edits(
        movie,
        track,
        movie.timescale,
        source_edits,
        first,
        shown_end,
        composition_end,
    )?;
    // The declared media and track durations are copied, also when they
    // disagree with the sample durations or the edits, as audio extraction
    // does; with fragments the movie header durations cover
    // only part of the samples, so they are computed.
    if !movie.has_fragments() && !rebuild_durations {
        if track.mdhd_duration != 0 {
            muxer.set_media_duration(index, Some(track.mdhd_duration))?;
        }
        muxer.set_duration(index, declared)?;
    }
    Ok((first, composition_end, shown_end, start))
}

/// How long the frame presented last is shown, in media ticks: an estimate
/// where another frame is decoded after it. The composition ends with the
/// composition duration of the sample with the greatest composition time
/// (ISO/IEC 14496-12 8.6.1.4), of which a file states only `own`, the time to
/// the next sample's decoding. With reordered frames that is the time between
/// two earlier frames, and a gap between those is not how long this one is
/// shown; a last sample may also state 0. The duration of the sample decoded
/// last, `decoded`, then stands in. At a constant rate the two differ by the
/// rounding, at most a tick.
fn shown_last(own: u32, decoded: u32) -> u32 {
    if own == 0 || (decoded > 0 && own > decoded.saturating_add(1)) {
        decoded
    } else {
        own
    }
}

/// The length, in media ticks, of a last edit of duration 0 in a source with
/// fragments, which lasts to the end of the media: up to `shown_end`.
fn open_length(movie: &Movie, edits: &[Edit], first_dts: i64, shown_end: u64) -> Option<u64> {
    let last = edits.last()?;
    if !movie.has_fragments() || last.duration != 0 || last.media_time < 0 {
        return None;
    }
    let start = u64::try_from(last.media_time.checked_sub(first_dts)?).ok()?;
    Some(shown_end.saturating_sub(start))
}

/// The media durations a fragmented stream's output turns into movie ticks
/// ([`edits`] and the track duration): the first decode time and the
/// composition end without an edit list, else what a last edit of
/// duration 0 presents.
fn computed_ticks(
    edits: &[Edit],
    first_dts: i64,
    sum: u64,
    composition_end: u64,
) -> [Option<u64>; 2] {
    let first = u64::try_from(first_dts).unwrap_or(0);
    match edits.last() {
        // Decoded from 0: no edit list, and the track lasts the media.
        None if first == 0 => [Some(0), Some(sum)],
        None => [Some(first), Some(composition_end)],
        Some(last) if last.duration == 0 && last.media_time >= 0 => {
            let media = u64::try_from(last.media_time).unwrap_or(0);
            [Some(sum.saturating_sub(media.saturating_sub(first))), None]
        }
        Some(_) => [None, None],
    }
}

/// The least common multiple of two timescales, when it fits 32 bits.
/// Whether a fragmented source's copied streams have computed edits that
/// round in `movie_timescale` (the plain remux rounds them there, so the
/// movie timescale must not change for a replaced stream).
fn others_round(movie: &Movie, kept: &[Kept<'_>], muxer: &Muxer, movie_timescale: u32) -> bool {
    movie.has_fragments()
        && kept
            .iter()
            .enumerate()
            .filter(|(_, o)| o.replaced.is_none())
            .any(|(i, o)| {
                let sum = muxer.duration(i).unwrap_or(0);
                computed_ticks(&o.edits, o.first_dts, sum, o.composition_end)
                    .iter()
                    .flatten()
                    .any(|ticks| {
                        u128::from(*ticks)
                            .saturating_mul(u128::from(movie_timescale))
                            .checked_rem(u128::from(o.track.timescale))
                            .is_some_and(|r| r != 0)
                    })
            })
}

pub(crate) fn lcm(a: u32, b: u32) -> Option<u32> {
    let (mut x, mut y) = (u64::from(a), u64::from(b));
    while y != 0 {
        (x, y) = (y, x % y);
    }
    u64::from(a)
        .checked_div(x)?
        .checked_mul(u64::from(b))
        .and_then(|l| u32::try_from(l).ok())
        .filter(|l| *l > 0)
}

/// How long after `origin` the stream `k` of an unfragmented source starts,
/// in its media ticks: at the end of its leading empty edits, or without an
/// edit list at its first composition time.
fn delay(movie: &Movie, k: &Kept<'_>, origin: Rational) -> Result<u64, Error> {
    let origin = origin
        .num
        .checked_mul(i128::from(k.track.timescale))
        .and_then(|num| Rational::new(num, origin.den))
        .map(Rational::round)
        .ok_or(unsupported(
            "an origin cannot be represented in media ticks",
        ))?;
    let start = if k.edits.is_empty() {
        k.composition_start
            .filter(|_| k.first_dts == 0)
            .map(i128::from)
    } else {
        k.track
            .presentation_offset(movie.timescale)
            .map(Rational::round)
    };
    start
        .ok_or(unsupported(
            "an origin of a stream whose start is not known",
        ))?
        .checked_sub(origin)
        .and_then(|delay| u64::try_from(delay).ok())
        .ok_or(unsupported("a stream that starts before the origin"))
}

/// The edit list of a copied stream whose source's presentation moves
/// `origin` earlier (ISO/IEC 14496-12 8.6.6): an empty edit up to the
/// stream's own start, when that is later, then the source's media edits,
/// or without an edit list one from the first composition time to the end of
/// the frame presented last. `factor` turns the source's movie ticks into
/// `movie_timescale`'s.
fn shifted_edits(
    movie: &Movie,
    k: &Kept<'_>,
    origin: Rational,
    factor: u32,
    movie_timescale: u32,
) -> Result<Vec<Edit>, Error> {
    let timescale = k.track.timescale;
    let mut out = Vec::with_capacity(k.edits.len().saturating_add(2));
    let empty = delay(movie, k, origin)?;
    if empty > 0 {
        out.push(Edit {
            duration: rescale(empty, timescale, movie_timescale)?,
            media_time: -1,
            rate: Edit::UNIT_RATE,
        });
    }
    if k.edits.is_empty() {
        let media_time = k.composition_start.ok_or_else(overflow)?;
        let length = u64::try_from(media_time)
            .ok()
            .and_then(|start| k.composition_end.checked_sub(start))
            .filter(|length| *length > 0)
            .ok_or(unsupported("an origin leaves no presentation"))?;
        out.push(Edit {
            duration: rescale(length, timescale, movie_timescale)?,
            media_time,
            rate: Edit::UNIT_RATE,
        });
        return Ok(out);
    }
    for e in k.edits.iter().skip_while(|e| e.media_time == -1) {
        out.push(Edit {
            duration: e
                .duration
                .checked_mul(u64::from(factor))
                .ok_or_else(overflow)?,
            media_time: match e.media_time {
                -1 => -1,
                time => time
                    .checked_sub(k.first_dts)
                    .filter(|t| *t >= 0)
                    .ok_or(unsupported("an edit starts before the first sample"))?,
            },
            rate: e.rate,
        });
    }
    Ok(out)
}

/// The output edit list, in `movie_timescale` ticks: the source's (already
/// in those ticks), with media times moved by the first decode time
/// (output decode times start at 0). Without an edit list, a first decode
/// time above 0 becomes an empty edit of that length, rounded to the movie
/// timescale, then a media edit from media time 0 to `composition_end`,
/// where the frame presented last ends (from the first decode time): the
/// source presents every frame at its composition time, and with B-frames
/// that runs past the sum of the decode durations. A last edit of
/// duration 0 in a source with fragments, which lasts to the end of the
/// media, gets the length up to `shown_end`.
fn edits(
    movie: &Movie,
    track: &Track,
    movie_timescale: u32,
    entries: &[Edit],
    first_dts: i64,
    shown_end: u64,
    composition_end: u64,
) -> Result<Vec<Edit>, Error> {
    let first = u64::try_from(first_dts).map_err(|_| overflow())?;
    if entries.is_empty() {
        if first == 0 {
            return Ok(Vec::new());
        }
        return Ok(vec![
            Edit {
                duration: rescale(first, track.timescale, movie_timescale)?,
                media_time: -1,
                rate: Edit::UNIT_RATE,
            },
            Edit {
                duration: rescale(composition_end, track.timescale, movie_timescale)?,
                media_time: 0,
                rate: Edit::UNIT_RATE,
            },
        ]);
    }
    let last = entries.len().saturating_sub(1);
    let mut out = Vec::new();
    out.try_reserve_exact(entries.len())
        .map_err(|_| overflow())?;
    for (i, e) in entries.iter().enumerate() {
        if e.media_time == -1 {
            out.push(*e);
            continue;
        }
        let media_time = e
            .media_time
            .checked_sub(first_dts)
            .filter(|t| *t >= 0)
            .ok_or(unsupported("an edit starts before the first sample"))?;
        let open = open_length(movie, entries, first_dts, shown_end).filter(|_| i == last);
        let duration = match open {
            Some(length) => rescale_up(length, track.timescale, movie_timescale)?,
            None => e.duration,
        };
        out.push(Edit {
            duration,
            media_time,
            rate: e.rate,
        });
    }
    Ok(out)
}

/// `ftyp`: major brand `isom`, compatible `isom`, `iso2` and `mp41`, plus
/// the brands that the kept codecs' bindings define.
fn file_type(kept: &[Kept<'_>]) -> FileType {
    let mut compatible = vec![FourCc(*b"isom"), FourCc(*b"iso2"), FourCc(*b"mp41")];
    let has = |codec| kept.iter().any(|k| k.codec == codec);
    if has(Codec::H264) {
        compatible.push(FourCc(*b"avc1"));
    }
    if has(Codec::Av1) {
        compatible.push(FourCc(*b"av01"));
    }
    if has(Codec::Opus) {
        compatible.push(FourCc(*b"Opus"));
    }
    FileType {
        major: FourCc(*b"isom"),
        minor: 0x200,
        compatible,
    }
}

/// The summary's dropped boxes: those outside the tracks (with the movie's
/// sanitized metadata), then each kept source stream's once, in source
/// order (a stream written twice has its boxes listed once), then the
/// metadata boxes too large to copy, each once; each group in file order;
/// at most [`MAX_REPORTED`].
fn report(
    file: &FileScan,
    movie_gone: &[Gone],
    kept: &[Kept<'_>],
    retained: &Retained,
) -> (Vec<DroppedBox>, u64) {
    let mut listed = Vec::new();
    let mut more = file.skipped.more;
    let mut add = |stream: Option<usize>,
                   s: &Skipped,
                   reason: BoxDropReason,
                   kind: Option<MetadataKind>,
                   name: Option<&String>| {
        if listed.len() >= MAX_REPORTED {
            more = more.saturating_add(1);
            return;
        }
        let mut path = Vec::with_capacity(MAX_PATH.saturating_add(1));
        path.extend_from_slice(s.parent.kinds());
        path.push(s.header.kind);
        listed.push(DroppedBox {
            stream_index: stream,
            path,
            offset: s.header.offset,
            size: s.header.size,
            reason,
            kind,
            name: name.cloned(),
        });
    };
    let mut outside: Vec<(
        &Skipped,
        BoxDropReason,
        Option<MetadataKind>,
        Option<&String>,
    )> = file
        .skipped
        .listed
        .iter()
        .map(|s| (s, BoxDropReason::NotCarried, None, None))
        .collect();
    outside.extend(
        movie_gone
            .iter()
            .map(|g| (&g.skipped, g.reason, g.kind, g.name.as_ref())),
    );
    outside.sort_by_key(|(s, ..)| s.header.offset);
    for (s, reason, kind, name) in outside {
        add(None, s, reason, kind, name);
    }
    let mut sources: Vec<&Kept<'_>> = Vec::new();
    for k in kept.iter().filter(|k| k.input == 0) {
        if !sources
            .iter()
            .any(|s| s.track.stream_index == k.track.stream_index)
        {
            sources.push(k);
        }
    }
    sources.sort_by_key(|k| k.track.stream_index);
    let mut trak_more = 0u64;
    for k in sources {
        let stream = Some(k.track.stream_index);
        let mut mine: Vec<(
            &Skipped,
            BoxDropReason,
            Option<MetadataKind>,
            Option<&String>,
        )> = Vec::new();
        if let Some(trak) = file.traks.get(k.track.stream_index) {
            mine.extend(
                trak.skipped
                    .listed
                    .iter()
                    .map(|s| (s, BoxDropReason::NotCarried, None, None)),
            );
            trak_more = trak_more.saturating_add(trak.skipped.more);
        }
        mine.extend(
            k.gone
                .iter()
                .map(|g| (&g.skipped, g.reason, g.kind, g.name.as_ref())),
        );
        mine.sort_by_key(|(s, ..)| s.header.offset);
        for (s, reason, kind, name) in mine {
            add(stream, s, reason, kind, name);
        }
    }
    let mut seen = BTreeSet::new();
    for (stream, s) in &retained.too_large {
        if (stream.is_none() || kept.iter().any(|k| Some(k.track.stream_index) == *stream))
            && seen.insert((*stream, s.header.offset))
        {
            add(*stream, s, BoxDropReason::TooLarge, None, None);
        }
    }
    (listed, more.saturating_add(trak_more))
}

fn unsupported(reason: &'static str) -> Error {
    Error::Unsupported { reason }
}

#[cfg(test)]
mod tests {
    use super::make_names_readable;

    #[test]
    fn the_boxes_around_a_filled_name_stay() {
        let boxed = |kind: &[u8; 4], payload: &[u8]| {
            let size = (payload.len() as u32 + 8).to_be_bytes();
            [&size[..], kind, payload].concat()
        };
        let (before, after) = (boxed(b"titl", b"T"), boxed(b"cprt", b"\0\0\0\0\x55\xc4C\0"));
        let around = |name: &[u8]| [&before[..], &boxed(b"name", name), &after].concat();
        for (name, wanted) in [("日", "日\0\0"), ("日本", "日本"), ("abc", "abc")] {
            let mut user_data = around(name.as_bytes());
            make_names_readable(&mut user_data);
            assert_eq!(user_data, around(wanted.as_bytes()), "{name}");
        }
    }
}
