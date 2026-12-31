//! Source edit windows, replacement boundaries and payload ownership.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;
#[path = "../../coreav-mkv/tests/common/mod.rs"]
mod mkv;
mod movies;
use coreav_isobmff::{Limits, Rational, SliceSource};
use coreav_isobmff_write::mkv_output::{
    OutputOptions, SourceChapter, SourceMetadata, SourceStream, Tags, copied_audio, packets_fit,
    write_output,
};
use coreav_isobmff_write::{
    AudioReplacement, AudioSample, Replacement, ReplacementSample, Replacements,
};
use coreav_mkv::write::Flags;
use coreav_mkv::{Allowlist, DocType};

fn options() -> OutputOptions<'static> {
    OutputOptions {
        matroska_source: false,
        doc_type: DocType::Matroska,
        streams: None,
        metadata: None,
        encoders: &[],
        origin: Rational::from_int(0),
        unknown_shape: false,
        frame_rate: None,
    }
}
fn copy(input: &[u8]) -> Result<Vec<u8>, coreav_mkv::Error> {
    copy_with(input, &options())
}
fn copy_with(input: &[u8], options: &OutputOptions<'_>) -> Result<Vec<u8>, coreav_mkv::Error> {
    let mut out = Vec::new();
    write_output(
        SliceSource::new(input),
        options,
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        &mut out,
    )?;
    Ok(out)
}
/// A copy of `input` with these tags of the file and of its only track.
fn copied_tags(
    input: &[u8],
    matroska_source: bool,
    file: &[(&str, &str)],
    track: &[(&str, &str)],
) -> coreav_mkv::Segment {
    copied_times(1, input, matroska_source, file, track)
}
/// [`copied_tags`] with the track selected `count` times, as a reader sees it
/// that has 16 MiB for long tags.
fn copied_times(
    count: usize,
    input: &[u8],
    matroska_source: bool,
    file: &[(&str, &str)],
    track: &[(&str, &str)],
) -> coreav_mkv::Segment {
    let metadata = SourceMetadata {
        replaced_texts: Default::default(),
        tags: owned(file),
        streams: vec![SourceStream {
            tags: owned(track),
            ..SourceStream::default()
        }],
        chapters: Vec::new(),
    };
    copied(input, matroska_source, &vec![0; count], metadata).0
}
fn owned(tags: &[(&str, &str)]) -> Tags {
    let tags = tags.iter();
    tags.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}
/// A copy of these streams, and how much of `metadata` it leaves out.
fn copied(
    input: &[u8],
    matroska_source: bool,
    streams: &[usize],
    metadata: SourceMetadata,
) -> (coreav_mkv::Segment, usize) {
    copied_into(DocType::Matroska, input, matroska_source, streams, metadata)
}
fn copied_into(
    doc_type: DocType,
    input: &[u8],
    matroska_source: bool,
    streams: &[usize],
    metadata: SourceMetadata,
) -> (coreav_mkv::Segment, usize) {
    let options = OutputOptions {
        matroska_source,
        doc_type,
        streams: Some(streams.to_vec()),
        metadata: Some(&metadata),
        ..options()
    };
    let mut out = Vec::new();
    let summary = write_output(
        SliceSource::new(input),
        &options,
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        &mut out,
    )
    .unwrap();
    let limits = coreav_mkv::Limits {
        max_large_tag_bytes: 16 << 20,
        ..coreav_mkv::Limits::default()
    };
    let source = SliceSource::new(&out);
    let segment = coreav_mkv::probe_with_metadata(source, &limits, &Allowlist::any()).unwrap();
    (segment, summary.left_out)
}
fn tag_texts(segment: &coreav_mkv::Segment) -> Vec<(&str, &str)> {
    let simple = segment.tags.iter().flat_map(|tag| &tag.simple_tags);
    simple
        .map(|tag| (tag.name.as_str(), tag.string.as_deref().unwrap()))
        .collect()
}
fn probe(bytes: &[u8]) -> coreav_mkv::Segment {
    coreav_mkv::probe(
        SliceSource::new(bytes),
        &coreav_mkv::Limits::default(),
        &Allowlist::any(),
    )
    .unwrap()
}

#[test]
fn copied_container_colour_and_scan_do_not_leak_into_replacement_headers() {
    use coreav_isobmff::Color;
    let avcc = [1, 100, 0, 30, 255, 224, 0];
    let input = mkv::file(
        "matroska",
        &[
            mkv::info(None),
            mkv::el(
                mkv::TRACKS,
                &mkv::el(
                    mkv::TRACK_ENTRY,
                    &mkv::cat(&[
                        mkv::uint(0xd7, 1),
                        mkv::uint(0x73c5, 1),
                        mkv::uint(0x83, 1),
                        mkv::string(0x86, "V_MPEG4/ISO/AVC"),
                        mkv::el(0x63a2, &avcc),
                        mkv::uint(0x23e383, 40_000_000),
                        mkv::el(
                            0xe0,
                            &mkv::cat(&[
                                mkv::uint(0xb0, 320),
                                mkv::uint(0xba, 240),
                                mkv::uint(0x9a, 2),
                                mkv::el(
                                    0x55b0,
                                    &mkv::cat(&[
                                        mkv::uint(0x55b1, 1),
                                        mkv::uint(0x55b9, 2),
                                        mkv::uint(0x55ba, 16),
                                        mkv::uint(0x55bb, 9),
                                    ]),
                                ),
                            ]),
                        ),
                    ]),
                ),
            ),
            mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[7])]),
        ],
    );
    let source_colour = Color {
        primaries: Some(9),
        transfer: Some(16),
        matrix: Some(1),
        full_range: Some(true),
    };
    assert_eq!(probe(&input).tracks[0].colour, source_colour);
    for (replaced, declared) in [
        (false, None),
        (true, None),
        (
            true,
            Some(coreav_isobmff_write::mux::Nclx {
                primaries: 2,
                transfer: 2,
                matrix: 2,
                full_range: false,
            }),
        ),
    ] {
        let entry =
            coreav_isobmff_write::mux::avc1_sample_entry(320, 240, &avcc, None, declared).unwrap();
        let samples = [ReplacementSample {
            size: 1,
            sync: true,
            decode_time: 0,
            presentation_time: 0,
        }];
        let mut output = Vec::new();
        write_output(
            SliceSource::new(&input),
            &OutputOptions {
                matroska_source: true,
                ..options()
            },
            &Limits::default(),
            &coreav_mkv::Limits::default(),
            Replacements {
                video: replaced.then_some(Replacement {
                    stream_index: 0,
                    sample_entry: &entry,
                    width: 320 << 16,
                    height: 240 << 16,
                    samples: &samples,
                    last_duration: 40,
                    rotation: coreav_isobmff_write::Rotation::Follow,
                    own_timeline: None,
                    clock: None,
                    origin_ns: 0,
                    data: SliceSource::new(&[8]),
                }),
                audio: None,
            },
            &mut output,
        )
        .unwrap();
        let segment = probe(&output);
        let expected = if replaced {
            Color {
                full_range: declared.map(|_| false),
                ..Color::default()
            }
        } else {
            source_colour
        };
        assert_eq!(segment.tracks[0].colour, expected);
        assert_eq!(
            segment.tracks[0].video.as_ref().unwrap().interlaced,
            if replaced { 0 } else { 2 }
        );
    }
}

#[test]
fn extreme_edit_boundaries_refuse_without_overflowing_the_preroll_distance() {
    let mut input = common::movie(&common::Spec {
        sizes: vec![4],
        composition: vec![0],
        elst: Some(vec![(40, 0)]),
        ..common::Spec::default()
    });
    let elst = input.windows(4).position(|v| v == b"elst").unwrap();
    let size = u32::from_be_bytes(input[elst - 4..elst].try_into().unwrap()) as usize;
    let mut entries = 2u32.to_be_bytes().to_vec();
    for (duration, media) in [
        (8_000_000_000_000_000_000u64, -1i64),
        (40, 8_000_000_000_000_000_000),
    ] {
        entries.extend(duration.to_be_bytes());
        entries.extend(media.to_be_bytes());
        entries.extend([0, 1, 0, 0]);
    }
    let replacement = common::full(b"elst", 1, 0, &entries);
    let growth = replacement.len() - size;
    input.splice(elst - 4..elst - 4 + size, replacement);
    for kind in [b"moov", b"trak", b"edts"] {
        let at = input.windows(4).position(|v| v == kind).unwrap();
        let size = u32::from_be_bytes(input[at - 4..at].try_into().unwrap()) + growth as u32;
        input[at - 4..at].copy_from_slice(&size.to_be_bytes());
    }
    for (kind, timescale) in [(b"mvhd", 1_000_000_000u32), (b"mdhd", 500_000_000)] {
        let at = input.windows(4).position(|v| v == kind).unwrap();
        input[at + 16..at + 20].copy_from_slice(&timescale.to_be_bytes());
    }
    let movie = coreav_isobmff::probe(
        SliceSource::new(&input),
        &Limits::default(),
        &coreav_isobmff::Allowlist::listing(),
    )
    .unwrap();
    assert!(matches!(
        movie.tracks[0].edit_list,
        coreav_isobmff::EditList::Simple {
            empty: 8_000_000_000_000_000_000,
            media_time: 8_000_000_000_000_000_000,
            ..
        }
    ));
    assert!(copy(&input).is_err());
}

#[test]
fn aac_empty_edit_and_finite_window_preserve_priming_and_tail_padding() {
    let input = movies::movie(&[movies::aac_audio(6, vec![(100, -1), (40, 1024)])]);
    let output = copy(&input).unwrap();
    let segment = probe(&output);
    assert_eq!(segment.tracks[0].codec_delay, 21_333_333);
    let packets = segment
        .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(packets.len(), 3);
    assert_eq!(packets.last().unwrap().discard_padding, Some(2_666_666));
    assert!(
        packets
            .iter()
            .all(|p| p.pts_ns(&segment).unwrap() < 140_000_000)
    );
}

#[test]
fn video_preroll_inside_an_empty_edit_is_invisible_and_a_trailing_suffix_is_dropped() {
    let input = common::movie(&common::Spec {
        sizes: vec![1; 6],
        ctts: Some(Vec::new()),
        elst: Some(vec![(100, -1), (80, 512)]),
        ..Default::default()
    });
    let output = copy(&input).unwrap();
    let segment = probe(&output);
    let packets = segment
        .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(packets.len(), 3);
    assert!(packets[0].invisible);
    assert!(!packets[1].invisible);
    assert!(!packets[2].invisible);
    assert_eq!(packets[1].pts_ns(&segment), Some(100_000_000));
}

#[test]
fn a_replaced_unknown_codec_needs_no_source_copy_mapping() {
    let input = common::movie(&common::Spec {
        sample_entry: *b"xxxx",
        ctts: Some(Vec::new()),
        elst: None,
        ..Default::default()
    });
    assert!(copy(&input).is_err());
    let entry = coreav_isobmff_write::mux::avc1_sample_entry(
        320,
        240,
        &[1, 100, 0, 30, 255, 224, 0],
        None,
        None,
    )
    .unwrap();
    let samples = [ReplacementSample {
        size: 1,
        sync: true,
        decode_time: 0,
        presentation_time: 0,
    }];
    let mut output = Vec::new();
    // The origin does not move a replaced stream.
    let options = OutputOptions {
        origin: Rational::from_int(1),
        ..options()
    };
    write_output(
        SliceSource::new(&input),
        &options,
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements {
            video: Some(Replacement {
                stream_index: 0,
                sample_entry: &entry,
                width: 320 << 16,
                height: 240 << 16,
                samples: &samples,
                last_duration: 512,
                rotation: coreav_isobmff_write::Rotation::Follow,
                own_timeline: None,
                clock: None,
                origin_ns: 0,
                data: SliceSource::new(&[7]),
            }),
            audio: None,
        },
        &mut output,
    )
    .unwrap();
    let segment = probe(&output);
    assert_eq!(segment.tracks[0].language, "und");
    let packets = segment
        .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].pts, Some(0));
    assert_eq!(output[packets[0].offset as usize], 7);
}

#[test]
fn wholly_padded_replacement_packets_are_not_written() {
    let input = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    let entry = coreav_isobmff_write::mux::audio_sample_entry(
        coreav_isobmff::FourCc(*b"mp4a"),
        1,
        16,
        48_000,
        &[coreav_isobmff_write::mux::RawBox {
            kind: coreav_isobmff::FourCc(*b"esds"),
            payload: coreav_isobmff_write::mux::esds(&[0x11, 0x90]),
        }],
    )
    .unwrap();
    let samples = [AudioSample {
        size: 1,
        duration: 1024,
    }; 3];
    let mut output = Vec::new();
    write_output(
        SliceSource::new(&input),
        &options(),
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements {
            video: None,
            audio: Some(AudioReplacement {
                stream_index: 0,
                sample_entry: &entry,
                timescale: 48_000,
                samples: &samples,
                sample_ticks: 1024,
                start: 0,
                priming: 0,
                roll: 0,
                presented: 1536,
                aac_mp4_tail: true,
                data: SliceSource::new(&[1, 2, 3]),
            }),
        },
        &mut output,
    )
    .unwrap();
    let segment = probe(&output);
    let packets = segment
        .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[1].discard_padding, Some(10_666_667));
}

/// Sound copied from MP4 with its one track replaced: the output, and how many
/// tags did not fit.
fn replaced_audio(metadata: &SourceMetadata, encoders: &[(usize, String)]) -> (Vec<u8>, usize) {
    let input = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    let entry = coreav_isobmff_write::mux::audio_sample_entry(
        coreav_isobmff::FourCc(*b"mp4a"),
        1,
        16,
        48_000,
        &[coreav_isobmff_write::mux::RawBox {
            kind: coreav_isobmff::FourCc(*b"esds"),
            payload: coreav_isobmff_write::mux::esds(&[0x11, 0x90]),
        }],
    )
    .unwrap();
    let samples = [AudioSample {
        size: 1,
        duration: 1024,
    }; 3];
    let mut output = Vec::new();
    let summary = write_output(
        SliceSource::new(&input),
        &OutputOptions {
            metadata: Some(metadata),
            encoders,
            ..options()
        },
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements {
            video: None,
            audio: Some(AudioReplacement {
                stream_index: 0,
                sample_entry: &entry,
                timescale: 48_000,
                samples: &samples,
                sample_ticks: 1024,
                start: 0,
                priming: 0,
                roll: 0,
                presented: 3072,
                aac_mp4_tail: true,
                data: SliceSource::new(&[1, 2, 3]),
            }),
        },
        &mut output,
    )
    .unwrap();
    (output, summary.left_out)
}

/// A second command reads no `Info` or `TrackEntry` over the limit.
#[test]
fn an_encode_leaves_out_names_that_its_reader_does_not_take() {
    let limit = coreav_mkv::Limits::default().max_element_bytes as usize;
    for (length, left_out) in [(limit - 2048, 0), (limit, 2)] {
        let title = [("title".to_owned(), "t".repeat(length))];
        let metadata = SourceMetadata {
            replaced_texts: Default::default(),
            tags: title.to_vec(),
            streams: vec![SourceStream {
                tags: title.to_vec(),
                ..SourceStream::default()
            }],
            chapters: Vec::new(),
        };
        let (output, count) = replaced_audio(&metadata, &[]);
        assert_eq!(count, left_out, "{length}");
        let limits = coreav_mkv::Limits::default();
        let segment =
            coreav_mkv::probe(SliceSource::new(&output), &limits, &Allowlist::any()).unwrap();
        assert_eq!(segment.title.is_some(), left_out == 0, "{length}");
        assert_eq!(segment.tracks[0].name.is_some(), left_out == 0, "{length}");
    }
}

#[test]
fn a_replaced_track_keeps_its_tags_and_names_its_own_encoder() {
    let metadata = SourceMetadata {
        replaced_texts: Default::default(),
        tags: owned(&[("title", "T"), ("iTunSMPB", "0")]),
        streams: vec![SourceStream {
            tags: owned(&[
                ("language", "kor"),
                ("title", "Track"),
                ("encoder", "old"),
                ("DURATION", "00:00:09.000000000"),
                ("comment", "C"),
                ("encoder-eng", "old"),
                ("BPS", "9"),
                ("NUMBER_OF_FRAMES-eng", "9"),
                ("DURATION-en-US", "9"),
                ("encoder-zh-Hant-TW", "old"),
                ("_STATISTICS_TAGS", "BPS"),
                ("iTunSMPB", "0"),
            ]),
            flags: Flags {
                forced: true,
                ..Flags::default()
            },
            ..SourceStream::default()
        }],
        chapters: Vec::new(),
    };
    let encoder = [(0, "new".to_owned())];
    let own = [
        ("ENCODER", "new"),
        ("COMMENT", "C"),
        ("DURATION", "00:00:00.064000000"),
    ];
    for (encoders, tags) in [(&encoder[..], &own[..]), (&[], &own[1..])] {
        let (output, _) = replaced_audio(&metadata, encoders);
        let limits = coreav_mkv::Limits::default();
        let source = SliceSource::new(&output);
        let segment = coreav_mkv::probe_with_metadata(source, &limits, &Allowlist::any()).unwrap();
        assert_eq!(segment.title.as_deref(), Some("T"));
        assert_eq!(segment.tracks[0].name.as_deref(), Some("Track"));
        assert_eq!(segment.tracks[0].language, "kor");
        assert!(segment.tracks[0].forced);
        assert_eq!(tag_texts(&segment), tags);
    }
}

/// A block states what it plays, not the time to the next one.
#[test]
fn a_gap_between_replacement_packets_is_not_part_of_a_block() {
    let input = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    let entry = coreav_isobmff_write::mux::audio_sample_entry(
        coreav_isobmff::FourCc(*b"mp4a"),
        1,
        16,
        48_000,
        &[coreav_isobmff_write::mux::RawBox {
            kind: coreav_isobmff::FourCc(*b"esds"),
            payload: coreav_isobmff_write::mux::esds(&[0x11, 0x90]),
        }],
    )
    .unwrap();
    let samples = [1024, 48_000, 1024].map(|duration| AudioSample { size: 1, duration });
    let mut output = Vec::new();
    write_output(
        SliceSource::new(&input),
        &options(),
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements {
            video: None,
            audio: Some(AudioReplacement {
                stream_index: 0,
                sample_entry: &entry,
                timescale: 48_000,
                samples: &samples,
                sample_ticks: 1024,
                start: 0,
                priming: 0,
                roll: 0,
                presented: 50_048,
                aac_mp4_tail: true,
                data: SliceSource::new(&[1, 2, 3]),
            }),
        },
        &mut output,
    )
    .unwrap();
    let segment = probe(&output);
    let packets = segment
        .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let times: Vec<_> = packets.iter().map(|p| (p.pts, p.block_duration)).collect();
    let expected = [0, 21, 1021].map(|at| (Some(at), Some(21)));
    assert_eq!(times, expected);
}

#[test]
fn a_pcm_replacement_is_refused_before_any_output() {
    let input = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    let entry = coreav_isobmff_write::mux::pcm_s16_sample_entry(1, 48_000).unwrap();
    let mut output = Vec::new();
    let result = write_output(
        SliceSource::new(&input),
        &options(),
        &Limits::default(),
        &coreav_mkv::Limits::default(),
        Replacements {
            video: None,
            audio: Some(AudioReplacement {
                stream_index: 0,
                sample_entry: &entry,
                timescale: 48_000,
                samples: &[AudioSample {
                    size: 4,
                    duration: 2,
                }],
                sample_ticks: 2,
                start: 0,
                priming: 0,
                roll: 0,
                presented: 2,
                aac_mp4_tail: true,
                data: SliceSource::new(&[1, 2, 3, 4]),
            }),
        },
        &mut output,
    );
    assert!(
        matches!(result, Err(coreav_mkv::Error::Unsupported { reason }) if reason.contains("PCM"))
    );
    assert!(output.is_empty());
}

#[test]
fn quicktime_sound_packet_tables_are_refused_before_codec_mapping() {
    let input = common::sound::qdm2_movie(&[2048], 0);
    assert!(
        matches!(copy(&input),Err(coreav_mkv::Error::Unsupported{reason}) if reason.contains("frame-based"))
    );
}

#[test]
fn duplicate_selections_share_the_total_packet_limit() {
    let input = common::movie(&common::Spec {
        ctts: Some(Vec::new()),
        elst: None,
        ..Default::default()
    });
    let mut selection = options();
    selection.streams = Some(vec![0, 0]);
    let limits = coreav_mkv::Limits {
        max_block_work: 6,
        ..Default::default()
    };
    let result = write_output(
        SliceSource::new(&input),
        &selection,
        &Limits::default(),
        &limits,
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        Vec::new(),
    );
    assert!(matches!(
        result,
        Err(coreav_mkv::Error::LimitExceeded { .. })
    ));
}

/// Opus packets of 960 samples on a media clock of `timescale`, dOps
/// PreSkip 312, and edits of 48 kHz movie ticks.
fn opus_movie(timescale: u32, packets: usize, edits: Vec<(u32, i32)>) -> Vec<u8> {
    let mut spec = movies::aac_audio(packets, edits);
    spec.timescale = timescale;
    for sample in &mut spec.samples {
        sample.duration = 960 * timescale / 48_000;
    }
    let mut input = movies::movie(&[spec]);
    let mvhd = input.windows(4).position(|v| v == b"mvhd").unwrap();
    input[mvhd + 16..mvhd + 20].copy_from_slice(&48_000u32.to_be_bytes());
    input[mvhd + 20..mvhd + 24].copy_from_slice(&(packets as u32 * 960).to_be_bytes());
    let entry = input.windows(4).position(|v| v == b"mp4a").unwrap();
    input[entry..entry + 4].copy_from_slice(b"Opus");
    let child = input.windows(4).position(|v| v == b"esds").unwrap() - 4;
    let size = u32::from_be_bytes(input[child..child + 4].try_into().unwrap()) as usize;
    let mut config = vec![0, 2];
    config.extend(312u16.to_be_bytes());
    config.extend(48_000u32.to_be_bytes());
    config.extend([0, 0, 0]);
    let mut boxes = common::bx(b"dOps", &config);
    boxes.extend(common::bx(b"free", &vec![0; size - boxes.len() - 8]));
    input[child..child + size].copy_from_slice(&boxes);
    let movie = coreav_isobmff::probe(
        SliceSource::new(&input),
        &Limits::default(),
        &coreav_isobmff::Allowlist::listing(),
    )
    .unwrap();
    let mut budget = coreav_isobmff::Budget::new(&Limits::default());
    let packets = movie
        .packets(0, SliceSource::new(&input), &Limits::default(), &mut budget)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for packet in packets {
        input[packet.offset as usize] = 31 << 3;
    }
    input
}

#[test]
fn opus_copy_presents_the_source_edit_rather_than_preskip() {
    let cases = [
        (48_000, vec![(7992, 0)], 0, 9, 7992),
        (48_000, vec![], 312, 9, 8328),
        (48_000, vec![(4000, 100)], 100, 5, 4000),
        (48_000, vec![(240, 0)], 0, 1, 240),
        (48_000, vec![(240, 100)], 100, 1, 240),
        (48_000, vec![(4000, 312)], 312, 5, 4000),
        (48_000, vec![(4000, 960)], 960, 6, 4000),
        (32_000, vec![(4000, 101)], 152, 5, 4000),
        (32_000, vec![(4000, 100)], 150, 5, 4000),
    ];
    for (timescale, edits, trim, count, presented) in cases {
        let name = format!("{timescale} {edits:?}");
        let output = copy(&opus_movie(timescale, 9, edits)).unwrap();
        let segment = probe(&output);
        let track = &segment.tracks[0];
        assert_eq!(
            track.codec_delay,
            (trim * 1_000_000_000 + 24_000) / 48_000,
            "{name}"
        );
        let pre_skip = track.codec_private.as_ref().unwrap()[10..12]
            .try_into()
            .map(u16::from_le_bytes)
            .unwrap();
        assert_eq!(u64::from(pre_skip), trim, "{name}");
        let packets = segment
            .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(packets.len(), count, "{name}");
        let padding = packets.last().unwrap().discard_padding.unwrap_or(0);
        let padding = (u64::try_from(padding).unwrap() * 48_000 + 500_000_000) / 1_000_000_000;
        assert_eq!(count as u64 * 960 - trim - padding, presented, "{name}");
    }
}

#[test]
fn a_copy_holds_the_tags_that_a_reader_takes() {
    let input = opus_movie(48_000, 9, vec![(4000, 312)]);
    let named = |segment: &coreav_mkv::Segment, name: &str| {
        let tags = tag_texts(segment);
        tags.iter().filter(|(key, _)| *key == name).count()
    };
    let long = "l".repeat(9 << 20);
    let track = [("lyrics", long.as_str()), ("mood", "m")];
    for (count, lyrics) in [(1, 1), (2, 1), (5, 1)] {
        let segment = copied_times(count, &input, false, &[("artist", "a")], &track);
        assert_eq!(segment.tracks.len(), count);
        assert_eq!(named(&segment, "LYRICS"), lyrics, "{count}");
        assert_eq!(named(&segment, "MOOD"), count, "short tags come first");
        assert_eq!(named(&segment, "ARTIST"), 1);
        assert!(segment.metadata_complete, "{count}");
    }

    // Nearly all of the limit, in tags that each have a language.
    let text = "t".repeat((1 << 20) - 200);
    let names: Vec<String> = (0..15).map(|n| format!("N{n}-eng")).collect();
    let full: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), text.as_str()))
        .collect();
    let small: Vec<String> = (0..1_900).map(|n| format!("S{n}-eng")).collect();
    let small: Vec<_> = small.iter().map(|name| (name.as_str(), "")).collect();
    let segment = copied_tags(&input, false, &full, &small);
    assert_eq!(tag_texts(&segment).len(), 1_916);

    let title = &long[..3 << 20];
    let segment = copied_tags(&input, false, &[], &[("title", title)]);
    assert_eq!(segment.tracks[0].name.as_deref(), Some(title));

    let keys: Vec<String> = (0..40_000).map(|n| format!("KEY_{n:020}-eng")).collect();
    let keys: Vec<_> = keys.iter().map(|key| (key.as_str(), "v")).collect();
    let segment = copied_tags(&input, false, &keys, &[]);
    let kept = tag_texts(&segment).len();
    assert!((30_000..32_000).contains(&kept), "{kept}");
    assert!(segment.metadata_complete);

    let mut track: Vec<_> = keys[..20_000].to_vec();
    track.push(("lyrics", &long[..2 << 20]));
    let segment = copied_times(40, &input, false, &[], &track);
    let kept = tag_texts(&segment).len() - 40;
    assert!((30_000..32_000).contains(&kept), "{kept}");
    assert_eq!(named(&segment, "LYRICS"), 0);
    assert!(segment.metadata_complete);
}

#[test]
fn a_copy_that_fits_without_tags_fits_with_them() {
    let input = opus_movie(48_000, 9, vec![(4000, 312)]);
    let fits = |max_retained_bytes, metadata| {
        write_output(
            SliceSource::new(&input),
            &OutputOptions {
                streams: Some(vec![0; 8]),
                metadata,
                encoders: &[],
                ..options()
            },
            &Limits::default(),
            &coreav_mkv::Limits {
                max_retained_bytes,
                ..coreav_mkv::Limits::default()
            },
            Replacements::<SliceSource<'_>> {
                video: None,
                audio: None,
            },
            &mut Vec::new(),
        )
        .is_ok()
    };
    let least = (0..8_192).find(|&bytes| fits(bytes, None)).unwrap();
    let metadata = SourceMetadata {
        tags: vec![("title".to_owned(), "T".to_owned())],
        ..SourceMetadata::default()
    };
    assert!(fits(least, Some(&metadata)));
}

/// A Matroska file with a frame of each of these tracks.
fn video_tracks(extra: &[Vec<u8>]) -> Vec<u8> {
    let tracks = extra.iter().zip(1u8..);
    let tracks: Vec<_> = tracks
        .map(|(extra, n)| mkv::video_track(u64::from(n), "V_VP9", 16, 16, extra))
        .collect();
    let blocks: Vec<_> = (1..=extra.len() as u64)
        .map(|n| mkv::simple_block(n, 0, true, &[1, 2, 3]))
        .collect();
    let children = [
        mkv::info(None),
        mkv::el(mkv::TRACKS, &mkv::cat(&tracks)),
        mkv::cluster(0, &blocks),
    ];
    mkv::file("matroska", &children)
}

/// `DisplayWidth`, `DisplayHeight` and `DisplayUnit` of the only track.
fn display(segment: &coreav_mkv::Segment) -> (Option<u64>, Option<u64>, u64) {
    let video = segment.tracks[0].video.as_ref().unwrap();
    (
        video.display_width,
        video.display_height,
        video.display_unit,
    )
}

#[test]
fn a_copy_states_the_pixel_shape_of_its_source() {
    let input = video_tracks(&[Vec::new()]);
    let square = (None, None, 0);
    for (shape, matroska, webm) in [
        (None, (None, None, 4), square),
        (Some((0, 1)), (None, None, 4), square),
        (Some((3, 3)), square, square),
        (Some((4, 3)), (Some(4), Some(3), 3), (Some(21), Some(16), 0)),
        (
            Some((33, 32)),
            (Some(33), Some(32), 3),
            (Some(17), Some(16), 0),
        ),
        (Some((100, 99)), (Some(100), Some(99), 3), square),
        (
            Some((1, 2000)),
            (Some(1), Some(2000), 3),
            (Some(1), Some(16), 0),
        ),
    ] {
        for (doc_type, expected) in [(DocType::Matroska, matroska), (DocType::Webm, webm)] {
            let metadata = SourceMetadata {
                streams: vec![SourceStream {
                    shape,
                    ..SourceStream::default()
                }],
                ..SourceMetadata::default()
            };
            let (segment, _) = copied_into(doc_type, &input, true, &[0], metadata);
            assert_eq!(display(&segment), expected, "{shape:?} {doc_type:?}");
        }
    }
}

#[test]
fn a_copy_states_the_picture_size_that_the_stream_gives() {
    let input = video_tracks(&[Vec::new()]);
    for (size, stated, matroska, webm) in [
        (
            None,
            (16, 16),
            (Some(4), Some(3), 3),
            (Some(21), Some(16), 0),
        ),
        (
            Some((14, 12)),
            (14, 12),
            (Some(14), Some(9), 3),
            (Some(19), Some(12), 0),
        ),
    ] {
        for (doc_type, expected) in [(DocType::Matroska, matroska), (DocType::Webm, webm)] {
            let metadata = SourceMetadata {
                streams: vec![SourceStream {
                    size,
                    shape: Some((4, 3)),
                    ..SourceStream::default()
                }],
                ..SourceMetadata::default()
            };
            let (segment, _) = copied_into(doc_type, &input, true, &[0], metadata);
            let video = segment.tracks[0].video.as_ref().unwrap();
            let pixels = (video.pixel_width.unwrap(), video.pixel_height.unwrap());
            assert_eq!(pixels, stated, "{size:?} {doc_type:?}");
            assert_eq!(display(&segment), expected, "{size:?} {doc_type:?}");
        }
    }
}

#[test]
fn a_copy_without_metadata_keeps_the_display_unit() {
    for (stated, expected) in [
        (vec![], (None, None, 0)),
        (vec![(0x54B0, 24), (0x54BA, 16)], (Some(24), Some(16), 0)),
        (vec![(0x54B0, 24)], (Some(24), Some(16), 0)),
        (
            vec![(0x54B0, 16), (0x54BA, 9), (0x54B2, 3)],
            (Some(16), Some(9), 3),
        ),
        (
            vec![(0x54B0, 16), (0x54BA, 9), (0x54B2, 1)],
            (Some(16), Some(9), 1),
        ),
        (
            vec![(0x54B0, 16), (0x54BA, 9), (0x54B2, 2)],
            (Some(16), Some(9), 2),
        ),
        (vec![(0x54B2, 4)], (None, None, 4)),
    ] {
        let mut video = vec![mkv::uint(0xB0, 16), mkv::uint(0xBA, 16)];
        video.extend(stated.iter().map(|&(id, value)| mkv::uint(id, value)));
        let track = mkv::el(
            mkv::TRACK_ENTRY,
            &mkv::cat(&[
                mkv::uint(0xD7, 1),
                mkv::uint(0x73C5, 1000),
                mkv::uint(0x83, 1),
                mkv::string(0x86, "V_VP9"),
                mkv::el(0xE0, &mkv::cat(&video)),
            ]),
        );
        let children = [
            mkv::info(None),
            mkv::el(mkv::TRACKS, &track),
            mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[1, 2, 3])]),
        ];
        let input = mkv::file("matroska", &children);
        let options = OutputOptions {
            matroska_source: true,
            ..options()
        };
        let copy = copy_with(&input, &options).unwrap();
        assert_eq!(display(&probe(&copy)), expected, "{stated:?}");
    }
}

#[test]
fn an_origin_moves_the_packets_by_whole_ticks_of_the_source() {
    for (scale, micros, first) in [
        (1, 0, 1_500),
        (1, 1_500_000, 0),
        (1, 1_479_400, 21),
        (1, 1_479_600, 20),
        (1, 2_000_000, -500),
        (10, 1_474_000, 30),
        (10, 1_476_000, 20),
    ] {
        let info = mkv::el(mkv::INFO, &mkv::uint(0x2A_D7B1, scale * 1_000_000));
        let blocks = [(0, true), (40 / scale as i16, false)];
        let blocks = blocks.map(|(at, key)| mkv::simple_block(1, at, key, &[1]));
        let children = [
            info,
            mkv::el(mkv::TRACKS, &mkv::video_track(1, "V_VP9", 16, 16, &[])),
            mkv::cluster(1_500 / scale, &blocks),
        ];
        let options = OutputOptions {
            matroska_source: true,
            origin: Rational::new(micros, 1_000_000).unwrap(),
            ..options()
        };
        let out = copy_with(&mkv::file("matroska", &children), &options).unwrap();
        let segment = probe(&out);
        let packets = segment.packets(SliceSource::new(&out), &coreav_mkv::Limits::default());
        let times = packets.map(|p| p.unwrap().pts_ns(&segment).unwrap() / 1_000_000);
        assert_eq!(
            times.collect::<Vec<_>>(),
            [first, first + 40],
            "{scale} {micros}"
        );
    }
}

/// A block states its time in 16 bits from its cluster's, which is not negative.
#[test]
fn an_origin_leaves_no_packet_before_the_earliest_block_time() {
    let children = |early: i16| {
        let blocks = [(1_500, true), (early, false), (1_580, false)];
        let blocks = blocks.map(|(at, key)| mkv::simple_block(1, at, key, &[1]));
        let children = [
            mkv::info(None),
            mkv::el(mkv::TRACKS, &mkv::video_track(1, "V_VP9", 16, 16, &[])),
            mkv::cluster(0, &blocks),
        ];
        mkv::file("matroska", &children)
    };
    for (early, micros, wanted) in [
        (-31_740, 0, [1_500, -31_740, 1_580]),
        (-31_740, 1_000_000, [500, -32_740, 580]),
        (-31_740, 1_500_000, [0, -32_768, 80]),
        (-32_768, 1_500_000, [0, -32_768, 80]),
    ] {
        let options = OutputOptions {
            matroska_source: true,
            origin: Rational::new(micros, 1_000_000).unwrap(),
            ..options()
        };
        let out = copy_with(&children(early), &options).unwrap();
        let segment = probe(&out);
        let packets = segment.packets(SliceSource::new(&out), &coreav_mkv::Limits::default());
        let times = packets.map(|p| p.unwrap().pts_ns(&segment).unwrap() / 1_000_000);
        assert_eq!(times.collect::<Vec<_>>(), wanted, "{early} {micros}");
    }
}

#[test]
fn an_origin_moves_the_end_of_the_edit_with_the_packets() {
    let input = movies::movie(&[movies::aac_audio(6, vec![(100, -1), (40, 1024)])]);
    let packets = |origin: Rational| {
        let options = OutputOptions {
            origin,
            ..options()
        };
        let out = copy_with(&input, &options).unwrap();
        let segment = probe(&out);
        let packets = segment.packets(SliceSource::new(&out), &coreav_mkv::Limits::default());
        let packets = packets.map(|p| {
            let p = p.unwrap();
            (
                p.pts_ns(&segment).unwrap(),
                p.block_duration,
                p.discard_padding,
            )
        });
        packets.collect::<Vec<_>>()
    };
    let mut wanted = packets(Rational::from_int(0));
    assert_eq!(wanted.len(), 3);
    wanted.iter_mut().for_each(|p| p.0 -= 100_000_000);
    assert_eq!(packets(Rational::new(1, 10).unwrap()), wanted);
}

#[test]
fn codec_data_and_names_leave_less_room_for_the_tags_of_a_copy() {
    let text = "t".repeat(900_000);
    for id in [0x63A2, 0x536E] {
        let input = video_tracks(&[mkv::el(id, &[b'a'; 500_000])]);
        let segment = copied_times(16, &input, true, &[], &[("comment", &text)]);
        assert_eq!(segment.tracks.len(), 16);
        assert_eq!(tag_texts(&segment).len(), 9);
        assert!(segment.metadata_complete);
    }
}

#[test]
fn tracks_without_tags_leave_less_room_for_the_tags_of_a_copy() {
    let rate = mkv::uint(0x23_E383, 40_000_000);
    let input = video_tracks(&[rate.clone(), rate]);
    let stream = |tags: &[(&str, &str)]| SourceStream {
        tags: owned(tags),
        ..SourceStream::default()
    };
    let text = "t".repeat((1 << 20) - 600);
    let metadata = SourceMetadata {
        streams: vec![stream(&[("comment", &text)]), stream(&[])],
        ..SourceMetadata::default()
    };
    let streams = [vec![0; 16], vec![1; 900]].concat();
    let (segment, left_out) = copied(&input, true, &streams, metadata);
    assert!(segment.metadata_complete);
    assert_eq!(tag_texts(&segment).len(), 916 + 16 - left_out);
    assert_eq!(left_out, 1);
}

#[test]
fn a_long_tag_is_one_over_a_mebibyte_and_gives_way() {
    let input = video_tracks(&[Vec::new()]);
    let long = "l".repeat(1 << 20);
    let short = "s".repeat((1 << 20) - 3);
    let names: Vec<_> = (100..115).map(|n| n.to_string()).collect();
    let mut tags = vec![("L", long.as_str())];
    tags.extend(names.iter().map(|name| (name.as_str(), short.as_str())));
    let segment = copied_tags(&input, true, &tags, &[]);
    let kept: Vec<_> = tag_texts(&segment).into_iter().map(|(n, _)| n).collect();
    assert_eq!(kept, names);
}

#[test]
fn a_language_counts_even_past_the_tags_that_fit() {
    let input = video_tracks(&[mkv::string(0x22_B59C, "kor")]);
    let text = "t".repeat(1 << 19);
    let names: Vec<_> = (0..40).map(|n| format!("N{n}")).collect();
    let mut tags: Vec<_> = names.iter().map(|n| (n.as_str(), text.as_str())).collect();
    tags.push(("language", "fre"));
    let segment = copied_tags(&input, true, &[], &tags);
    assert!(tag_texts(&segment).len() < 40);
    assert_eq!(segment.tracks[0].language, "fre");
}

#[test]
fn a_copy_keeps_the_flags_and_names_a_default_among_several() {
    let input = video_tracks(&[Vec::new(), Vec::new()]);
    let none = Flags {
        default: false,
        ..Flags::default()
    };
    let forced = Flags {
        forced: true,
        original: Some(false),
        ..none
    };
    let set = Flags {
        default: true,
        commentary: true,
        ..none
    };
    for (flags, streams, defaults) in [
        ([none, none], &[0, 1][..], &[true, false][..]),
        ([forced, none], &[1, 0], &[true, false]),
        ([none, set], &[0, 1], &[false, true]),
        ([none, none], &[1], &[false]),
        ([none, none], &[1, 1], &[true, false]),
        ([set, set], &[0, 1], &[true, true]),
    ] {
        let metadata = SourceMetadata {
            streams: flags
                .map(|flags| SourceStream {
                    flags,
                    ..SourceStream::default()
                })
                .to_vec(),
            ..SourceMetadata::default()
        };
        let (segment, _) = copied(&input, true, streams, metadata);
        let tracks = segment.tracks.iter().zip(streams).zip(defaults);
        for ((track, &source), &default) in tracks {
            assert_eq!(track.default, default, "{flags:?} {streams:?}");
            assert_eq!(track.forced, flags[source].forced);
            assert_eq!(track.commentary, flags[source].commentary);
            assert_eq!(track.original, flags[source].original);
        }
    }
}

#[test]
fn a_copy_keeps_the_chapters_that_a_reader_takes() {
    let input = video_tracks(&[Vec::new()]);
    let chapter = |id: u64, tags: &[(&str, &str)]| SourceChapter {
        id,
        start_ns: id * 1_000,
        end_ns: id * 1_000 + 500,
        tags: owned(tags),
        ..SourceChapter::default()
    };
    let chapters = |first: u64| {
        vec![
            chapter(
                first,
                &[("title", "One"), ("artist", "A"), ("DURATION", "1")],
            ),
            chapter(first + 1, &[("title-fra", "Deux"), ("CREATION_TIME", "2")]),
        ]
    };
    let copy = |chapters| {
        let metadata = SourceMetadata {
            chapters,
            ..SourceMetadata::default()
        };
        let (segment, left_out) = copied(&input, true, &[0], metadata);
        assert!(segment.metadata_complete);
        (segment, left_out)
    };
    // MP4 counts from 0, a number that Matroska does not have.
    for (first, uids) in [(0, [1, 2]), (5, [5, 6])] {
        let (segment, left_out) = copy(chapters(first));
        assert_eq!(left_out, 0);
        let read = &segment.editions[0].chapters;
        assert_eq!(
            read.iter().map(|c| c.uid.unwrap()).collect::<Vec<_>>(),
            uids
        );
        assert_eq!(
            read[0].displays,
            [("One".to_owned(), vec!["und".to_owned()])]
        );
        assert!(read[1].displays.is_empty());
        assert_eq!(read[1].start, Some((first + 1) * 1_000));
        assert_eq!(read[1].end, Some((first + 1) * 1_000 + 500));
        assert_eq!(tag_texts(&segment), [("ARTIST", "A"), ("TITLE", "Deux")]);
        let targets: Vec<_> = segment.tags.iter().map(|t| t.chapter_uids[0]).collect();
        assert_eq!(targets, uids);
    }

    let title = "t".repeat(1_000);
    let many = (1..=2_000).map(|id| chapter(id, &[("TITLE", &title), ("a", "b")]));
    let (segment, left_out) = copy(many.collect());
    let read = &segment.editions[0].chapters;
    assert_eq!(read.len(), 2_000);
    let titled = read.iter().take_while(|c| !c.displays.is_empty()).count();
    assert!((900..1_048).contains(&titled), "{titled}");
    assert!(read[titled..].iter().all(|c| c.displays.is_empty()));
    assert_eq!(left_out, 2_000 - titled);
    assert_eq!(tag_texts(&segment).len(), 2_000);

    let (segment, left_out) = copy((1..=20_000).map(|id| chapter(id, &[])).collect());
    let kept = segment.editions[0].chapters.len();
    assert!(kept > 10_000 && left_out == 20_000 - kept, "{kept}");
}

#[test]
fn a_copy_writes_the_tags_that_chapters_share_as_their_own() {
    let input = video_tracks(&[Vec::new()]);
    let title = "t".repeat(400_000);
    let all = owned(&[("artist", "A"), ("TITLE", &title), ("mood", "m")]);
    for doc_type in [DocType::Matroska, DocType::Webm] {
        let [own, half, shared] = [3, 1, 0].map(|own| {
            let (tags, shared) = all.split_at(own);
            let shared = std::sync::Arc::new(shared.to_vec());
            let chapter = |id: u64| SourceChapter {
                id,
                start_ns: id * 1_000,
                end_ns: id * 1_000 + 500,
                tags: tags.to_vec(),
                shared_tags: Some(std::sync::Arc::clone(&shared)),
            };
            let metadata = SourceMetadata {
                chapters: (1..=4).map(chapter).collect(),
                ..SourceMetadata::default()
            };
            let (segment, left_out) = copied_into(doc_type, &input, true, &[0], metadata);
            let chapters = segment.editions[0].chapters.iter();
            let titles: Vec<_> = chapters.map(|c| c.displays.len()).collect();
            let tags = tag_texts(&segment).into_iter();
            let tags: Vec<_> = tags
                .map(|(key, text)| (key.to_owned(), text.to_owned()))
                .collect();
            (left_out, titles, tags)
        });
        assert_eq!((own.0, &own.1[..]), (2, &[1, 1, 0, 0][..]));
        assert_eq!(own.2.len(), if doc_type == DocType::Webm { 0 } else { 8 });
        assert_eq!(half, own);
        assert_eq!(shared, own);
    }
}

#[test]
fn a_copy_into_webm_leaves_out_what_webm_has_no_element_for() {
    let input = video_tracks(&[Vec::new()]);
    let text = "t".repeat(1_000_000);
    let chapter = |id: u64| SourceChapter {
        id,
        start_ns: id * 1_000,
        end_ns: id * 1_000 + 500,
        tags: owned(&[("Title", "One"), ("title-fra", "Un"), ("artist", &text)]),
        ..SourceChapter::default()
    };
    let metadata = SourceMetadata {
        replaced_texts: Default::default(),
        tags: owned(&[("album", "A")]),
        streams: vec![SourceStream {
            flags: Flags {
                default: false,
                forced: true,
                hearing_impaired: true,
                visual_impaired: true,
                original: Some(true),
                commentary: true,
            },
            tags: owned(&[("mood", "M")]),
            ..SourceStream::default()
        }],
        chapters: (1..=20).map(chapter).collect(),
    };
    let (matroska, left_out) = copied(&input, true, &[0], metadata.clone());
    assert!(matroska.tracks[0].commentary && left_out > 0);

    let (webm, left_out) = copied_into(DocType::Webm, &input, true, &[0], metadata);
    assert_eq!(left_out, 0);
    let track = &webm.tracks[0];
    assert!(track.forced && !track.default);
    assert!(!track.hearing_impaired && !track.visual_impaired);
    assert!(track.original.is_none() && !track.commentary);
    let chapters = &webm.editions[0].chapters;
    assert_eq!(chapters.len(), 20);
    for chapter in chapters {
        assert_eq!(
            chapter.displays,
            [("One".to_owned(), vec!["und".to_owned()])]
        );
    }
    assert_eq!(tag_texts(&webm), [("ALBUM", "A"), ("MOOD", "M")]);
}

#[test]
fn a_tag_named_language_does_not_replace_the_language_of_its_track() {
    let input = mkv::file(
        "matroska",
        &[
            mkv::info(None),
            mkv::el(
                mkv::TRACKS,
                &mkv::video_track(1, "V_VP9", 16, 16, &mkv::string(0x22_B59C, "kor")),
            ),
            mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[1, 2, 3])]),
        ],
    );
    for (key, value, language, tags) in [
        ("LANGUAGE", "fra", "kor", &[("LANGUAGE", "fra")][..]),
        ("language", "kor", "kor", &[]),
        ("language", "en", "kor", &[]),
    ] {
        let segment = copied_tags(&input, true, &[], &[(key, value)]);
        assert_eq!(segment.tracks[0].language, language, "{key}");
        assert_eq!(tag_texts(&segment), tags, "{key}");
    }
}

/// The last block is stored at 81 ms and shows 9.8 ms.
#[test]
fn a_copy_keeps_the_source_tags_and_states_its_own_duration() {
    let input = opus_movie(48_000, 9, vec![(4000, 312)]);
    let long = "l".repeat(3 << 20);
    let file = [
        ("title", "T"),
        ("encoder", "old"),
        ("creation_time", "2026-01-02T03:04:05Z"),
        ("DURATION", "00:00:09.000000000"),
        ("ENCODING_TOOL", "old"),
        ("stereo_mode", "mono"),
        ("lyrics", long.as_str()),
    ];
    let track = [
        ("language", "kor"),
        ("title", "Track"),
        ("creation_time", "2026-01-02T03:04:05Z"),
        ("stereo_mode", "mono"),
        ("DURATION", "00:00:09.000000000"),
        ("handler_name", "H"),
    ];
    let segment = copied_tags(&input, false, &file, &track);
    assert_eq!(segment.title.as_deref(), Some("T"));
    assert_eq!(segment.tracks[0].name.as_deref(), Some("Track"));
    assert_eq!(segment.tracks[0].language, "kor");
    let tags = tag_texts(&segment);
    assert!(tags[0] == ("LYRICS", long.as_str()));
    assert_eq!(
        tags[1..],
        [("HANDLER_NAME", "H"), ("DURATION", "00:00:00.091000000"),]
    );
}

#[test]
fn the_duration_tag_ends_with_the_latest_frame_not_the_last_stored() {
    let rate = mkv::uint(0x23_E383, 40_000_000);
    let blocks = [(0, true), (80, false), (40, false)]
        .map(|(time, key)| mkv::simple_block(1, time, key, &[1, 2, 3]));
    let track = mkv::video_track(1, "V_VP9", 16, 16, &rate);
    let children = [
        mkv::info(None),
        mkv::el(mkv::TRACKS, &track),
        mkv::cluster(0, &blocks),
    ];
    let segment = copied_tags(&mkv::file("matroska", &children), true, &[], &[]);
    assert_eq!(tag_texts(&segment), [("DURATION", "00:00:00.120000000")]);
}

#[test]
fn a_track_whose_end_is_not_known_keeps_the_source_duration_tag() {
    let input = mkv::file(
        "matroska",
        &[
            mkv::info(None),
            mkv::el(mkv::TRACKS, &mkv::video_track(1, "V_VP9", 16, 16, &[])),
            mkv::cluster(
                0,
                &[
                    mkv::el(
                        0xA0,
                        &mkv::cat(&[
                            mkv::el(0xA1, &[0x81, 0, 0, 0, 1, 2, 3]),
                            mkv::uint(0x9B, 40),
                        ]),
                    ),
                    mkv::simple_block(1, 40, false, &[1, 2, 3]),
                ],
            ),
        ],
    );
    let duration = [("DURATION", "00:00:09.000000000")];
    let segment = copied_tags(&input, true, &[], &duration);
    assert_eq!(tag_texts(&segment), duration);
    assert_eq!(segment.tracks[0].language, "und");
}

#[test]
fn laced_block_duration_and_padding_belong_to_the_boundary_frame() {
    for default in [true, false] {
        let extra = mkv::cat(&[
            mkv::uint(0x6264, 16),
            if default {
                mkv::uint(0x23_E383, 20_000_000)
            } else {
                Vec::new()
            },
        ]);
        let input = mkv::file(
            "matroska",
            &[
                mkv::info(None),
                mkv::el(
                    mkv::TRACKS,
                    &mkv::el(
                        mkv::TRACK_ENTRY,
                        &mkv::cat(&[
                            mkv::uint(0xd7, 1),
                            mkv::uint(0x73c5, 1),
                            mkv::uint(0x83, 2),
                            mkv::string(0x86, "A_PCM/INT/LIT"),
                            mkv::el(
                                0xe1,
                                &mkv::cat(&[
                                    mkv::float(0xb5, 48_000.0),
                                    mkv::uint(0x9f, 1),
                                    mkv::uint(0x6264, 16),
                                ]),
                            ),
                            extra,
                        ]),
                    ),
                ),
                mkv::cluster(
                    0,
                    &[mkv::el(
                        mkv::BLOCK_GROUP,
                        &mkv::cat(&[
                            mkv::el(0xa1, &[0x81, 0, 0, 4, 1, 11, 12, 21, 22]),
                            mkv::uint(0x9b, 35),
                            mkv::sint(0x75a2, 5_000_000),
                        ]),
                    )],
                ),
            ],
        );
        let mut selection = options();
        selection.matroska_source = true;
        let mut output = Vec::new();
        let result = write_output(
            SliceSource::new(&input),
            &selection,
            &Limits::default(),
            &coreav_mkv::Limits::default(),
            Replacements::<SliceSource<'_>> {
                video: None,
                audio: None,
            },
            &mut output,
        );
        if !default {
            assert!(matches!(result, Err(coreav_mkv::Error::Unsupported { .. })));
            continue;
        }
        result.unwrap();
        let segment = probe(&output);
        let packets = segment
            .packets(SliceSource::new(&output), &coreav_mkv::Limits::default())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].discard_padding, None);
        assert_eq!(packets[1].discard_padding, Some(5_000_000));
        assert_eq!(packets[1].block_duration, Some(15));
        assert_eq!(packets[1].pts_ns(&segment), Some(20_000_000));
        for (packet, bytes) in packets.iter().zip([[11, 12], [21, 22]]) {
            assert_eq!(
                &output[packet.offset as usize..packet.offset as usize + 2],
                bytes
            );
        }
    }
}

struct BeforePackets<'a> {
    bytes: &'a [u8],
    reads: &'a std::cell::Cell<usize>,
    limit: usize,
}
impl coreav_isobmff::Source for BeforePackets<'_> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        Ok(self.bytes.len() as u64)
    }
    fn read_exact_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<(), coreav_isobmff::Error> {
        self.reads.set(self.reads.get() + 1);
        assert!(
            self.reads.get() <= self.limit,
            "packet traversal happened before the metadata refusal"
        );
        coreav_isobmff::Source::read_exact_at(&mut SliceSource::new(self.bytes), offset, buffer)
    }
}

#[test]
fn repeated_track_metadata_is_refused_before_packet_traversal() {
    let input = mkv::file(
        "matroska",
        &[
            mkv::info(None),
            mkv::el(
                mkv::TRACKS,
                &mkv::video_track(
                    1,
                    "V_VP9",
                    320,
                    240,
                    &mkv::cat(&[
                        mkv::string(0x536e, &"x".repeat(4096)),
                        mkv::uint(0x23_E383, 40_000_000),
                    ]),
                ),
            ),
            mkv::cluster(0, &[mkv::simple_block(1, 0, true, &mkv::VP9_KEY_FRAME)]),
        ],
    );
    let reads = std::cell::Cell::new(0);
    let mut reference = BeforePackets {
        bytes: &input,
        reads: &reads,
        limit: usize::MAX,
    };
    coreav_mkv::probe(
        &mut reference,
        &coreav_mkv::Limits::default(),
        &Allowlist::any(),
    )
    .unwrap();
    let probe_reads = reads.get();
    reads.set(0);
    let mut selection = options();
    selection.matroska_source = true;
    selection.streams = Some(vec![0; 32]);
    let limits = coreav_mkv::Limits {
        max_retained_bytes: 16 * 1024,
        ..Default::default()
    };
    let result = write_output(
        BeforePackets {
            bytes: &input,
            reads: &reads,
            limit: probe_reads,
        },
        &selection,
        &Limits::default(),
        &limits,
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        Vec::new(),
    );
    assert!(matches!(
        result,
        Err(coreav_mkv::Error::LimitExceeded {
            limit: coreav_mkv::LimitKind::RetainedBytes,
            ..
        })
    ));
    let accepted = coreav_mkv::Limits {
        max_retained_bytes: 256 * 1024,
        ..limits
    };
    write_output(
        SliceSource::new(&input),
        &selection,
        &Limits::default(),
        &accepted,
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        Vec::new(),
    )
    .unwrap();
}

#[test]
fn iso_duplicate_headers_obey_the_same_retained_metadata_budget() {
    let input = common::movie(&common::Spec {
        elst: None,
        ctts: Some(Vec::new()),
        ..Default::default()
    });
    let mut selection = options();
    selection.streams = Some(vec![0; 32]);
    let limits = coreav_mkv::Limits {
        max_retained_bytes: 1024,
        ..Default::default()
    };
    let result = write_output(
        SliceSource::new(&input),
        &selection,
        &Limits::default(),
        &limits,
        Replacements::<SliceSource<'_>> {
            video: None,
            audio: None,
        },
        Vec::new(),
    );
    assert!(matches!(
        result,
        Err(coreav_mkv::Error::LimitExceeded {
            limit: coreav_mkv::LimitKind::RetainedBytes,
            ..
        })
    ));
}

#[test]
fn copied_audio_preflight_matches_the_writer_refusal() {
    let sowt = common::av_movie(b"sowt");
    let early = copied_audio(&mut SliceSource::new(&sowt), &[1]);
    let late = copy(&sowt);
    match (early, late) {
        (
            Err(coreav_mkv::Error::Unsupported { reason: early }),
            Err(coreav_mkv::Error::Unsupported { reason: late }),
        ) => {
            assert_eq!(early, late);
            assert_eq!(early, "an ISO codec without a Matroska mapping");
        }
        (early, late) => panic!("expected the same unsupported refusal, got {early:?} / {late:?}"),
    }
    let aac = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    assert!(copied_audio(&mut SliceSource::new(&aac), &[0]).is_ok());
}

#[test]
fn an_output_of_too_many_packets_is_refused_before_it_is_encoded() {
    let audio = movies::movie(&[movies::aac_audio(4, Vec::new())]);
    let limits = coreav_mkv::Limits {
        max_block_work: 6,
        ..Default::default()
    };
    let fits = |streams: Vec<usize>, encoded| {
        let options = OutputOptions {
            streams: Some(streams),
            ..options()
        };
        let mut source = SliceSource::new(&audio);
        packets_fit(
            &mut source,
            &options,
            &[encoded],
            &Limits::default(),
            &limits,
        )
    };
    assert!(fits(vec![0], 2).is_ok());
    assert!(fits(Vec::new(), 6).is_ok());
    for result in [fits(vec![0], 3), fits(Vec::new(), 7)] {
        assert!(matches!(
            result,
            Err(coreav_mkv::Error::LimitExceeded { .. })
        ));
    }
}

#[test]
fn unrepresentable_sampling_frequencies_are_refused_instead_of_changed() {
    for (rate, output) in [(24_000.5, None), (24_000.0, Some(48_000.0))] {
        let mut audio = mkv::cat(&[
            mkv::float(0xb5, rate),
            mkv::uint(0x9f, 1),
            mkv::uint(0x6264, 16),
        ]);
        if let Some(output) = output {
            audio.extend(mkv::float(0x78b5, output));
        }
        let track = mkv::el(
            mkv::TRACK_ENTRY,
            &mkv::cat(&[
                mkv::uint(0xd7, 1),
                mkv::uint(0x73c5, 1),
                mkv::uint(0x83, 2),
                mkv::string(0x86, "A_PCM/INT/LIT"),
                mkv::el(0xe1, &audio),
            ]),
        );
        let input = mkv::file(
            "matroska",
            &[
                mkv::info(None),
                mkv::el(mkv::TRACKS, &track),
                mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[0, 1])]),
            ],
        );
        let mut selection = options();
        selection.matroska_source = true;
        assert!(
            matches!(write_output(SliceSource::new(&input),&selection,&Limits::default(),&coreav_mkv::Limits::default(),Replacements::<SliceSource<'_>>{video:None,audio:None},Vec::new()),Err(coreav_mkv::Error::Unsupported{reason}) if reason.contains("sampling frequency"))
        );
    }
}

#[test]
fn a_failed_header_walk_for_the_scan_type_is_not_repeated() {
    // FlagInterlaced 2: progressive.
    let video = [(0xB0, 320), (0xBA, 240), (0x9A, 2)].map(|(id, value)| mkv::uint(id, value));
    let track = [
        mkv::uint(0xD7, 1),
        mkv::uint(0x73C5, 1),
        mkv::uint(0x83, 1),
        mkv::string(0x86, "V_VP9"),
        mkv::el(0xE0, &mkv::cat(&video)),
    ];
    let track = mkv::el(mkv::TRACK_ENTRY, &mkv::cat(&track));
    let frame = mkv::simple_block(1, 0, true, &mkv::VP9_KEY_FRAME);
    let children = [
        mkv::info(None),
        mkv::el(mkv::TRACKS, &track),
        mkv::cluster(0, &[frame]),
    ];
    let source = mkv::file("matroska", &children);
    let mut input = Vec::new();
    coreav_isobmff_write::remux_matroska(
        SliceSource::new(&source),
        &coreav_mkv::Limits::default(),
        &Limits::default(),
        &Allowlist::any(),
        &coreav_isobmff_write::MatroskaRemuxOptions::default(),
        &mut input,
    )
    .unwrap();
    let mut selection = options();
    selection.streams = Some(vec![0; 32]);
    let copy = |max_total_boxes| {
        let reads = std::cell::Cell::new(0);
        let mut output = Vec::new();
        let counted = BeforePackets {
            bytes: &input,
            reads: &reads,
            limit: usize::MAX,
        };
        let limits = Limits {
            max_total_boxes,
            ..Limits::default()
        };
        let written = write_output(
            counted,
            &selection,
            &limits,
            &coreav_mkv::Limits::default(),
            Replacements::<SliceSource<'_>> {
                video: None,
                audio: None,
            },
            &mut output,
        );
        let tracks = written.ok().map(|_| probe(&output).tracks)?;
        let flags: Vec<_> = tracks
            .iter()
            .map(|track| track.video.as_ref().unwrap().interlaced)
            .collect();
        Some((reads.get(), flags))
    };
    let (whole, stated) = copy(Limits::default().max_total_boxes).unwrap();
    assert_eq!(stated, [2; 32]);
    // The walk also counts the boxes of the sample entry, so the least limit
    // that reads the movie stops it.
    let (stopped, stated) = (1..200).find_map(copy).unwrap();
    assert_eq!(stated, [0; 32]);
    assert!(stopped <= whole, "{stopped} reads against {whole}");
}
