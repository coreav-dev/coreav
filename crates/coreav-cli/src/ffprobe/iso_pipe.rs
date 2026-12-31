//! What `ffprobe` states of an ISO base media file it reads from a pipe,
//! where it differs from the same file on disk
//! (`docs/design/ffprobe-stdin-json.md`, "Media of any size").

use super::iso::{Head, head, only_empty_edits, stream, video_info, video_rates};
use super::model::Value;
use super::video::VideoInfo;
use super::{Reach, Report, Stream, StreamKind};
use crate::error::Failure;
use coreav_isobmff::{Budget, Codec, Color, EditList, Limits, Movie, Profile, Source, Track};

/// How far before the end of the movie box `ffprobe` can still return to
/// a sample.
const HELD: u64 = 65_536;

/// The longest file, up to the end of its movie box, that `ffprobe` holds
/// whole however the pipe's writer divides its writes. Between this and
/// [`HELD`] its answer depends on them.
pub const ALWAYS_HELD: u64 = 32_768;

/// What the first sample of every track of a file read forward may span.
pub const FIRST_SAMPLES: u64 = 1 << 20;

/// What must follow the first samples: the longest AC-3 or E-AC-3 frame,
/// whose cut-off start `ffprobe` would report as an error.
const FOLLOWING: usize = 4096;

/// The samples `ffprobe` analyses at most, from the first one.
const ANALYSED: u64 = 5_000_000;

/// How far the decode times of two tracks may be apart at one file position.
const SKEW_MICROS: i128 = 2_000_000;

/// The samples whose placement is checked at most, all tracks together.
const PLACED: usize = 1 << 16;

/// The entries `ffprobe` takes from decoded or parsed samples.
const DECODED: [&str; 17] = [
    "profile",
    "coded_width",
    "coded_height",
    "has_b_frames",
    "sample_aspect_ratio",
    "display_aspect_ratio",
    "pix_fmt",
    "level",
    "color_range",
    "color_space",
    "color_transfer",
    "color_primaries",
    "chroma_location",
    "field_order",
    "r_frame_rate",
    "avg_frame_rate",
    "bits_per_raw_sample",
];

/// The entries that say what a stream holds.
const CODEC: [&str; 3] = ["codec_name", "codec_long_name", "codec_type"];

fn unqualified() -> Failure {
    Failure::Unsupported("this MP4 layout is not qualified on standard input".to_owned())
}

fn require(holds: bool) -> Result<(), Failure> {
    holds.then_some(()).ok_or_else(unqualified)
}

/// Refuses a movie whose report from a pipe is not established, and takes
/// out of `report` what `ffprobe` does not learn without the samples.
pub(super) fn apply<S: Source>(
    report: &mut Report,
    movie: &Movie,
    source: &mut S,
    size: u64,
    limits: &Limits,
    reach: Reach,
) -> Result<(), Failure> {
    match reach {
        Reach::Any => return Ok(()),
        Reach::Whole => return in_file_order(report, movie, source, limits),
        Reach::Held | Reach::Forward | Reach::Tables => {}
    }
    let picture_chapters = report.streams.iter().any(|stream| {
        stream
            .disposition
            .iter()
            .any(|(key, value)| *key == "timed_thumbnails" && !matches!(value, Value::Int(0)))
    });
    // `ffprobe` may decode an H.264 order that is not found here; it decodes
    // none where the edit list presents nothing.
    let undecided_order = movie
        .tracks
        .iter()
        .zip(&report.streams)
        .any(|(track, stream)| {
            track.description.codec == Codec::H264
                && !only_empty_edits(movie, track)
                && stream
                    .entries
                    .iter()
                    .any(|(key, value)| *key == "field_order" && !matches!(value, Value::Str(_)))
        });
    require(
        !movie.fragmented
            && !movie.compressed
            && movie.dropped.is_empty()
            && !picture_chapters
            && !undecided_order
            && report.covers.is_empty()
            && report
                .streams
                .iter()
                .all(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio)),
    )?;
    match reach {
        Reach::Any | Reach::Whole => Ok(()),
        Reach::Held => sampled(movie, source, limits),
        Reach::Forward => interleaved(movie, source, size, limits),
        Reach::Tables => without_samples(report, movie, source, size, limits),
    }
}

/// Requires that every track has a first sample in the part that is read.
fn sampled<S: Source>(movie: &Movie, source: &mut S, limits: &Limits) -> Result<(), Failure> {
    for track in &movie.tracks {
        let head = head(movie, track, &mut *source, limits).map_err(Failure::library)?;
        require(head.first.is_some())?;
    }
    Ok(())
}

/// Requires that reading in file order and in decode order meet the same
/// samples early on, and that the first ones have arrived.
fn interleaved<S: Source>(
    movie: &Movie,
    source: &mut S,
    size: u64,
    limits: &Limits,
) -> Result<(), Failure> {
    let mut placed: Vec<(u64, i128)> = Vec::new();
    let mut firsts = Vec::with_capacity(movie.tracks.len());
    let mut end = u64::MAX;
    for track in &movie.tracks {
        let mut budget = Budget::new(limits);
        let packets = movie
            .packets(track.index, &mut *source, limits, &mut budget)
            .map_err(Failure::library)?;
        let mut last: Option<u64> = None;
        for packet in packets {
            let packet = packet.map_err(Failure::library)?;
            require(placed.len() < PLACED && last.is_none_or(|last| last <= packet.offset))?;
            if last.is_none() {
                firsts.push((packet.offset, packet.size));
                end = end.min(packet.offset.saturating_add(ANALYSED));
            }
            last = Some(packet.offset);
            let micros = i128::from(packet.dts) * 1_000_000 / i128::from(track.timescale.max(1));
            placed.push((packet.offset, micros));
            if packet.offset > end {
                break;
            }
        }
    }
    let start = firsts.iter().map(|(offset, _)| *offset).min();
    require(
        firsts.len() == movie.tracks.len()
            && firsts.iter().all(|(offset, bytes)| {
                start.is_some_and(|start| offset - start + u64::from(*bytes) <= FIRST_SAMPLES)
            }),
    )?;
    placed.sort_unstable();
    let mut latest = i128::MIN;
    for (_, micros) in placed {
        latest = latest.max(micros);
        require(latest - micros <= SKEW_MICROS)?;
    }
    let settled = firsts
        .iter()
        .map(|(offset, bytes)| offset.saturating_add(u64::from(*bytes)))
        .max()
        .filter(|settled| *settled <= size)
        .ok_or_else(unqualified)?;
    let mut following = [0u8; FOLLOWING];
    let more = usize::try_from(size - settled).map_or(FOLLOWING, |more| more.min(FOLLOWING));
    source
        .read_exact_at(settled, following.get_mut(..more).unwrap_or_default())
        .map_err(Failure::library)
}

/// Takes out of `report` what `ffprobe` would have to go back for: the time
/// code and chapter samples, and the tracks that it has not met where its
/// reading in file order ends ([`met_before_the_end`]).
fn in_file_order<S: Source>(
    report: &mut Report,
    movie: &Movie,
    source: &mut S,
    limits: &Limits,
) -> Result<(), Failure> {
    for stream in &mut report.streams {
        stream.tags.retain(|(key, _)| key != "timecode");
    }
    if !movie.chapter_references.is_empty() {
        let mut plain = movie.clone();
        plain.chapter_references.clear();
        for (track, reported) in plain.tracks.iter().zip(&mut report.streams) {
            if movie.chapter_references.contains(&track.track_id) {
                let head = head(&plain, track, &mut *source, limits).map_err(Failure::library)?;
                let text = stream(&plain, track, &head, None, None);
                restate(reported, &text, &CODEC);
            }
        }
    }
    let Some(met) = met_before_the_end(movie, source, limits) else {
        return Ok(());
    };
    let unmet = movie.tracks.iter().zip(&mut report.streams).zip(met);
    for ((track, reported), _) in unmet.filter(|(_, met)| !met) {
        // Other codecs keep the entries of a file on disk: what `ffprobe`
        // lacks of them is not known.
        if let Ok(undecoded) = undecoded(movie, track, source, limits) {
            restate(reported, &undecoded, &DECODED);
        }
    }
    Ok(())
}

/// Which tracks have a sample read before `ffprobe` meets one stored more
/// than [`HELD`] behind what it has read, where it stops; one less far behind
/// may be found, depending on the pipe's writer. `None` where it reads them
/// all, or where the sample tables cannot be read or place more than
/// [`PLACED`]. Of the tracks' next samples it reads the first in the file
/// (found black box: 1,800 files of shuffled chunks).
fn met_before_the_end<S: Source>(
    movie: &Movie,
    source: &mut S,
    limits: &Limits,
) -> Option<Vec<bool>> {
    let mut samples = Vec::with_capacity(movie.tracks.len());
    let mut left = PLACED;
    for track in &movie.tracks {
        let mut budget = Budget::new(limits);
        let packets = movie
            .packets(track.index, &mut *source, limits, &mut budget)
            .ok()?;
        let mut placed = Vec::new();
        for packet in packets {
            let packet = packet.ok()?;
            left = left.checked_sub(1)?;
            placed.push((packet.offset, u64::from(packet.size)));
        }
        samples.push(placed.into_iter());
    }
    let mut met = vec![false; samples.len()];
    let mut read = 0u64;
    loop {
        let next = samples.iter().enumerate().filter_map(|(index, samples)| {
            let (offset, size) = samples.as_slice().first()?;
            Some((*offset, index, *size))
        });
        let (offset, index, size) = next.min()?;
        if offset.saturating_add(HELD) < read {
            return Some(met);
        }
        read = read.max(offset.saturating_add(size));
        samples.get_mut(index)?.next();
        *met.get_mut(index)? = true;
    }
}

/// Gives the entries `keys` of `reported` the values that `other` has.
fn restate(reported: &mut Stream, other: &Stream, keys: &[&str]) {
    for (key, value) in &mut reported.entries {
        if keys.contains(key) {
            if let Some((_, own)) = other.entries.iter().find(|(k, _)| k == key) {
                value.clone_from(own);
            }
        }
    }
}

/// Replaces what only samples show in the entries of H.264 and AAC tracks.
fn without_samples<S: Source>(
    report: &mut Report,
    movie: &Movie,
    source: &mut S,
    size: u64,
    limits: &Limits,
) -> Result<(), Failure> {
    let mut unreached: Option<(usize, u64)> = None;
    for (index, (track, reported)) in movie.tracks.iter().zip(&mut report.streams).enumerate() {
        let head = head(movie, track, &mut *source, limits).map_err(Failure::library)?;
        let (offset, _) = head.first.ok_or_else(unqualified)?;
        require(
            matches!(track.edit_list, EditList::None | EditList::Simple { .. })
                && size.saturating_sub(offset) > HELD,
        )?;
        if unreached.is_none_or(|(_, first)| offset < first) {
            unreached = Some((index, offset));
        }
        let undecoded = undecoded(movie, track, &mut *source, limits)?;
        restate(reported, &undecoded, &DECODED);
    }
    require(unreached.is_some())?;
    report.unreached = unreached;
    Ok(())
}

/// An H.264 or AAC track described from the movie box alone.
fn undecoded<S: Source>(
    movie: &Movie,
    track: &Track,
    source: &mut S,
    limits: &Limits,
) -> Result<Stream, Failure> {
    require(track.descriptions == 1 && !track.external_data && track.warnings.is_empty())?;
    let head = head(movie, track, &mut *source, limits).map_err(Failure::library)?;
    let mut bare = track.clone();
    bare.description.profile = None;
    let info = match track.description.codec {
        Codec::H264 => Some(undecoded_avc(movie, track, &mut bare, &head, source)?),
        Codec::Aac => {
            require(plain_aac(track))?;
            None
        }
        _ => return Err(unqualified()),
    };
    Ok(stream(movie, &bare, &head, info, None))
}

fn undecoded_avc<S: Source>(
    movie: &Movie,
    track: &Track,
    bare: &mut Track,
    head: &Head,
    source: &mut S,
) -> Result<VideoInfo, Failure> {
    let d = &track.description;
    require(
        d.fourcc.0 == *b"avc1"
            && d.codec_config
                .as_ref()
                .is_some_and(|c| c.kind.0 == *b"avcC")
            && !d
                .entry_boxes
                .iter()
                .any(|c| matches!(&c.kind.0, b"colr" | b"fiel")),
    )?;
    bare.description.parameter_set_color = None;
    bare.description.color = Color::default();
    let info = VideoInfo {
        has_b_frames: Some(head.reorder),
        ..VideoInfo::default()
    };
    let parsed = video_info(track, head, source).unwrap_or_default();
    let rates = |info| video_rates(movie, track, head, info, None);
    require(rates(&parsed) == rates(&info))?;
    Ok(info)
}

/// AAC-LC whose configuration rules out the extensions a decoder may find
/// in the samples.
fn plain_aac(track: &Track) -> bool {
    let d = &track.description;
    let lc = matches!(
        d.profile,
        Some(Profile::Aac {
            object_type: 2,
            sbr: false,
            ps: false,
        })
    );
    lc && d
        .codec_config
        .as_ref()
        .filter(|config| config.kind.0 == *b"esds")
        .and_then(|config| coreav_isobmff::esds_decoder_specific_info(&config.data)?.1)
        .is_some_and(coreav_isobmff::aac_has_explicit_no_sbr)
}
