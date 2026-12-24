//! What `ffprobe` states of an ISO base media file it reads from a pipe,
//! where it differs from the same file on disk
//! (`docs/design/ffprobe-stdin-json.md`, "Media of any size").

use super::iso::{Head, head, stream, unsettled_edits, video_info, video_rates};
use super::model::Value;
use super::video::VideoInfo;
use super::{Reach, Report, StreamKind};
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
    if reach == Reach::File {
        return Ok(());
    }
    for (track, stream) in movie.tracks.iter().zip(&report.streams) {
        let reorders = stream
            .entries
            .iter()
            .any(|(key, value)| *key == "has_b_frames" && !matches!(value, Value::Int(0)));
        let unsettled = unsettled_edits(movie, track, reorders, &mut *source, limits)
            .map_err(Failure::library)?;
        require(!unsettled)?;
    }
    if reach == Reach::Any {
        return Ok(());
    }
    let picture_chapters = report.streams.iter().any(|stream| {
        stream
            .disposition
            .iter()
            .any(|(key, value)| *key == "timed_thumbnails" && !matches!(value, Value::Int(0)))
    });
    // `ffprobe` may decode an H.264 order that is not found here.
    let undecided_order = movie
        .tracks
        .iter()
        .zip(&report.streams)
        .any(|(track, stream)| {
            track.description.codec == Codec::H264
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
        Reach::File | Reach::Any => Ok(()),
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
            track.descriptions == 1
                && !track.external_data
                && track.warnings.is_empty()
                && matches!(track.edit_list, EditList::None | EditList::Simple { .. })
                && size.saturating_sub(offset) > HELD,
        )?;
        if unreached.is_none_or(|(_, first)| offset < first) {
            unreached = Some((index, offset));
        }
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
        let undecoded = stream(movie, &bare, &head, info, None);
        for (key, value) in &mut reported.entries {
            if DECODED.contains(key) {
                if let Some((_, own)) = undecoded.entries.iter().find(|(k, _)| k == key) {
                    value.clone_from(own);
                }
            }
        }
    }
    require(unreached.is_some())?;
    report.unreached = unreached;
    Ok(())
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
    require(video_rates(movie, track, head, &parsed) == video_rates(movie, track, head, &info))?;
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
