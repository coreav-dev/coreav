//! Join round trips (`docs/design/join.md`): the output is probed by
//! `coreav-isobmff`; each output track must hold the inputs' samples one
//! input after another, every sample once and in order, with each input's
//! bytes, sizes, decode durations (the last one of an input possibly
//! extended), sync flags and composition offsets. The output's edit lists,
//! read here independently of the writer, must present every sample an
//! input presents at its input time plus the input's offset, and nothing
//! else. Incompatible inputs must fail with the input and the difference.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;
mod movies;

use coreav_isobmff::{
    Allowlist, Budget, Codec, EditList, Error, FourCc, Limits, Movie, Packet, Rational,
    SliceSource, Source, TrackKind, probe,
};
use coreav_isobmff_write::{
    AudioChoice, ClipOptions, ExtractError, JoinAudio, JoinCompatibility, JoinError, JoinOptions,
    JoinSummary, JoinTrack, Mismatch, Placement, SplitAt, SplitOptions, VideoChoice, clip_mp4,
    join_mp4, split_mp4,
};
use movies::{S, TrackSpec, aac_audio, av_movie, ibbp_video, movie, on_clock};
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;

fn q(num: i128, den: u64) -> Rational {
    Rational::new(num, den).unwrap()
}

fn sum(a: Rational, b: Rational) -> Rational {
    a.checked_add(b).unwrap()
}

fn join_with(inputs: &[&[u8]], audio: JoinAudio) -> Result<(JoinSummary, Vec<u8>), JoinError> {
    join_choosing(inputs, VideoChoice::First, audio)
}

fn join_choosing(
    inputs: &[&[u8]],
    video: VideoChoice,
    audio: JoinAudio,
) -> Result<(JoinSummary, Vec<u8>), JoinError> {
    let mut out = Vec::new();
    let summary = join_mp4(
        inputs.iter().map(|i| SliceSource::new(i)).collect(),
        &Limits::default(),
        &Allowlist::default(),
        &JoinOptions {
            video,
            audio,
            placement: Placement::AfterVideo,
            compatibility: None,
        },
        &mut out,
    )?;
    assert_eq!(summary.bytes_written, out.len() as u64);
    Ok((summary, out))
}

fn join(inputs: &[&[u8]]) -> Result<(JoinSummary, Vec<u8>), JoinError> {
    join_with(inputs, JoinAudio::First)
}

#[test]
fn h264_field_metadata_still_reports_its_omission() {
    let source = movie(&[ibbp_video(24, 24)]);
    let (summary, output) = join_with(&[&source, &source], JoinAudio::None).unwrap();
    let field = FourCc(*b"fiel");
    assert!(
        probe_all(&source).tracks[0]
            .description
            .other_boxes
            .contains(&field)
    );
    assert!(summary.boxes_left_out.contains(&field));
    assert!(
        !probe_all(&output).tracks[0]
            .description
            .other_boxes
            .contains(&field)
    );
}

fn probe_all(data: &[u8]) -> Movie {
    probe(
        SliceSource::new(data),
        &Limits::default(),
        &Allowlist::default(),
    )
    .unwrap()
}

fn packets(data: &[u8], movie: &Movie, index: usize) -> Vec<Packet> {
    let limits = Limits::default();
    let mut budget = Budget::new(&limits);
    movie
        .packets(index, SliceSource::new(data), &limits, &mut budget)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn bytes(data: &[u8], packet: &Packet) -> Vec<u8> {
    let mut buf = vec![0; packet.size as usize];
    SliceSource::new(data)
        .read_exact_at(packet.offset, &mut buf)
        .unwrap();
    buf
}

// --- Edit lists, read independently of the writer (ISO/IEC 14496-12) -----

fn children(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        out.push((kind, &data[at + 8..at + size]));
        at += size;
    }
    out
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(data)
        .into_iter()
        .find(|(k, _)| k == kind)
        .map(|(_, b)| b)
}

/// A track's movie timescale, media timescale and edit list as (duration,
/// media time).
type EditListOf = (u32, u32, Vec<(u64, i64)>);

/// Per track, its [`EditListOf`].
fn edit_lists(file: &[u8]) -> Vec<EditListOf> {
    let moov = child(file, b"moov").unwrap();
    let mvhd = child(moov, b"mvhd").unwrap();
    let tm = if mvhd[0] == 1 {
        u32::from_be_bytes(mvhd[20..24].try_into().unwrap())
    } else {
        u32::from_be_bytes(mvhd[12..16].try_into().unwrap())
    };
    let mut out = Vec::new();
    for (kind, trak) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let mdhd = child(child(trak, b"mdia").unwrap(), b"mdhd").unwrap();
        let ts = if mdhd[0] == 1 {
            u32::from_be_bytes(mdhd[20..24].try_into().unwrap())
        } else {
            u32::from_be_bytes(mdhd[12..16].try_into().unwrap())
        };
        let mut edits = Vec::new();
        if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
            let count = u32::from_be_bytes(elst[4..8].try_into().unwrap()) as usize;
            for i in 0..count {
                if elst[0] == 1 {
                    let e = &elst[8 + i * 20..];
                    edits.push((
                        u64::from_be_bytes(e[..8].try_into().unwrap()),
                        i64::from_be_bytes(e[8..16].try_into().unwrap()),
                    ));
                } else {
                    let e = &elst[8 + i * 12..];
                    edits.push((
                        u64::from(u32::from_be_bytes(e[..4].try_into().unwrap())),
                        i64::from(i32::from_be_bytes(e[4..8].try_into().unwrap())),
                    ));
                }
            }
        }
        out.push((tm, ts, edits));
    }
    out
}

/// Where the edit list presents a sample whose composition interval is
/// `[cts, cts + sample_duration)`, in seconds (its start may lie before the
/// edit's when the edit starts inside it), when an edit's media range
/// overlaps that interval; `None` when no edit does.
fn present(
    edits: &[(u64, i64)],
    tm: u32,
    ts: u32,
    cts: i64,
    sample_duration: u32,
) -> Option<Rational> {
    if edits.is_empty() {
        return Some(q(i128::from(cts), u64::from(ts)));
    }
    let mut at = q(0, 1);
    for &(duration, media_time) in edits {
        let length = q(i128::from(duration), u64::from(tm));
        if media_time >= 0 {
            let start = q(i128::from(media_time), u64::from(ts));
            let end = sum(start, length);
            let t = q(i128::from(cts), u64::from(ts));
            let t_end = sum(t, q(i128::from(sample_duration), u64::from(ts)));
            // Its interval overlaps the edit's media range (a sample of
            // duration 0 when its start lies in it), as ISO/IEC 14496-12
            // presents the media from the edit's media time.
            let overlaps = if sample_duration > 0 {
                t.checked_lt(end).unwrap() && start.checked_lt(t_end).unwrap()
            } else {
                !t.checked_lt(start).unwrap() && t.checked_lt(end).unwrap()
            };
            if overlaps {
                return Some(sum(at, sum(t, q(-start.num, start.den))));
            }
        }
        at = sum(at, length);
    }
    None
}

fn seconds(r: Rational) -> f64 {
    r.num as f64 / r.den as f64
}

/// The round trip: each output track is the inputs' samples, in order, and
/// presents exactly what each input presents, offset by the input's offset.
fn assert_join(inputs: &[&[u8]], output: &[u8], summary: &JoinSummary) {
    let out_movie = probe_all(output);
    assert!(!out_movie.has_fragments());
    let lists = edit_lists(output);
    // Audio is placed less than a tick of the video before it.
    let tick = q(1, u64::from(lists[0].1));
    for joined in &summary.inputs {
        let behind = sum(joined.audio_offset, tick);
        assert!(!joined.offset.checked_lt(joined.audio_offset).unwrap());
        assert!(joined.offset.checked_lt(behind).unwrap());
    }
    for (track_index, kind) in [TrackKind::Video, TrackKind::Audio].into_iter().enumerate() {
        let Some(out_track) = out_movie.tracks.iter().find(|t| t.kind == kind) else {
            assert!(
                summary
                    .inputs
                    .iter()
                    .all(|i| kind == TrackKind::Video || i.audio.is_none())
            );
            continue;
        };
        let (tm, ts, edits) = &lists[track_index];
        let written = packets(output, &out_movie, out_track.index);
        let mut next = 0usize;
        for (n, (input, joined)) in inputs.iter().zip(&summary.inputs).enumerate() {
            let in_movie = probe_all(input);
            let kept = if kind == TrackKind::Video {
                joined.video
            } else {
                joined.audio.unwrap()
            };
            let in_track = in_movie
                .tracks
                .iter()
                .find(|t| t.stream_index == kept.stream_index)
                .unwrap();
            assert_eq!(in_track.timescale, *ts);
            let run = packets(input, &in_movie, in_track.index);
            assert_eq!(run.len(), kept.samples as usize);
            let out_run = &written[next..next + run.len()];
            let base = out_run[0].dts - run[0].dts;
            for (k, (s, o)) in run.iter().zip(out_run).enumerate() {
                assert_eq!(o.size, s.size, "input {n} sample {k}");
                assert_eq!(bytes(output, o), bytes(input, s), "input {n} sample {k}");
                assert_eq!(o.keyframe, s.keyframe);
                assert_eq!(o.cts - o.dts, s.cts - s.dts);
                assert_eq!(o.dts, s.dts + base, "input {n} sample {k}: decode time");
                let last = k + 1 == run.len();
                if last && kind == TrackKind::Video {
                    assert_eq!(
                        u64::from(o.duration),
                        u64::from(s.duration) + joined.extended
                    );
                } else {
                    assert_eq!(o.duration, s.duration, "input {n} sample {k}");
                }
                // The input's own presentation (one simple edit at most).
                let shown = if s.presented { s.pts } else { None };
                let in_seconds = shown.map(|p| q(p.num, p.den * u64::from(*ts)));
                let out_seconds = present(edits, *tm, *ts, o.cts, o.duration);
                match (in_seconds, out_seconds) {
                    (Some(a), Some(b)) => {
                        let offset = match kind {
                            TrackKind::Video => joined.offset,
                            _ => joined.audio_offset,
                        };
                        let gap = seconds(sum(a, offset)) - seconds(b);
                        let tick = 1.0 / f64::from(*ts);
                        assert!(
                            gap.abs() <= if kind == TrackKind::Video { 0.0 } else { tick },
                            "{kind:?} input {n} sample {k}: {gap} s apart"
                        );
                    }
                    (None, Some(b)) => {
                        panic!(
                            "{kind:?} input {n} sample {k} presented only in the output at {b:?}"
                        )
                    }
                    // A sample whose start the input's edit cuts off (audio
                    // priming that ends inside the edit, say) is presented
                    // from inside it in both.
                    (Some(a), None) => {
                        let edit_start = in_track
                            .presentation_offset(in_movie.timescale)
                            .unwrap_or(q(0, 1));
                        assert!(
                            kind == TrackKind::Audio
                                && s.pts.unwrap().checked_lt(edit_start).unwrap(),
                            "{kind:?} input {n} sample {k} at {a:?} missing from the output"
                        );
                    }
                    (None, None) => {}
                }
            }
            next += run.len();
        }
        assert_eq!(next, written.len(), "every sample once");
    }
}

fn clip(source: &[u8], start: Rational, end: Option<Rational>) -> Result<Vec<u8>, ExtractError> {
    let mut out = Vec::new();
    clip_mp4(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        &ClipOptions {
            video: VideoChoice::First,
            audio: AudioChoice::First,
            start,
            end,
        },
        &mut out,
    )?;
    Ok(out)
}

/// A writer appending to one of the collected outputs.
struct Sink(Rc<RefCell<Vec<Vec<u8>>>>, usize);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut()[self.1].extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn split(source: &[u8], step: Rational) -> Vec<Vec<u8>> {
    split_from(source, step).1
}

/// The segments of `source`, with the first segment's start on the
/// source's timeline.
fn split_from(source: &[u8], step: Rational) -> (Rational, Vec<Vec<u8>>) {
    try_split_from(source, step).unwrap()
}

/// [`split_from`], or the split's refusal.
fn try_split_from(source: &[u8], step: Rational) -> Result<(Rational, Vec<Vec<u8>>), ExtractError> {
    let outputs = Rc::new(RefCell::new(Vec::new()));
    let opened = Rc::clone(&outputs);
    let summary = split_mp4(
        SliceSource::new(source),
        &Limits::default(),
        &Allowlist::default(),
        &SplitOptions {
            video: VideoChoice::First,
            audio: AudioChoice::First,
            at: SplitAt::Every(step),
            keep_tags: false,
        },
        move |index| {
            opened.borrow_mut().push(Vec::new());
            Ok(Sink(Rc::clone(&opened), index))
        },
    )?;
    let outputs = outputs.borrow().clone();
    Ok((summary.segments[0].start, outputs))
}

#[test]
fn split_segments_join_back_into_the_source() {
    let source = av_movie();
    let segments = split(&source, q(1, 1));
    assert_eq!(segments.len(), 4);
    let inputs: Vec<&[u8]> = segments.iter().map(Vec::as_slice).collect();
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    // One edit per track: the segments meet exactly.
    assert_eq!(summary.video_edits, 1);
    assert!(summary.audio_edits <= 1);
    assert!(summary.inputs.iter().all(|i| i.extended == 0));
    // The source's samples, times and edits.
    let (src, joined) = (probe_all(&source), probe_all(&out));
    for (a, b) in src.tracks.iter().zip(&joined.tracks) {
        // The same edit, in each file's movie timescale.
        assert_eq!(
            a.media_edit_duration(src.timescale),
            b.media_edit_duration(joined.timescale),
            "{:?}",
            a.kind
        );
        assert_eq!(
            a.presentation_offset(src.timescale),
            b.presentation_offset(joined.timescale)
        );
        let (pa, pb) = (
            packets(&source, &src, a.index),
            packets(&out, &joined, b.index),
        );
        assert_eq!(pa.len(), pb.len());
        for (x, y) in pa.iter().zip(&pb) {
            assert_eq!(
                (x.size, x.duration, x.dts, x.cts, x.keyframe),
                (y.size, y.duration, y.dts, y.cts, y.keyframe)
            );
            assert_eq!(x.pts, y.pts);
            assert_eq!(bytes(&source, x), bytes(&out, y));
        }
    }
    assert_eq!(summary.duration, q(4, 1));
}

#[test]
fn segments_of_a_source_with_several_edits_join_back() {
    // The first second of the media, then the third and the fourth: the
    // splice falls on a cut, so each segment carries one window and the
    // join puts the two windows back (docs/design/edit-list-writers.md,
    // split decision 5).
    let mut video = ibbp_video(100, 25);
    video.edits = vec![(1000, 1024), (2000, 1024 + 25_600)];
    let source = movie(&[video]);
    let segments = split(&source, q(1, 1));
    assert_eq!(segments.len(), 3);
    let inputs: Vec<&[u8]> = segments.iter().map(Vec::as_slice).collect();
    let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.duration, q(3, 1));
    // One edit per window of the source, and no decode duration extended.
    assert_eq!(summary.video_edits, 2);
    assert!(summary.inputs.iter().all(|i| i.extended == 0));
    // Every sample is back, byte for byte, with its times and its place on
    // the presentation timeline.
    let (src, joined) = (probe_all(&source), probe_all(&out));
    let (pa, pb) = (packets(&source, &src, 0), packets(&out, &joined, 0));
    assert_eq!(pa.len(), pb.len());
    for (x, y) in pa.iter().zip(&pb) {
        assert_eq!(
            (x.size, x.duration, x.dts, x.cts, x.keyframe, x.presented),
            (y.size, y.duration, y.dts, y.cts, y.keyframe, y.presented),
            "sample {}",
            x.sample
        );
        assert_eq!(x.pts, y.pts, "sample {}", x.sample);
        assert_eq!(bytes(&source, x), bytes(&out, y));
    }
}

#[test]
fn clips_keep_their_edits_at_the_joins() {
    let source = av_movie();
    // Clips that end inside a group of pictures, with audio pre-roll.
    let a = clip(&source, q(0, 1), Some(q(13, 10))).unwrap();
    let b = clip(&source, q(21, 10), Some(q(33, 10))).unwrap();
    let inputs: Vec<&[u8]> = vec![&a, &b];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.inputs[1].offset, q(13, 10));
    // 1.3 s each: the second clip starts at the sync sample at 2 s.
    assert_eq!(summary.duration, q(13, 5));
    // Frames after the first clip's end are in its run: its last decode
    // duration is extended so they stay before the second clip's media.
    assert!(summary.inputs[0].extended > 0);
    assert_eq!(summary.video_edits, 2);
    assert_eq!(summary.audio_edits, 2);
    // CoreAV's own reader reports a list of more than one edit as such.
    assert_eq!(probe_all(&out).tracks[0].edit_list, EditList::Multiple);
}

#[test]
fn one_input_is_copied() {
    let source = av_movie();
    let (summary, out) = join(&[&source]).unwrap();
    assert_join(&[&source], &out, &summary);
    let (src, joined) = (probe_all(&source), probe_all(&out));
    for (a, b) in src.tracks.iter().zip(&joined.tracks) {
        assert_eq!(
            a.media_edit_duration(src.timescale),
            b.media_edit_duration(joined.timescale)
        );
    }
}

#[test]
fn a_later_empty_edit_stays_a_gap() {
    // The second input's video and audio start 0.2 s into its movie.
    let mut video = ibbp_video(50, 25);
    video.edits = vec![(200, -1), (2000, 1024)];
    let late = movie(&[video, aac_audio(100, vec![(200, -1), (2000, 2112)])]);
    let source = av_movie();
    let inputs: Vec<&[u8]> = vec![&source, &late];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    // Its earliest presented sample starts where the first input's video
    // ends.
    assert_eq!(summary.inputs[1].video_start, q(4, 1));
    assert_eq!(summary.inputs[1].offset, q(19, 5));
}

/// A second of video and a second of audio that start `video` and `audio` ms
/// into the movie.
fn second_at(video: u32, audio: u32) -> Vec<u8> {
    let delay = |ms: u32, media: i32| match ms {
        0 => vec![(1000, media)],
        _ => vec![(ms, -1), (1000, media)],
    };
    let mut frames = ibbp_video(25, 25);
    frames.edits = delay(video, 1024);
    movie(&[frames, aac_audio(47, delay(audio, 0))])
}

/// `ffmpeg -f segment` keeps the times of the source, and with B-frames the
/// audio starts before the video.
#[test]
fn segments_that_keep_the_times_of_their_source_meet() {
    let parts: Vec<Vec<u8>> = (0..4).map(|i| second_at(i * 1000 + 80, i * 1000)).collect();
    let inputs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    for input in &summary.inputs {
        assert_eq!((input.offset, input.audio_offset), (q(0, 1), q(0, 1)));
    }
    assert_eq!(summary.duration, q(408, 100));
    let gaps = |track: usize| edit_lists(&out)[track].2.iter().filter(|e| e.1 < 0).count();
    assert_eq!((gaps(0), gaps(1)), (1, 0));
    // No start time of the source becomes a gap in another order, nor without
    // audio, nor where it is rounded below the first input's length.
    for (order, offsets) in [([3, 1], [q(0, 1), q(3, 1)]), ([1, 1], [q(0, 1), q(1, 1)])] {
        let inputs = order.map(|i: usize| inputs[i]);
        let (summary, out) = join(&inputs).unwrap();
        assert_join(&inputs, &out, &summary);
        assert_eq!([0, 1].map(|i| summary.inputs[i].offset), offsets);
        let (silent, _) = join_with(&inputs, JoinAudio::None).unwrap();
        assert_eq!(silent.inputs[1].video_start, silent.inputs[0].video_end);
    }
    let rounded = second_at(999, 999);
    for audio in [JoinAudio::First, JoinAudio::None] {
        let (summary, _) = join_with(&[&second_at(0, 0), &rounded], audio).unwrap();
        assert_eq!(summary.inputs[1].offset, q(1, 1000));
    }
}

#[test]
fn audio_that_runs_past_the_video_is_not_cut() {
    let long = movie(&[ibbp_video(25, 25), aac_audio(75, vec![(1500, 0)])]);
    let short = second_at(0, 0);
    let inputs: Vec<&[u8]> = vec![&long, &short, &short];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    let starts: Vec<Rational> = summary.inputs.iter().map(|i| i.video_start).collect();
    // The first input's last frame is held until its audio ends.
    assert_eq!(starts, [q(0, 1), q(3, 2), q(5, 2)]);
    assert_eq!(summary.audio_edits, 3);
    // Nor is it cut by a short input that presents no audio.
    let long = movie(&[ibbp_video(25, 25), aac_audio(141, vec![(3000, 0)])]);
    let mut frames = ibbp_video(4, 4);
    frames.edits = vec![(160, 1024)];
    let quiet = movie(&[frames, aac_audio(10, vec![(160, 10 * 1024)])]);
    let inputs: Vec<&[u8]> = vec![&long, &quiet, &short];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.inputs[1].video_start, q(11, 4));
    assert_eq!(summary.inputs[2].video_start, q(3, 1));
    assert_eq!(edit_lists(&out)[1].2.len(), 2);
}

#[test]
fn an_input_overlaps_the_one_before_by_250_ms_at_most() {
    for (late, offset) in [
        (100, 1000),
        (250, 1000),
        (251, 1001),
        (300, 1050),
        (900, 1650),
    ] {
        for input in [second_at(late, 0), second_at(0, late)] {
            let inputs: Vec<&[u8]> = vec![&input, &input, &input];
            let (summary, out) = join(&inputs).unwrap();
            assert_join(&inputs, &out, &summary);
            for (n, joined) in (0..).zip(&summary.inputs) {
                assert_eq!(joined.audio_offset, q(n * offset, 1000), "{late} ms late");
            }
        }
    }
}

#[test]
fn rounding_to_the_video_clock_does_not_add_up() {
    let mut video = ibbp_video(25, 25);
    video.timescale = 25;
    for sample in &mut video.samples {
        (sample.duration, sample.offset) = (1, 0);
    }
    video.edits = vec![(1000, 0)];
    let input = movie(&[video, aac_audio(48, vec![(1010, 0)])]);
    let inputs: Vec<&[u8]> = vec![&input; 50];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    for (n, joined) in (0..).zip(&summary.inputs) {
        assert_eq!(joined.audio_offset, q(n * 101, 100));
        let ahead = sum(joined.offset, q(-n * 101, 100));
        assert!(!ahead.checked_lt(q(0, 1)).unwrap() && ahead.checked_lt(q(1, 25)).unwrap());
    }
}

/// The limit counts from the exact times: the video before starts at a whole
/// tick, so it can play for less than a tick longer under the next audio. This
/// does not add up either.
#[test]
fn the_overlap_passes_250_ms_by_less_than_a_video_tick() {
    let clip = |video_start: u32, audio: u32| {
        let mut video = ibbp_video(25, 25);
        video.timescale = 25;
        for sample in &mut video.samples {
            (sample.duration, sample.offset) = (1, 0);
        }
        video.edits = match video_start {
            0 => vec![(1000, 0)],
            _ => vec![(video_start, -1), (1000, 0)],
        };
        movie(&[video, aac_audio(48, vec![(audio, 0)])])
    };
    let (long, short, late) = (clip(0, 1010), clip(0, 500), clip(400, 1000));
    let inputs: Vec<&[u8]> = vec![&long, &short, &late];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.inputs[1].video_start, q(104, 100));
    assert_eq!(summary.inputs[2].audio_offset, q(176, 100));
    let inputs: Vec<&[u8]> = vec![&late; 50];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    for (n, joined) in (0..).zip(&summary.inputs) {
        assert_eq!(joined.audio_offset, q(n * 115, 100));
        let ahead = sum(joined.offset, q(-n * 115, 100));
        assert!(!ahead.checked_lt(q(0, 1)).unwrap() && ahead.checked_lt(q(1, 25)).unwrap());
    }
}

/// Inputs that cannot be joined by the times of both tracks are joined by the
/// video's: where a frame would be held for longer than a sample's duration
/// can state, and where the exact times need more than 64 bits.
#[test]
fn inputs_that_do_not_fit_by_both_tracks_follow_the_video() {
    let clock = |timescale: u32, factor: u16| {
        let mut video = ibbp_video(25, 25);
        video.timescale = timescale;
        for sample in &mut video.samples {
            sample.duration *= u32::from(factor);
            sample.offset *= i32::from(factor);
        }
        video
    };
    let mut video = clock(800_000_000, 62_500);
    video.edits = vec![(1000, 1024 * 62_500)];
    let long = movie(&[video, aac_audio(330, vec![(7000, 0)])]);
    let (summary, _) = join(&[&long, &long]).unwrap();
    assert_eq!(summary.inputs[1].video_start, q(1, 1));
    let on = |movie_clock: u32| {
        let mut video = clock(29_970_628, 2341);
        video.edits = vec![(300_001, -1), (900_001, 1024 * 2341)];
        let audio = aac_audio(90, vec![(310_003, -1), (1_500_007, 2112)]);
        on_clock(movie(&[video, audio]), movie_clock)
    };
    let (summary, _) = join(&[&on(999_983), &on(1_000_003)]).unwrap();
    assert_eq!(summary.inputs[1].video_start, summary.inputs[0].video_end);
}

/// Placed at given times (`Placement::At`, the concat demuxer's), each
/// input goes there, rounded to the video's ticks; the previous input's
/// last frame is held until then; an input that would start before the
/// previous one's video ends fails the join.
#[test]
fn inputs_go_where_they_are_placed() {
    let source = av_movie();
    let inputs: Vec<&[u8]> = vec![&source, &source];
    let (after, _) = join(&inputs).unwrap();
    let end = after.inputs[0].video_end;
    let placed = |at: Vec<Rational>| {
        let mut out = Vec::new();
        join_mp4(
            inputs.iter().map(|i| SliceSource::new(i)).collect(),
            &Limits::default(),
            &Allowlist::default(),
            &JoinOptions {
                video: VideoChoice::First,
                audio: JoinAudio::First,
                placement: Placement::At(at),
                compatibility: None,
            },
            &mut out,
        )
        .map(|summary| (summary, out))
    };
    let later = sum(end, q(1, 3));
    let (summary, out) = placed(vec![q(0, 1), later]).unwrap();
    assert_join(&inputs, &out, &summary);
    let ticks = |r: Rational| r.num * 12_800 / i128::from(r.den);
    assert_eq!(ticks(summary.inputs[1].offset), ticks(later) + 1);
    assert_eq!(summary.inputs[0].video_end, summary.inputs[1].video_start);
    assert!(summary.inputs[0].extended > 0);
    assert!(matches!(
        placed(vec![q(0, 1), q(0, 1)]),
        Err(JoinError::Output(Error::Unsupported {
            reason: "an input placed before the previous input's video ends"
        }))
    ));
    for first in [q(-1, 1), q(1, 1)] {
        assert!(matches!(
            placed(vec![first, sum(later, first)]),
            Err(JoinError::Output(Error::Unsupported {
                reason: "a placement whose first input is not at 0"
            }))
        ));
    }
    assert!(matches!(
        placed(vec![q(0, 1)]),
        Err(JoinError::Output(Error::Unsupported {
            reason: "a placement that does not name every input once"
        }))
    ));
}

#[test]
fn video_only() {
    let source = av_movie();
    let video_only = movie(&[ibbp_video(50, 25)]);
    let inputs: Vec<&[u8]> = vec![&source, &video_only];
    assert!(matches!(
        join(&inputs),
        Err(JoinError::Mismatch {
            input: 1,
            mismatch: Mismatch::AudioTrack { present: false }
        })
    ));
    let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
    assert!(summary.inputs.iter().all(|i| i.audio.is_none()));
    assert_eq!(probe_all(&out).tracks.len(), 1);
    assert_join(&inputs, &out, &summary);
}

#[test]
fn segments_of_frames_that_overlap_by_a_tick_join_back() {
    // P frames presented one tick late: each overlaps the next frame by a
    // tick, as reordered frames of variable frame rate sources do, and the
    // last frame shown before each cut (a P frame) ends a tick after the
    // segment's edit.
    let mut video = ibbp_video(100, 25);
    for sample in &mut video.samples {
        if sample.offset == 2048 {
            sample.offset += 1;
        }
    }
    let source = movie(&[video]);
    let segments = split(&source, q(1, 1));
    assert!(segments.len() > 1);
    let inputs: Vec<&[u8]> = segments.iter().map(Vec::as_slice).collect();
    let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.video_edits, 1, "{summary:?}");
    assert!(
        summary.inputs.iter().all(|i| i.extended == 0),
        "{summary:?}"
    );
}

#[test]
fn an_edit_within_the_declared_media_ends_the_input() {
    // A second of video (media 1,024 to 13,824 composed) whose edit, from
    // media time 1,024, lasts 1.2 s: shown until the edit ends when the
    // media's declared duration covers it, and until the last frame ends
    // when not, as the stream duration has it.
    let mut video = ibbp_video(25, 25);
    video.edits = vec![(1200, 1024)];
    let short = movie(&[video]);
    // The media header's timescale (12,800) and duration (12,800), the
    // duration patched to 16,384: the edit's end.
    let declared = patch(
        &short,
        &[0, 0, 0x32, 0, 0, 0, 0x32, 0],
        &[0, 0, 0x32, 0, 0, 0, 0x40, 0],
    );
    for (source, end) in [(&declared, q(6, 5)), (&short, q(1, 1))] {
        let inputs: Vec<&[u8]> = vec![source, source];
        let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
        assert_join(&inputs, &out, &summary);
        assert_eq!(summary.inputs[0].video_end, end);
        assert_eq!(summary.inputs[1].offset, end);
    }
}

#[test]
fn unedited_video_keeps_its_full_composition_span() {
    for delay in [0, 512, 4096] {
        let mut video = ibbp_video(25, 25);
        video.edits.clear();
        for sample in &mut video.samples {
            sample.offset += delay;
        }
        let first = q(i128::from(1024 + delay), 12_800);
        let end = sum(first, q(1, 1));
        let source = movie(&[video]);
        let inputs: Vec<&[u8]> = vec![&source, &source];
        for placement in [Placement::AfterVideo, Placement::At(vec![q(0, 1), q(2, 1)])] {
            let mut output = Vec::new();
            let summary = join_mp4(
                inputs.iter().map(|input| SliceSource::new(input)).collect(),
                &Limits::default(),
                &Allowlist::default(),
                &JoinOptions {
                    video: VideoChoice::First,
                    audio: JoinAudio::None,
                    placement: placement.clone(),
                    compatibility: None,
                },
                &mut output,
            )
            .unwrap();
            assert_join(&inputs, &output, &summary);
            assert_eq!(summary.inputs[0].video_start, first);
            let expected = match placement {
                Placement::AfterVideo => end,
                Placement::At(_) => sum(q(2, 1), first),
            };
            assert_eq!(summary.inputs[0].video_end, expected);
        }
    }
}

#[test]
fn decode_duration_does_not_trim_composition_delayed_frames_on_a_round_trip() {
    let mut video = ibbp_video(25, 25);
    video.edits.clear();
    let source = movie(&[video]);
    let (_, output) = join_with(&[&source, &source], JoinAudio::None).unwrap();
    let joined = probe_all(&output);
    let track = &joined.tracks[0];
    assert_eq!(track.mdhd_duration, track.sample_duration);
    let expected: Vec<_> = packets(&output, &joined, 0)
        .into_iter()
        .filter(|packet| packet.presented)
        .map(|packet| bytes(&output, &packet))
        .collect();
    assert_eq!(expected.len(), 50);
    let copied = clip(&output, q(0, 1), None).unwrap();
    let movie = probe_all(&copied);
    let actual: Vec<_> = packets(&copied, &movie, 0)
        .into_iter()
        .filter(|packet| packet.presented)
        .map(|packet| bytes(&copied, &packet))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn lossless_join_metadata_combines_both_inputs_without_changing_packets() {
    let flac = |minimum: u16, maximum: u16, low: u32, high: u32| {
        let mut config = common::dfla(12_800, 16)[8..].to_vec();
        config[8..10].copy_from_slice(&minimum.to_be_bytes());
        config[10..12].copy_from_slice(&maximum.to_be_bytes());
        config[12..15].copy_from_slice(&low.to_be_bytes()[1..]);
        config[15..18].copy_from_slice(&high.to_be_bytes()[1..]);
        config[26..42].fill(0xaa);
        common::av_movie_with(
            common::lossless_entry(b"fLaC", common::bx(b"dfLa", &config)),
            false,
        )
    };
    let first = flac(256, 4096, 10, 500);
    let second = flac(128, 8192, 8, 750);
    let (summary, output) = join(&[&first, &second]).unwrap();
    assert_join(&[&first, &second], &output, &summary);
    let movie = probe_all(&output);
    let config = &movie.tracks[1]
        .description
        .codec_config
        .as_ref()
        .unwrap()
        .data;
    assert_eq!(&config[8..12], &[0, 128, 32, 0]);
    assert_eq!(&config[12..18], &[0, 0, 8, 0, 2, 238]);
    assert_eq!(
        u64::from_be_bytes(config[18..26].try_into().unwrap()) & ((1 << 36) - 1),
        4096
    );
    assert_eq!(&config[26..42], &[0; 16]);

    let alac = |maximum: u32, average: u32| {
        let mut config = common::alac_cookie(12_800, 16)[8..].to_vec();
        config[16..20].copy_from_slice(&maximum.to_be_bytes());
        config[20..24].copy_from_slice(&average.to_be_bytes());
        common::av_movie_with(
            common::lossless_entry(b"alac", common::bx(b"alac", &config)),
            false,
        )
    };
    let first = alac(200, 1000);
    let second = alac(400, 2000);
    let (summary, output) = join(&[&first, &second]).unwrap();
    assert_join(&[&first, &second], &output, &summary);
    let movie = probe_all(&output);
    let config = &movie.tracks[1]
        .description
        .codec_config
        .as_ref()
        .unwrap()
        .data;
    assert_eq!(u32::from_be_bytes(config[16..20].try_into().unwrap()), 400);
    assert_eq!(&config[20..24], &[0; 4]);
}

fn compatible_join(
    inputs: &[&[u8]],
    audio: JoinAudio,
) -> Result<(JoinSummary, Vec<u8>), JoinError> {
    let mut out = Vec::new();
    let summary = join_mp4(
        inputs.iter().map(|input| SliceSource::new(input)).collect(),
        &Limits::default(),
        &Allowlist::default(),
        &JoinOptions {
            video: VideoChoice::First,
            audio,
            placement: Placement::AfterVideo,
            compatibility: Some(JoinCompatibility {
                muxer_encoder: "test".into(),
                aac_adtstoasc: false,
            }),
        },
        &mut out,
    )?;
    let encoder = b"\xa9too\0\0\0\x14data\0\0\0\x01\0\0\0\0test";
    assert!(out.windows(encoder.len()).any(|w| w == encoder));
    Ok((summary, out))
}

fn primed_source(scale: u32, skip: i32) -> Vec<u8> {
    let mut audio = aac_audio(100, vec![(1900, skip)]);
    audio.timescale = scale;
    for sample in &mut audio.samples {
        sample.duration = scale / 48_000 * 1024;
    }
    let mut video = ibbp_video(50, 25);
    video.edits = vec![(1900, 1024)];
    let mut source = movie(&[video, audio]);
    movies::h264_slices(
        &mut source,
        &(0..50).map(|i| i % 25 == 0).collect::<Vec<_>>(),
    );
    with_framing_record(&mut source);
    source
}

fn with_framing_record(source: &mut Vec<u8>) {
    let moov = child(source, b"moov").unwrap();
    let trak = child(moov, b"trak").unwrap();
    let mdia = child(trak, b"mdia").unwrap();
    let minf = child(mdia, b"minf").unwrap();
    let stbl = child(minf, b"stbl").unwrap();
    let stsd = child(stbl, b"stsd").unwrap();
    let entry = children(&stsd[8..])[0].1;
    let avcc = child(&entry[78..], b"avcC").unwrap();
    let at = avcc.as_ptr() as usize - source.as_ptr() as usize;
    assert_eq!(avcc.len(), 7);
    let headers: Vec<_> = [moov, trak, mdia, minf, stbl, stsd, entry, avcc]
        .iter()
        .map(|bytes| bytes.as_ptr() as usize - source.as_ptr() as usize - 8)
        .collect();
    let offsets: Vec<_> = children(moov)
        .into_iter()
        .filter(|(tag, _)| tag == b"trak")
        .flat_map(|(_, trak)| {
            let stbl = child(
                child(child(trak, b"mdia").unwrap(), b"minf").unwrap(),
                b"stbl",
            )
            .unwrap();
            let stco = child(stbl, b"stco").unwrap();
            (8..stco.len())
                .step_by(4)
                .map(|index| stco.as_ptr() as usize - source.as_ptr() as usize + index)
                .collect::<Vec<_>>()
        })
        .collect();
    for offset in offsets {
        let old = u32::from_be_bytes(source[offset..offset + 4].try_into().unwrap());
        if old as usize > at {
            source[offset..offset + 4].copy_from_slice(&(old + 6).to_be_bytes());
        }
    }
    for header in headers {
        let size = u32::from_be_bytes(source[header..header + 4].try_into().unwrap());
        source[header..header + 4].copy_from_slice(&(size + 6).to_be_bytes());
    }
    source.splice(
        at..at + 7,
        [1, 66, 0, 30, 255, 225, 0, 1, 0x67, 1, 0, 1, 0x68],
    );
}

#[test]
fn primed_compatibility_keeps_each_window_and_orders_multi_edit_media() {
    for (scale, skip) in [(48_000, 1024), (48_000, 2112), (96_000, 2048)] {
        let source = primed_source(scale, skip);
        let inputs = [&source[..], &source[..]];
        let (summary, output) = compatible_join(&inputs, JoinAudio::First).unwrap();
        assert_join(&inputs, &output, &summary);
        assert_eq!(summary.video_edits, 2);
        assert_eq!(summary.audio_edits, 2);
        let movie = probe_all(&output);
        let mut physical = Vec::new();
        for track in &movie.tracks {
            for packet in packets(&output, &movie, track.index) {
                physical.push((
                    packet.offset,
                    q(i128::from(packet.dts), u64::from(track.timescale)),
                ));
            }
        }
        physical.sort_by_key(|sample| sample.0);
        for pair in physical.windows(2) {
            assert!(!pair[1].1.checked_lt(pair[0].1).unwrap(), "{pair:?}");
        }
        let (_, video_only) = compatible_join(&inputs, JoinAudio::None).unwrap();
        assert_eq!(probe_all(&video_only).tracks.len(), 1);
    }
}

#[test]
fn unqualified_priming_keeps_compatibility_refusal_and_native_admission() {
    for (scale, skip) in [(48_000, 1), (48_000, 1023), (96_000, 2047)] {
        let source = primed_source(scale, skip);
        for audio in [JoinAudio::First, JoinAudio::None] {
            assert!(matches!(
                compatible_join(&[&source, &source], audio),
                Err(JoinError::Input {
                    input: 0,
                    error: ExtractError::Source(Error::Unsupported {
                        reason: "a concat input with a positive AAC edit offset"
                    }),
                })
            ));
            assert!(join_with(&[&source, &source], audio).is_ok());
        }
    }
    let mut source = primed_source(48_000, 1024);
    let at = source
        .windows(4)
        .position(|bytes| bytes == [5, 2, 0x11, 0x90])
        .unwrap();
    source[at + 2] = 0x09;
    assert!(matches!(
        compatible_join(&[&source, &source], JoinAudio::First),
        Err(JoinError::Input { input: 0, .. })
    ));
    assert!(join(&[&source, &source]).is_ok());
}

fn fragmented_primed_source(first_dts: u32) -> Vec<u8> {
    let mut header = movie(&[
        TrackSpec {
            video: true,
            timescale: 48_000,
            samples: Vec::new(),
            edits: vec![(64, 0)],
            entry: *b"avc1",
        },
        TrackSpec {
            video: false,
            timescale: 48_000,
            samples: Vec::new(),
            edits: vec![(64, 1024)],
            entry: *b"mp4a",
        },
    ]);
    with_framing_record(&mut header);
    let original = child(&header, b"moov").unwrap();
    let mut movie_boxes = vec![common::bx(b"mvhd", child(original, b"mvhd").unwrap())];
    for (kind, trak) in children(original) {
        if kind != *b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia").unwrap();
        let minf = child(mdia, b"minf").unwrap();
        let stsd = child(child(minf, b"stbl").unwrap(), b"stsd").unwrap();
        let stbl = common::bx(
            b"stbl",
            &common::cat(&[
                common::bx(b"stsd", stsd),
                common::full(b"stts", 0, 0, &common::u32s(&[0])),
                common::full(b"stsc", 0, 0, &common::u32s(&[0])),
                common::full(b"stsz", 0, 0, &common::u32s(&[0, 0])),
                common::full(b"stco", 0, 0, &common::u32s(&[0])),
            ]),
        );
        let minf = common::bx(
            b"minf",
            &common::cat(&[common::bx(b"dinf", child(minf, b"dinf").unwrap()), stbl]),
        );
        let mdia = common::bx(
            b"mdia",
            &common::cat(&[
                common::bx(b"mdhd", child(mdia, b"mdhd").unwrap()),
                common::bx(b"hdlr", child(mdia, b"hdlr").unwrap()),
                minf,
            ]),
        );
        movie_boxes.push(common::bx(
            b"trak",
            &common::cat(&[
                common::bx(b"tkhd", child(trak, b"tkhd").unwrap()),
                common::bx(b"edts", child(trak, b"edts").unwrap()),
                mdia,
            ]),
        ));
    }
    movie_boxes.push(common::bx(
        b"mvex",
        &common::cat(&[
            common::full(b"trex", 0, 0, &common::u32s(&[1, 1, 1024, 40, 0])),
            common::full(b"trex", 0, 0, &common::u32s(&[2, 1, 1024, 20, 0])),
        ]),
    ));
    let moov = common::bx(b"moov", &common::cat(&movie_boxes));
    let fragment = |offset| {
        common::bx(
            b"moof",
            &common::cat(&[
                common::full(b"mfhd", 0, 0, &common::u32s(&[1])),
                common::bx(
                    b"traf",
                    &common::cat(&[
                        common::full(b"tfhd", 0, 0x020000, &common::u32s(&[1])),
                        common::full(b"tfdt", 0, 0, &common::u32s(&[0])),
                        common::full(b"trun", 0, 1, &common::u32s(&[4, offset])),
                    ]),
                ),
                common::bx(
                    b"traf",
                    &common::cat(&[
                        common::full(b"tfhd", 0, 0x020000, &common::u32s(&[2])),
                        common::full(b"tfdt", 0, 0, &common::u32s(&[first_dts])),
                        common::full(b"trun", 0, 1, &common::u32s(&[4, offset + 160])),
                    ]),
                ),
            ]),
        )
    };
    let moof = fragment(fragment(0).len() as u32 + 8);
    let mut media = Vec::new();
    for _ in 0..4 {
        media.extend_from_slice(&[0, 0, 0, 36, 0x65, 0x88]);
        media.extend_from_slice(&[0xab; 34]);
    }
    media.extend_from_slice(&[0xab; 80]);
    common::cat(&[
        common::bx(b"ftyp", child(&header, b"ftyp").unwrap()),
        moov,
        moof,
        common::bx(b"mdat", &media),
    ])
}

#[test]
fn priming_admission_cannot_assume_a_fragment_starts_at_zero() {
    let mut peer = movie(&[
        TrackSpec {
            video: true,
            timescale: 48_000,
            samples: vec![
                S {
                    size: 40,
                    duration: 1024,
                    offset: 0,
                    sync: true
                };
                4
            ],
            edits: vec![(64, 0)],
            entry: *b"avc1",
        },
        aac_audio(4, vec![(64, 1024)]),
    ]);
    movies::h264_slices(&mut peer, &[true; 4]);
    with_framing_record(&mut peer);
    let (_, admitted) = compatible_join(&[&peer, &peer], JoinAudio::First).unwrap();
    let declared = common::bx(
        b"mvex",
        &common::full(b"trex", 0, 0, &common::u32s(&[1, 1, 1024, 40, 0])),
    );
    let marked = common::cat(&[
        common::bx(b"ftyp", child(&peer, b"ftyp").unwrap()),
        common::bx(b"free", child(&peer, b"moov").unwrap()),
        common::bx(b"mdat", child(&peer, b"mdat").unwrap()),
        common::bx(
            b"moov",
            &common::cat(&[child(&peer, b"moov").unwrap().to_vec(), declared]),
        ),
    ]);
    assert!(!probe_all(&marked).has_fragments());
    let (_, still_admitted) = compatible_join(&[&marked, &marked], JoinAudio::First).unwrap();
    assert_eq!(admitted, still_admitted);
    for first_dts in [0, 1, 1024, 2048] {
        let source = fragmented_primed_source(first_dts);
        let parsed = probe_all(&source);
        assert!(parsed.has_fragments());
        assert_eq!(packets(&source, &parsed, 1)[0].dts, i64::from(first_dts));
        for (inputs, offending) in [
            ([&source[..], &source[..]], 0),
            ([&peer[..], &source[..]], 1),
        ] {
            for audio in [JoinAudio::First, JoinAudio::None] {
                assert!(join_with(&inputs, audio).is_ok());
                let mut output = Vec::new();
                let result = join_mp4(
                    inputs.iter().map(|input| SliceSource::new(input)).collect(),
                    &Limits::default(),
                    &Allowlist::default(),
                    &JoinOptions {
                        video: VideoChoice::First,
                        audio,
                        placement: Placement::AfterVideo,
                        compatibility: Some(JoinCompatibility {
                            muxer_encoder: "test".into(),
                            aac_adtstoasc: false,
                        }),
                    },
                    &mut output,
                );
                assert!(
                    matches!(result, Err(JoinError::Input {
                    input,
                    error: ExtractError::Source(Error::Unsupported {
                        reason: "a concat input with a positive AAC edit offset"
                    }),
                }) if input == offending),
                    "{first_dts}/{audio:?}: {result:?}"
                );
                assert!(output.is_empty());
            }
        }
    }
}

fn flac_clock_source(rate: u32, delta: u32) -> Vec<u8> {
    let mut source = common::av_movie_with(
        common::lossless_entry(b"fLaC", common::dfla(rate, 16)),
        false,
    );
    let mut fields = Vec::new();
    for (tag, trak) in children(child(&source, b"moov").unwrap()) {
        if tag != *b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia").unwrap();
        let mdhd = child(mdia, b"mdhd").unwrap();
        let stts = child(
            child(child(mdia, b"minf").unwrap(), b"stbl").unwrap(),
            b"stts",
        )
        .unwrap();
        fields.push((
            mdhd.as_ptr() as usize - source.as_ptr() as usize + 16,
            stts.as_ptr() as usize - source.as_ptr() as usize + 12,
        ));
    }
    for (duration, sample_delta) in fields {
        source[duration..duration + 4].copy_from_slice(&delta.saturating_mul(4).to_be_bytes());
        source[sample_delta..sample_delta + 4].copy_from_slice(&delta.to_be_bytes());
    }
    with_framing_record(&mut source);
    source
}

fn flac_statistics(output: &[u8]) -> (u64, Vec<u8>) {
    let movie = probe_all(output);
    let config = movie.tracks[1]
        .description
        .codec_config
        .as_ref()
        .unwrap()
        .data
        .clone();
    assert_eq!(&config[26..42], &[0; 16]);
    (
        u64::from_be_bytes(config[18..26].try_into().unwrap()) & ((1 << 36) - 1),
        config,
    )
}

#[test]
fn native_flac_unproved_clocks_keep_packets_and_unknown_totals() {
    for rate in [6400, 48_000, 48_001] {
        let source = flac_clock_source(rate, 512);
        let (summary, output) = join(&[&source, &source]).unwrap();
        assert_join(&[&source, &source], &output, &summary);
        let (total, config) = flac_statistics(&output);
        assert_eq!(
            total, 0,
            "configured rate {rate} differs from media clock12800"
        );
        assert_eq!(&config[8..12], &[16, 0, 16, 0]);
        assert_eq!(&config[12..18], &[0, 0, 0, 0, 0, 100]);
    }
    let source = flac_clock_source(48_001, 512);
    assert!(matches!(
        compatible_join(&[&source, &source], JoinAudio::First),
        Err(JoinError::Output(Error::Unsupported {
            reason: "a FLAC block outside its sample clock"
        }))
    ));
    let source = flac_clock_source(12_800, 512);
    let (_, native) = join(&[&source, &source]).unwrap();
    let (_, compatible) = compatible_join(&[&source, &source], JoinAudio::First).unwrap();
    assert_eq!(flac_statistics(&native), flac_statistics(&compatible));
    let (total, config) = flac_statistics(&native);
    assert_eq!(total, 4096);
    assert_eq!(&config[8..12], &[2, 0, 16, 0]);
}

#[test]
fn native_flac_unrepresentable_statistics_do_not_remove_packet_copy() {
    for (delta, count, reason) in [
        (
            8,
            2,
            "an internal FLAC block smaller than STREAMINFO permits",
        ),
        (
            u32::MAX,
            5,
            "a FLAC total outside STREAMINFO's sample count",
        ),
    ] {
        let source = flac_clock_source(12_800, delta);
        let inputs = vec![source.as_slice(); count];
        let (summary, output) = join(&inputs).unwrap();
        assert_join(&inputs, &output, &summary);
        let (total, config) = flac_statistics(&output);
        assert_eq!(total, if delta == 8 { 64 } else { 0 });
        assert_eq!(&config[8..12], &[16, 0, 16, 0]);
        assert!(matches!(
            compatible_join(&inputs, JoinAudio::First),
            Err(JoinError::Output(Error::Unsupported { reason: actual })) if actual == reason
        ));
    }
}

#[test]
fn lossless_join_refuses_different_rate_or_precision_before_output() {
    for (rate, bits) in [(24_000, 16), (12_800, 24)] {
        let first = common::av_movie_with(
            common::lossless_entry(b"fLaC", common::dfla(12_800, 16)),
            false,
        );
        let second = common::av_movie_with(
            common::lossless_entry(b"fLaC", common::dfla(rate, bits)),
            false,
        );
        assert!(matches!(
            join(&[&first, &second]),
            Err(JoinError::Mismatch { .. })
        ));
    }
}

#[test]
fn frames_composed_past_the_declared_media_are_kept() {
    // A second of video whose last P frame is composed a frame later,
    // leaving a hole before it: its frames end 1.04 s after the edit's
    // start, while the media header declares the sum of the decode
    // durations (1 s). The edit (1.04 s) shows every frame, so the input
    // ends where its last frame does; an edit that holds the last frame a
    // frame longer (1.08 s) ends it there.
    for (edit, end) in [(1040, q(26, 25)), (1080, q(27, 25))] {
        let mut video = ibbp_video(25, 25);
        video.samples[22].offset += 512;
        video.edits = vec![(edit, 1024)];
        let source = movie(&[video]);
        let inputs: Vec<&[u8]> = vec![&source, &source];
        let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
        assert_join(&inputs, &out, &summary);
        assert_eq!(summary.inputs[0].video_end, end, "{edit}");
        assert_eq!(summary.inputs[1].offset, end, "{edit}");
    }
}

#[test]
fn the_work_limit_is_checked_before_writing() {
    // Each listing visits an input's samples once: a limit that the first
    // two listings fit in but not the copy is refused before any byte.
    let source = av_movie();
    let inputs: Vec<&[u8]> = vec![&source, &source];
    let (_, out) = join(&inputs).unwrap();
    assert!(!out.is_empty());
    for work in [100, 400, 686, 875] {
        let limits = Limits {
            max_sample_work: work,
            ..Limits::default()
        };
        let mut out = Vec::new();
        let result = join_mp4(
            inputs.iter().map(|i| SliceSource::new(i)).collect(),
            &limits,
            &Allowlist::default(),
            &JoinOptions {
                video: VideoChoice::First,
                audio: JoinAudio::First,
                placement: Placement::AfterVideo,
                compatibility: None,
            },
            &mut out,
        );
        assert!(
            matches!(
                result,
                Err(JoinError::Input {
                    error: ExtractError::Source(Error::LimitExceeded { .. }),
                    ..
                })
            ),
            "{work}: {result:?}"
        );
        assert!(out.is_empty(), "{work}: {} bytes written", out.len());
    }
}

/// `av_movie`'s 100 frames and audio, its video with `edits`, and its
/// audio presented for as long as the video.
fn spliced(edits: Vec<(u32, i32)>) -> Vec<u8> {
    let shown = edits.iter().filter(|e| e.1 >= 0).map(|e| e.0).sum();
    let mut video = ibbp_video(100, 25);
    video.edits = edits;
    movie(&[video, aac_audio(190, vec![(shown, 2112)])])
}

#[test]
fn inputs_with_several_edits_keep_them() {
    // Seconds 0 to 1 of the media, then 2 to 4: the second GOP is cut out.
    let several = spliced(vec![(1000, 1024), (2000, 1024 + 25_600)]);
    let single = av_movie();
    for inputs in [
        vec![&several[..], &single[..]],
        vec![&single[..], &several[..]],
        vec![&several[..], &several[..]],
    ] {
        let (summary, out) = join(&inputs).unwrap();
        assert_join(&inputs, &out, &summary);
        // Each input presents its three or four seconds.
        let expected = inputs
            .iter()
            .map(|i| if *i == &several[..] { 3 } else { 4 })
            .sum::<i128>();
        assert_eq!(summary.duration, q(expected, 1));
        // The two windows of each spliced input and the single input's one
        // edit, where each input's media and presentation follow the
        // previous one's, merged.
        let windows = inputs.iter().filter(|i| **i == &several[..]).count();
        assert_eq!(
            summary.video_edits,
            2 * windows + (inputs.len() - windows) - 1
        );
    }
}

#[test]
fn an_empty_edit_inside_an_input_is_kept() {
    // Half a second of nothing between the two windows.
    let gap = spliced(vec![(1000, 1024), (500, -1), (2000, 1024 + 25_600)]);
    let inputs: Vec<&[u8]> = vec![&gap, &gap];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    assert_eq!(summary.duration, q(7, 1));
    let empty: Vec<_> = edit_lists(&out)[0]
        .2
        .iter()
        .filter(|e| e.1 == -1)
        .copied()
        .collect();
    assert_eq!(empty.len(), 2, "{empty:?}");
}

#[test]
fn audio_with_several_edits_keeps_its_windows() {
    // Audio: its first second after priming, then a skip of one second.
    let skipping = movie(&[
        ibbp_video(100, 25),
        aac_audio(190, vec![(1000, 2112), (2000, 2112 + 96_000)]),
    ]);
    let single = av_movie();
    for inputs in [
        vec![&skipping[..], &single[..]],
        vec![&single[..], &skipping[..]],
    ] {
        let (summary, out) = join(&inputs).unwrap();
        assert_join(&inputs, &out, &summary);
        assert!(summary.audio_edits >= 3, "{}", summary.audio_edits);
    }
}

#[test]
fn audio_shown_twice_from_one_frame_keeps_both_passages() {
    // Two 1 ms passages of the first AAC frame, one second apart: the
    // frame is presented by both edits.
    let twice = movie(&[
        ibbp_video(100, 25),
        aac_audio(190, vec![(1, 0), (1000, -1), (1, 96)]),
    ]);
    let inputs = vec![&twice[..], &twice[..]];
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    let audio = &edit_lists(&out)[1].2;
    assert_eq!(audio.iter().filter(|e| e.1 != -1).count(), 4, "{audio:?}");
}

#[test]
fn segments_across_an_empty_edit_join_back() {
    // The cut at 1 s falls where the gap starts: the first segment ends
    // with frames no edit presents, the second starts with the gap.
    let source = spliced(vec![(1000, 1024), (500, -1), (2000, 1024 + 25_600)]);
    let segments = split(&source, q(1, 1));
    let inputs: Vec<&[u8]> = segments.iter().map(Vec::as_slice).collect();
    let (summary, out) = join(&inputs).unwrap();
    assert_join(&inputs, &out, &summary);
    // The gap stays an empty edit rather than the first segment's hidden
    // frames; the second segment starts at its audio, which starts after
    // the cut by less than an AAC frame (docs/design/join.md, Offsets).
    let edits = &edit_lists(&out)[0].2;
    assert_eq!(edits.iter().filter(|e| e.1 == -1).count(), 1, "{edits:?}");
    let lead = sum(q(7, 2), q(-summary.duration.num, summary.duration.den));
    assert!(!lead.checked_lt(q(0, 1)).unwrap() && lead.checked_lt(q(1024, 48_000)).unwrap());
    let (src, joined) = (probe_all(&source), probe_all(&out));
    let (pa, pb) = (packets(&source, &src, 0), packets(&out, &joined, 0));
    assert_eq!(pa.len(), pb.len());
    for (x, y) in pa.iter().zip(&pb) {
        assert_eq!(
            (x.size, x.dts, x.cts, x.keyframe, x.presented),
            (y.size, y.dts, y.cts, y.keyframe, y.presented),
            "sample {}",
            x.sample
        );
        if !x.presented {
            continue;
        }
        let pts = x.pts.unwrap();
        let expected = if pts.checked_lt(q(12_800, 1)).unwrap() {
            pts
        } else {
            sum(pts, q(-lead.num * 12_800, lead.den))
        };
        assert_eq!(y.pts, Some(expected), "sample {}", x.sample);
    }
}

#[test]
fn unsigned_composition_offsets_are_not_moved_past() {
    // Offsets that are negative for B frames, stored in a version 0 table:
    // ISO/IEC 14496-12 reads them as unsigned, composing those frames some
    // 2^32 ticks after their decode, past every edit (KD-C-CTTS-UNSIGNED).
    let mut video = ibbp_video(50, 25);
    for sample in &mut video.samples {
        sample.offset -= 1024;
    }
    video.edits = vec![(2000, 0)];
    let source = patch(&movie(&[video]), b"ctts\x01", b"ctts\x00");
    let parsed = probe_all(&source);
    assert!(
        packets(&source, &parsed, 0)
            .iter()
            .any(|p| p.cts - p.dts >= 1 << 31)
    );
    let inputs: Vec<&[u8]> = vec![&source, &source];
    let (summary, out) = join_with(&inputs, JoinAudio::None).unwrap();
    assert_join(&inputs, &out, &summary);
    // Without leaving those frames out, the first input's last decode
    // duration would grow by some 2^32 ticks.
    assert!(
        summary.inputs.iter().all(|i| i.extended == 0),
        "{summary:?}"
    );
    assert_eq!(summary.video_edits, 1);
}

/// `data` with the first `from` replaced by `to`.
fn patch(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = data
        .windows(from.len())
        .position(|w| w == from)
        .expect("pattern");
    let mut out = data.to_vec();
    out[at..at + to.len()].copy_from_slice(to);
    out
}

#[test]
fn incompatible_inputs_are_refused_with_the_difference() {
    let source = av_movie();
    let mismatch = |other: Vec<u8>| -> Mismatch {
        let inputs: Vec<&[u8]> = vec![&source, &source, &other];
        match join(&inputs) {
            Err(JoinError::Mismatch { input: 2, mismatch }) => mismatch,
            other => panic!("{:?}", other.map(|r| r.0)),
        }
    };
    // avcC with level 31 instead of 30.
    let config = patch(&source, b"avcC\x01\x64\x00\x1e", b"avcC\x01\x64\x00\x1f");
    assert_eq!(
        mismatch(config),
        Mismatch::Configuration {
            track: JoinTrack::Video,
            kind: FourCc(*b"avcC")
        }
    );
    // A coded width of 640 instead of 320.
    let size = patch(
        &source,
        &[0x01, 0x40, 0x00, 0xf0],
        &[0x02, 0x80, 0x00, 0xf0],
    );
    assert_eq!(
        mismatch(size),
        Mismatch::CodedSize {
            first: (320, 240),
            this: (640, 240)
        }
    );
    // Another video timescale.
    let mut video = ibbp_video(100, 25);
    video.timescale = 25_600;
    for s in &mut video.samples {
        s.duration *= 2;
        s.offset *= 2;
    }
    video.edits = vec![(4000, 2048)];
    let timescale = movie(&[video, aac_audio(190, vec![(4000, 2112)])]);
    assert_eq!(
        mismatch(timescale),
        Mismatch::Timescale {
            track: JoinTrack::Video,
            first: 12_800,
            this: 25_600
        }
    );
    // Audio at 44.1 kHz.
    let rate = movie(&[
        ibbp_video(100, 25),
        TrackSpec {
            timescale: 44_100,
            ..aac_audio(170, vec![])
        },
    ]);
    assert_eq!(
        mismatch(rate),
        Mismatch::SampleRate {
            first: 48_000,
            this: 44_100
        }
    );
    // A rotation.
    let rotated = patch(
        &source,
        &[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
        &[
            0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0,
        ],
    );
    assert_eq!(mismatch(rotated), Mismatch::Matrix);
    // Messages name the input and the difference.
    let error = JoinError::Mismatch {
        input: 2,
        mismatch: Mismatch::Timescale {
            track: JoinTrack::Video,
            first: 12_800,
            this: 25_600,
        },
    };
    assert_eq!(
        error.to_string(),
        "input 2 cannot be joined to the first: its video timescale is 25600, the first input's is 12800"
    );
}

#[test]
fn inputs_that_cannot_be_joined_on_their_own() {
    let source = av_movie();
    // A second input whose video does not start with a sync sample.
    let mut video = ibbp_video(50, 25);
    video.samples[0].sync = false;
    let unsynced = movie(&[video, aac_audio(100, vec![(2000, 2112)])]);
    match join(&[&source, &unsynced]) {
        Err(JoinError::Input {
            input: 1,
            error: ExtractError::Source(Error::Unsupported { reason }),
        }) => assert!(reason.contains("sync sample"), "{reason}"),
        other => panic!("{:?}", other.map(|r| r.0)),
    }
    // As the first input it is joined: nothing comes before it.
    assert!(join(&[&unsynced, &source]).is_ok());
    // A second input that starts at an open-GOP sync sample: frames
    // decoded after it are presented before it.
    let s = |offset, sync| S {
        size: 30,
        duration: 512,
        offset,
        sync,
    };
    let open = movie(&[TrackSpec {
        video: true,
        timescale: 12_800,
        edits: vec![(200, 1536)],
        samples: vec![
            s(1536, true),
            s(512, false),
            s(512, false),
            s(2048, false),
            s(512, false),
        ],
        entry: *b"avc1",
    }]);
    let video_only = movie(&[ibbp_video(50, 25)]);
    match join_with(&[&video_only, &open], JoinAudio::None) {
        Err(JoinError::Input {
            input: 1,
            error: ExtractError::Source(Error::Unsupported { reason }),
        }) => assert!(reason.contains("open-GOP"), "{reason}"),
        other => panic!("{:?}", other.map(|r| r.0)),
    }
    assert!(join_with(&[&open, &video_only], JoinAudio::None).is_ok());
    // Not a movie.
    assert!(matches!(
        join(&[&source, b"not a movie"]),
        Err(JoinError::Input { input: 1, .. })
    ));
    assert!(matches!(
        join_mp4(
            Vec::<SliceSource<'_>>::new(),
            &Limits::default(),
            &Allowlist::default(),
            &JoinOptions {
                video: VideoChoice::First,
                audio: JoinAudio::First,
                placement: Placement::AfterVideo,
                compatibility: None,
            },
            Vec::new()
        ),
        Err(JoinError::NoInputs)
    ));
    let _ = Codec::H264;
    let _ = S {
        size: 0,
        duration: 0,
        offset: 0,
        sync: true,
    };
}

/// [`JoinAudio::Stream`] joins the audio stream it names, or fails when
/// the allowlist leaves that stream out, where [`JoinAudio::First`]
/// takes the first audio stream the allowlist keeps (none for AMR).
#[test]
fn a_named_audio_stream_is_joined_or_refused() {
    let source = av_movie();
    let (summary, _) = join_with(&[&source, &source], JoinAudio::Stream(1)).unwrap();
    for input in &summary.inputs {
        assert_eq!(input.audio.as_ref().map(|a| a.stream_index), Some(1));
    }
    let amr = common::av_movie(b"samr");
    match join_with(&[&amr, &amr], JoinAudio::Stream(1)) {
        Err(JoinError::Input {
            input: 0,
            error: ExtractError::Source(Error::CodecNotAllowed { fourcc, .. }),
        }) => assert_eq!(fourcc, FourCc(*b"samr")),
        other => panic!("{:?}", other.map(|r| r.0)),
    }
    let (summary, _) = join_with(&[&amr, &amr], JoinAudio::First).unwrap();
    assert!(summary.inputs.iter().all(|input| input.audio.is_none()));
}

/// The video stream a caller names is joined, or the join fails: never
/// another video stream in its place. By default the first video stream
/// the allowlist keeps is joined.
#[test]
fn a_named_video_stream_is_joined_or_refused() {
    let source = movies::movie(&[
        movies::TrackSpec {
            entry: *b"mp4v",
            ..movies::ibbp_video(100, 25)
        },
        movies::ibbp_video(100, 25),
        movies::aac_audio(190, vec![(4000, 2112)]),
    ]);
    let video = |choice| {
        join_choosing(&[&source, &source], choice, JoinAudio::None).map(|(summary, _)| {
            summary
                .inputs
                .iter()
                .map(|input| input.video.stream_index)
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(video(VideoChoice::Stream(1)).unwrap(), [1, 1]);
    assert_eq!(video(VideoChoice::First).unwrap(), [1, 1]);
    match video(VideoChoice::Stream(0)) {
        Err(JoinError::Input {
            input: 0,
            error: ExtractError::Source(Error::CodecNotAllowed { fourcc, .. }),
        }) => assert_eq!(fourcc, FourCc(*b"mp4v")),
        other => panic!("{other:?}"),
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_rational(r: Rational) -> String {
    format!("{{\"num\": {}, \"den\": {}}}", r.num, r.den)
}

/// Writes the inputs and output of a join for `scripts/join_check.py`.
fn record(
    out_dir: &std::path::Path,
    name: &str,
    source: Option<(&std::path::Path, Rational)>,
    inputs: &[&[u8]],
    output: &[u8],
    summary: &JoinSummary,
    manifest: &mut Vec<String>,
) {
    // Picture sizes that change inside the track (docs/design/
    // frame-sizes.md): the decoder reinitializes mid-stream, which the
    // oracles' size and frame comparisons do not model, as for the clip and
    // split fixtures. The round trip still covers them.
    if ["size_inband_sps.mp4", "size_vp9_resize.mp4"]
        .iter()
        .any(|fixture| name.contains(fixture))
    {
        return;
    }
    let mut entries = Vec::new();
    for (n, (input, joined)) in inputs.iter().zip(&summary.inputs).enumerate() {
        let path = out_dir.join(format!("{name}.in{n}.mp4"));
        std::fs::write(&path, input).unwrap();
        entries.push(format!(
            "{{\"path\": {}, \"offset\": {}, \"audio_offset\": {}, \"video_start\": {}, \"video_end\": {}, \"extended\": {}, \"video_stream\": {}, \"audio_stream\": {}}}",
            json_string(&path.display().to_string()),
            json_rational(joined.offset),
            json_rational(joined.audio_offset),
            json_rational(joined.video_start),
            json_rational(joined.video_end),
            joined.extended,
            joined.video.stream_index,
            joined.audio.map_or("null".to_string(), |a| a.stream_index.to_string()),
        ));
    }
    let path = out_dir.join(format!("{name}.joined.mp4"));
    std::fs::write(&path, output).unwrap();
    manifest.push(format!(
        "{{\"label\": {}, \"source\": {}, \"source_offset\": {}, \"output\": {}, \"duration\": {}, \"video_edits\": {}, \"audio_edits\": {}, \"inputs\": [{}]}}",
        json_string(name),
        source.map_or("null".to_string(), |s| json_string(&s.0.display().to_string())),
        source.map_or("null".to_string(), |s| json_rational(s.1)),
        json_string(&path.display().to_string()),
        json_rational(summary.duration),
        summary.video_edits,
        summary.audio_edits,
        entries.join(", ")
    ));
}

/// Every MP4 and MOV fixture with a video track the writer accepts: its
/// segments every second joined back, two of its clips joined (one that
/// ends inside a group of pictures, then one that starts after a gap), and
/// every pair of such fixtures joined, which must either succeed or fail
/// with a mismatch. With `COREAV_JOIN_OUT` the inputs, outputs and a
/// manifest are written for `scripts/join_check.py`.
#[test]
#[ignore = "needs COREAV_FIXTURES"]
fn fixtures_round_trip() {
    use std::path::Path;
    let dir = std::env::var("COREAV_FIXTURES").expect("COREAV_FIXTURES");
    let out_dir = std::env::var("COREAV_JOIN_OUT").ok();
    if let Some(out_dir) = &out_dir {
        std::fs::create_dir_all(out_dir).unwrap();
    }
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("mp4" | "mov")))
        .collect();
    entries.sort();
    let mut manifest = Vec::new();
    let mut usable = Vec::new();
    for path in &entries {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let source = std::fs::read(path).unwrap();
        // Only sources the clip writer accepts.
        let mut probe_out = Vec::new();
        if clip_mp4(
            SliceSource::new(&source),
            &Limits::default(),
            &Allowlist::default(),
            &ClipOptions {
                video: VideoChoice::First,
                audio: AudioChoice::First,
                start: q(0, 1),
                end: None,
            },
            &mut probe_out,
        )
        .is_err()
        {
            continue;
        }
        let (start, segments) = match try_split_from(&source, q(1, 1)) {
            Ok(split) => split,
            Err(ExtractError::Source(Error::Unsupported { reason })) => {
                eprintln!("{name}: refused: {reason}");
                continue;
            }
            Err(e) => panic!("{name} split: {e}"),
        };
        let inputs: Vec<&[u8]> = segments.iter().map(Vec::as_slice).collect();
        let (summary, out) = join(&inputs).unwrap_or_else(|e| panic!("{name} segments: {e}"));
        assert_join(&inputs, &out, &summary);
        eprintln!(
            "{name} segments: {} inputs, {} video and {} audio edits",
            inputs.len(),
            summary.video_edits,
            summary.audio_edits
        );
        if let Some(out_dir) = &out_dir {
            record(
                Path::new(out_dir),
                &format!("{name}.segments"),
                Some((path, start)),
                &inputs,
                &out,
                &summary,
                &mut manifest,
            );
        }
        let clips = clip(&source, q(0, 1), Some(q(7, 10)))
            .and_then(|a| Ok((a, clip(&source, q(11, 10), None)?)));
        let (a, b) = match clips {
            Ok(clips) => clips,
            // A fixture shorter than the second clip's start, say.
            Err(e) => {
                eprintln!("{name} clips: {e}");
                usable.push((name, source));
                continue;
            }
        };
        let inputs: Vec<&[u8]> = vec![&a, &b];
        match join(&inputs) {
            Ok((summary, out)) => {
                assert_join(&inputs, &out, &summary);
                eprintln!(
                    "{name} clips: {} video and {} audio edits, extended {:?}",
                    summary.video_edits,
                    summary.audio_edits,
                    summary
                        .inputs
                        .iter()
                        .map(|i| i.extended)
                        .collect::<Vec<_>>()
                );
                if let Some(out_dir) = &out_dir {
                    record(
                        Path::new(out_dir),
                        &format!("{name}.clips"),
                        None,
                        &inputs,
                        &out,
                        &summary,
                        &mut manifest,
                    );
                }
            }
            // A clip whose video does not start with a sync sample cannot
            // follow another.
            Err(e) => eprintln!("{name} clips: {e}"),
        }
        usable.push((name, source));
    }
    assert!(usable.len() >= 10, "{} fixtures", usable.len());
    let mut joined_pairs = 0;
    for (an, a) in &usable {
        for (bn, b) in &usable {
            if an >= bn {
                continue;
            }
            match join(&[a, b]) {
                Ok((summary, out)) => {
                    assert_join(&[a, b], &out, &summary);
                    joined_pairs += 1;
                    if let Some(out_dir) = &out_dir {
                        record(
                            Path::new(out_dir),
                            &format!("{an}+{bn}"),
                            None,
                            &[a, b],
                            &out,
                            &summary,
                            &mut manifest,
                        );
                    }
                }
                Err(JoinError::Mismatch { input: 1, mismatch }) => {
                    eprintln!("{an} + {bn}: {mismatch}");
                }
                Err(e) => panic!("{an} + {bn}: {e}"),
            }
        }
    }
    eprintln!("{joined_pairs} pairs of fixtures joined");
    if let Some(out_dir) = &out_dir {
        std::fs::write(
            Path::new(out_dir).join("manifest.json"),
            format!("[\n{}\n]\n", manifest.join(",\n")),
        )
        .unwrap();
    }
}
