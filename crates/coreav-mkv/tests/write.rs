//! Packet-only output, read back through the public probe, packet and seek APIs.
#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use coreav_counting_alloc::{CountingAllocator, measure, report};
use coreav_mkv::write::{
    Chapter, CodecId, Display, Flags, Media, Metadata, Options, Packet, Tag, Target, Track,
    duration_tag, plan, plan_with_metadata, source_tags,
};
use coreav_mkv::{
    Allowlist, DocType, Error, IndexSource, Limits, SliceSource, probe, probe_with_metadata,
};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn video(codec: CodecId) -> Track {
    Track {
        codec,
        private: if codec == CodecId::H264 {
            vec![1, 66, 0, 30, 255, 224, 0]
        } else {
            Vec::new()
        },
        media: Media::Video {
            width: 64,
            height: 48,
            display: Display::Pixels(80, 48),
            pose: Default::default(),
            colour: coreav_isobmff::Color::default(),
            interlaced: 0,
            field_order: 2,
        },
        default_duration_ns: Some(40_000_000),
        codec_delay_ns: 0,
        seek_pre_roll_ns: 0,
        language: "und".to_owned(),
        name: Some("Video".to_owned()),
        flags: Flags::default(),
    }
}

fn opus() -> Track {
    let mut private = b"OpusHead".to_vec();
    private.extend([1, 2]);
    private.extend(312u16.to_le_bytes());
    private.extend(48_000u32.to_le_bytes());
    private.extend([0, 0, 0]);
    Track {
        codec: CodecId::Opus,
        private,
        media: Media::Audio {
            sample_rate: 48_000,
            channels: 2,
            bit_depth: None,
        },
        default_duration_ns: None,
        codec_delay_ns: 6_500_000,
        seek_pre_roll_ns: 80_000_000,
        language: "eng".to_owned(),
        name: None,
        flags: Flags::default(),
    }
}

fn packet(track: usize, pts_ns: i64, keyframe: bool) -> Packet {
    Packet {
        track,
        pts_ns,
        duration_ns: Some(40_000_000),
        size: 3,
        keyframe,
        invisible: false,
        discard_padding_ns: None,
    }
}

fn output(tracks: &[Track], packets: &[Packet], options: Options) -> Vec<u8> {
    let layout = plan(tracks, packets, options, &Limits::default()).unwrap();
    let mut bytes = Vec::new();
    let size = layout
        .write(&mut bytes, |index, out| {
            out.write_all(&[index as u8, 42, 99])
                .map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    assert_eq!(size, layout.bytes());
    assert_eq!(bytes.len() as u64, size);
    bytes
}

#[test]
fn video_colour_is_explicit_bounded_and_keeps_the_stored_code_points() {
    use coreav_isobmff::Color;
    for colour in [
        Color::default(),
        Color {
            full_range: Some(false),
            ..Color::default()
        },
        Color {
            primaries: Some(9),
            transfer: Some(16),
            matrix: Some(1),
            full_range: Some(true),
        },
    ] {
        let mut track = video(CodecId::H264);
        if let Media::Video { colour: c, .. } = &mut track.media {
            *c = colour;
        }
        let packets = [packet(0, 0, true)];
        let data = output(&[track.clone()], &packets, Options::default());
        let segment = probe(
            SliceSource::new(&data),
            &Limits::default(),
            &Allowlist::any(),
        )
        .unwrap();
        assert_eq!(segment.tracks[0].colour, colour);
        assert_eq!(
            data.windows(2).any(|b| b == [0x55, 0xb0]),
            colour != Color::default()
        );
        if let Some(full) = colour.full_range {
            assert!(
                data.windows(4)
                    .any(|b| b == [0x55, 0xb9, 0x81, if full { 2 } else { 1 }])
            );
        }
        if colour.primaries.is_some() {
            for bytes in [
                [0x55, 0xb1, 0x81, 1],
                [0x55, 0xba, 0x81, 16],
                [0x55, 0xbb, 0x81, 9],
            ] {
                assert!(data.windows(4).any(|b| b == bytes));
            }
        }
        let retained = track.private.len() as u64
            + track.language.len() as u64
            + track.name.as_ref().map_or(0, |s| s.len() as u64)
            + 256;
        let limits = Limits {
            max_retained_bytes: retained,
            ..Limits::default()
        };
        assert!(plan(&[track.clone()], &packets, Options::default(), &limits).is_ok());
        assert!(
            plan(
                &[track],
                &packets,
                Options::default(),
                &Limits {
                    max_retained_bytes: retained - 1,
                    ..limits
                }
            )
            .is_err()
        );
    }
    for colour in [
        Color {
            matrix: Some(3),
            ..Color::default()
        },
        Color {
            transfer: Some(0),
            ..Color::default()
        },
        Color {
            primaries: Some(13),
            ..Color::default()
        },
    ] {
        let mut track = video(CodecId::H264);
        if let Media::Video { colour: c, .. } = &mut track.media {
            *c = colour;
        }
        assert!(
            plan(
                &[track],
                &[packet(0, 0, true)],
                Options::default(),
                &Limits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn ffv1_initialization_is_required_and_never_admitted_by_webm() {
    let mut track = video(CodecId::Ffv1);
    let packets = [packet(0, 0, true)];
    assert!(
        plan(
            std::slice::from_ref(&track),
            &packets,
            Options::default(),
            &Limits::default()
        )
        .is_err()
    );
    track.private = vec![1, 2, 3, 4];
    let bytes = output(std::slice::from_ref(&track), &packets, Options::default());
    let segment = probe(
        SliceSource::new(&bytes),
        &Limits::default(),
        &Allowlist::any(),
    )
    .unwrap();
    assert_eq!(segment.tracks[0].codec, coreav_mkv::Codec::Ffv1);
    assert_eq!(
        segment.tracks[0].codec_private.as_ref(),
        Some(&track.private)
    );
    assert!(
        plan(
            &[track],
            &packets,
            Options {
                doc_type: DocType::Webm,
                ..Options::default()
            },
            &Limits::default()
        )
        .is_err()
    );
}

#[test]
fn video_scan_declarations_round_trip_and_invalid_values_are_refused() {
    for (interlaced, field_order) in [
        (0, 2),
        (2, 2),
        (1, 0),
        (1, 1),
        (1, 2),
        (1, 6),
        (1, 9),
        (1, 14),
        (2, 14),
    ] {
        let mut track = video(CodecId::Vp9);
        if let Media::Video {
            interlaced: i,
            field_order: f,
            ..
        } = &mut track.media
        {
            *i = interlaced;
            *f = field_order;
        }
        let data = output(&[track], &[packet(0, 0, true)], Options::default());
        let segment = probe(
            SliceSource::new(&data),
            &Limits::default(),
            &Allowlist::any(),
        )
        .unwrap();
        let v = segment.tracks[0].video.as_ref().unwrap();
        assert_eq!(
            (v.interlaced, v.field_order),
            (u64::from(interlaced), u64::from(field_order))
        );
        if interlaced != 0 {
            assert!(data.windows(3).any(|b| b == [0x9a, 0x81, interlaced]));
        }
    }
    for (interlaced, field_order) in [(3, 2), (1, 3), (1, 15)] {
        let mut track = video(CodecId::Vp9);
        if let Media::Video {
            interlaced: i,
            field_order: f,
            ..
        } = &mut track.media
        {
            *i = interlaced;
            *f = field_order;
        }
        assert!(
            plan(
                &[track],
                &[packet(0, 0, true)],
                Options::default(),
                &Limits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn webm_states_a_display_size_in_pixels_only() {
    for (shown, stated, webm) in [
        (Display::Encoded, (None, None, 0), true),
        (Display::Pixels(80, 48), (Some(80), Some(48), 0), true),
        (Display::Centimetres(5, 3), (Some(5), Some(3), 1), false),
        (Display::Inches(5, 3), (Some(5), Some(3), 2), false),
        (Display::Ratio(5, 3), (Some(5), Some(3), 3), false),
        (Display::Unknown, (None, None, 4), false),
    ] {
        let mut track = video(CodecId::Vp9);
        if let Media::Video { display, .. } = &mut track.media {
            *display = shown;
        }
        let tracks = [track];
        let packets = [packet(0, 0, true)];
        let data = output(&tracks, &packets, Options::default());
        let segment = probe(
            SliceSource::new(&data),
            &Limits::default(),
            &Allowlist::any(),
        )
        .unwrap();
        let v = segment.tracks[0].video.as_ref().unwrap();
        assert_eq!(
            (v.display_width, v.display_height, v.display_unit),
            stated,
            "{shown:?}"
        );
        let options = Options {
            doc_type: DocType::Webm,
            ..Options::default()
        };
        let planned = plan(&tracks, &packets, options, &Limits::default());
        assert_eq!(planned.is_ok(), webm, "{shown:?}");
    }
}

#[test]
fn a_pose_is_written_where_it_turns_the_picture() {
    let turned = |yaw, roll| {
        let mut track = video(CodecId::H264);
        if let Media::Video { pose, .. } = &mut track.media {
            *pose = coreav_mkv::write::Pose { yaw, roll };
        }
        [track]
    };
    let packets = [packet(0, 0, true)];
    for (yaw, roll) in [(0.0, 0.0), (180.0, 0.0), (0.0, -90.0), (180.0, 29.5)] {
        let data = output(&turned(yaw, roll), &packets, Options::default());
        let segment = probe(
            SliceSource::new(&data),
            &Limits::default(),
            &Allowlist::any(),
        )
        .unwrap();
        let v = segment.tracks[0].video.as_ref().unwrap();
        assert_eq!(v.pose, [yaw, 0.0, roll]);
        assert_eq!(v.projection_present, yaw != 0.0 || roll != 0.0);
    }
    for (yaw, roll) in [(180.5, 0.0), (0.0, -181.0), (f64::NAN, 0.0)] {
        assert!(
            plan(
                &turned(yaw, roll),
                &packets,
                Options::default(),
                &Limits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn presentation_times_and_payloads_keep_decode_order() {
    let packets = [
        packet(0, 0, true),
        packet(0, 120_000_000, false),
        packet(0, 40_000_000, false),
        packet(0, 80_000_000, false),
        packet(0, 160_000_000, true),
    ];
    let data = output(&[video(CodecId::H264)], &packets, Options::default());
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    assert!(segment.warnings.is_empty(), "{:?}", segment.warnings);
    assert_eq!(segment.doc_type_version, 4);
    assert_eq!(segment.timestamp_scale, 1_000_000);
    assert_eq!(segment.duration, Some(200.0));
    assert_eq!(segment.tracks[0].default_duration, Some(40_000_000));
    assert_eq!(
        segment.tracks[0].video.as_ref().unwrap().display_aspect(),
        Some((80, 48))
    );
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        listed.iter().map(|p| p.pts.unwrap()).collect::<Vec<_>>(),
        [0, 120, 40, 80, 160]
    );
    for (i, packet) in listed.iter().enumerate() {
        assert_eq!(
            &data[packet.offset as usize..(packet.offset + packet.stored_size) as usize],
            &[i as u8, 42, 99]
        );
        assert_eq!(packet.keyframe, i == 0 || i == 4);
    }
    let index = segment.index(SliceSource::new(&data), &limits).unwrap();
    assert_eq!(index.source, IndexSource::Cues);
    assert!(index.warnings.is_empty());
    assert_eq!(
        index.points.iter().map(|p| p.time).collect::<Vec<_>>(),
        [0, 160]
    );
    assert!(segment.cues.unwrap() < segment.first_cluster.unwrap());
    for point in index.points {
        let first = segment
            .packets_from(SliceSource::new(&data), &limits, point.cluster)
            .next()
            .unwrap()
            .unwrap();
        assert!(first.keyframe);
        assert_eq!(first.pts, Some(point.time as i64));
    }
}

#[test]
fn opus_delay_and_both_padding_signs_roundtrip() {
    let mut packets = [packet(0, -6_500_000, true), packet(0, 13_500_000, true)];
    for packet in &mut packets {
        packet.duration_ns = Some(20_000_000);
    }
    packets[0].discard_padding_ns = Some(-1_000_000);
    packets[1].discard_padding_ns = Some(5_000_000);
    let data = output(
        &[opus()],
        &packets,
        Options {
            doc_type: DocType::Webm,
            timestamp_scale_ns: 1_000,
        },
    );
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    assert_eq!(segment.doc_type, DocType::Webm);
    assert_eq!(segment.tracks[0].codec_delay, 6_500_000);
    assert_eq!(segment.tracks[0].seek_pre_roll, 80_000_000);
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        listed.iter().map(|p| p.pts.unwrap()).collect::<Vec<_>>(),
        [-6500, 13500]
    );
    assert_eq!(
        listed.iter().map(|p| p.block_timestamp).collect::<Vec<_>>(),
        [0, 20000]
    );
    assert_eq!(listed[0].discard_padding, Some(-1_000_000));
    assert_eq!(listed[1].discard_padding, Some(5_000_000));
    assert_eq!(listed[1].block_duration, Some(15000));
    assert!(listed.iter().all(|p| p.keyframe));
}

#[test]
fn a_remainder_shorter_than_half_a_tick_keeps_its_exact_trim() {
    let mut last = packet(0, 0, true);
    last.duration_ns = Some(20_000_000);
    last.discard_padding_ns = Some(19_791_667);
    let data = output(&[opus()], &[last], Options::default());
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    // RFC 9559 5.1.3.5.3: a track with a DefaultDuration needs the element.
    assert_eq!(listed[0].block_duration, Some(0));
    assert_eq!(listed[0].discard_padding, Some(19_791_667));

    last.duration_ns = Some(400_000);
    last.discard_padding_ns = None;
    assert!(plan(&[opus()], &[last], Options::default(), &limits).is_err());
}

#[test]
fn source_tags_take_matroska_names_and_languages() {
    let source: Vec<_> = [
        ("title", "Name"),
        ("track", "3/7"),
        ("performer", "P"),
        ("album artist", "A"),
        ("comment-fra", "C"),
        ("token-xyz", "X"),
        ("title-eng", "T"),
        ("encoder", "E"),
        ("note-xy", "N\0rest"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .to_vec();
    let (title, tags) = source_tags(Target::Track(0), &source, &["ENCODER"]);
    assert_eq!(title.as_deref(), Some("Name"));
    let tracks = [opus()];
    let metadata = Metadata {
        title,
        tags: [tags, vec![duration_tag(0, 3_723_004)]].concat(),
        chapters: Vec::new(),
        duration_ns: None,
    };
    let limits = Limits::default();
    let packets = [packet(0, 0, true)];
    let layout =
        plan_with_metadata(&tracks, &packets, Options::default(), &metadata, &limits).unwrap();
    let mut data = Vec::new();
    layout
        .write(&mut data, |_, out| {
            out.write_all(&[1, 2, 3]).map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    let segment = probe_with_metadata(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    let read: Vec<_> = segment.tags[0]
        .simple_tags
        .iter()
        .map(|t| {
            let text = t.string.as_deref().unwrap();
            (t.name.as_str(), t.language.as_deref(), text)
        })
        .collect();
    assert_eq!(
        read,
        [
            ("PART_NUMBER", None, "3/7"),
            ("LEAD_PERFORMER", None, "P"),
            ("ALBUM_ARTIST", None, "A"),
            ("COMMENT", Some("fre"), "C"),
            ("TOKEN-XYZ", None, "X"),
            ("TITLE", Some("eng"), "T"),
            ("NOTE-XY", None, "N"),
            ("DURATION", None, "01:02:03.004000000"),
        ]
    );
}

#[test]
fn title_tags_and_duration_describe_the_file_and_its_tracks() {
    let tag = |target, name: &str, value: &str| Tag {
        target,
        name: name.to_owned(),
        language: None,
        value: value.to_owned(),
    };
    let tracks = [video(CodecId::Vp9), opus()];
    let packets = [packet(0, 0, true), packet(1, 0, true)];
    let mut metadata = Metadata {
        title: Some("Títle".to_owned()),
        tags: vec![
            tag(Target::Track(1), "ENCODER", "e"),
            tag(Target::File, "DATE", "2020"),
            tag(Target::Track(1), "COMMENT", ""),
        ],
        chapters: Vec::new(),
        duration_ns: Some(47_000_000),
    };
    let limits = Limits::default();
    let layout =
        plan_with_metadata(&tracks, &packets, Options::default(), &metadata, &limits).unwrap();
    let mut data = Vec::new();
    let size = layout
        .write(&mut data, |_, out| {
            out.write_all(&[1, 2, 3]).map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    assert_eq!((size, layout.bytes()), (data.len() as u64, size));
    let segment = probe_with_metadata(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    assert!(segment.warnings.is_empty(), "{:?}", segment.warnings);
    assert_eq!(segment.title.as_deref(), Some("Títle"));
    assert_eq!(segment.duration_ns(), Some(47_000_000));
    let read: Vec<_> = segment
        .tags
        .iter()
        .map(|t| {
            let simple = t.simple_tags.iter();
            let pairs: Vec<_> = simple
                .map(|s| (s.name.as_str(), s.string.as_deref()))
                .collect();
            (t.track_uids.clone(), pairs)
        })
        .collect();
    assert_eq!(
        read,
        [
            (vec![], vec![("DATE", Some("2020"))]),
            (
                vec![segment.tracks[1].uid.unwrap()],
                vec![("ENCODER", Some("e")), ("COMMENT", Some(""))]
            ),
        ]
    );
    assert_eq!(segment.packets(SliceSource::new(&data), &limits).count(), 2);

    let refused = |metadata: &Metadata, limits: &Limits| {
        plan_with_metadata(&tracks, &packets, Options::default(), metadata, limits).is_err()
    };
    let small = Limits {
        max_retained_bytes: 1_000,
        ..limits
    };
    metadata.tags[0].value = "x".repeat(1_000);
    assert!(!refused(&metadata, &limits));
    assert!(
        refused(&metadata, &small),
        "tags count as retained metadata"
    );
    let element = Limits {
        max_element_bytes: 1_020,
        ..limits
    };
    assert!(refused(&metadata, &element), "a reader skips a larger Tag");
    metadata.tags[0].value.truncate(500);
    assert!(!refused(&metadata, &element));
    metadata.tags[2].value = "x".repeat(500);
    assert!(refused(&metadata, &element), "tags of a track share a Tag");
    metadata.tags[0].target = Target::Track(2);
    assert!(refused(&metadata, &limits), "a tag of no track");
    metadata.tags[0].target = Target::File;
    metadata.title = Some("a\0b".to_owned());
    assert!(refused(&metadata, &limits), "NUL");
}

#[test]
fn variable_durations_do_not_turn_inter_frames_into_keyframes() {
    let mut track = video(CodecId::H264);
    track.default_duration_ns = None;
    let packets = [packet(0, 0, true), packet(0, 60_000_000, false)];
    let data = output(&[track], &packets, Options::default());
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(listed[0].block_duration, Some(40));
    assert_eq!(listed[1].block_duration, Some(40));
    assert!(!listed[1].keyframe);
    assert_eq!(segment.tracks[0].default_duration, None);
}

#[test]
fn cluster_boundaries_keep_large_and_negative_relative_times() {
    let mut track = video(CodecId::Vp9);
    track.default_duration_ns = Some(1000);
    let mut packets = [
        packet(0, -1000, true),
        packet(0, 40_000_000, false),
        packet(0, 1_000_000, false),
    ];
    for p in &mut packets {
        p.duration_ns = Some(1000);
    }
    let data = output(
        &[track],
        &packets,
        Options {
            timestamp_scale_ns: 1000,
            ..Options::default()
        },
    );
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        listed.iter().map(|p| p.pts.unwrap()).collect::<Vec<_>>(),
        [-1, 40000, 1000]
    );
}

#[test]
fn a_still_image_does_not_hide_the_audio_from_the_index() {
    let audio = |second: i64| packet(1, second * 1_000_000_000, true);
    let packets = [packet(0, 0, true), audio(0), audio(3), audio(6), audio(12)];
    for (codec, times) in [
        (CodecId::Mjpeg, &[0, 6007, 12_007][..]),
        (CodecId::Png, &[0, 6007, 12_007]),
        (CodecId::Vp9, &[0]),
    ] {
        let mut image = video(codec);
        if codec == CodecId::Png {
            image.private = [&[40, 0, 0, 0][..], &[0; 12], b"MPNG", &[0; 20]].concat();
        }
        let data = output(&[image, opus()], &packets, Options::default());
        let limits = Limits::default();
        let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
        let index = segment.index(SliceSource::new(&data), &limits).unwrap();
        let indexed: Vec<_> = index.points.iter().map(|p| p.time).collect();
        assert_eq!(indexed, times, "{codec:?}");
    }
}

#[test]
fn webm_refuses_wrong_codecs_and_nonmonotonic_times() {
    for codec in [CodecId::H264, CodecId::Aac] {
        let track = if codec == CodecId::Aac {
            Track { codec, ..opus() }
        } else {
            video(codec)
        };
        assert!(
            plan(
                &[track],
                &[packet(0, 0, true)],
                Options {
                    doc_type: DocType::Webm,
                    ..Options::default()
                },
                &Limits::default()
            )
            .is_err()
        );
    }
    assert!(
        plan(
            &[video(CodecId::Vp9)],
            &[packet(0, 40_000_000, true), packet(0, 0, false)],
            Options {
                doc_type: DocType::Webm,
                ..Options::default()
            },
            &Limits::default()
        )
        .is_err()
    );
}

#[test]
fn metadata_limits_and_payload_lengths_are_enforced() {
    let tracks = [video(CodecId::Vp9)];
    let packets = [packet(0, 0, true)];
    for limits in [
        Limits {
            max_tracks: 0,
            ..Limits::default()
        },
        Limits {
            max_block_work: 0,
            ..Limits::default()
        },
        Limits {
            max_index_bytes: 0,
            ..Limits::default()
        },
        Limits {
            max_packet_bytes: 2,
            ..Limits::default()
        },
        Limits {
            max_retained_bytes: 0,
            ..Limits::default()
        },
    ] {
        assert!(matches!(
            plan(&tracks, &packets, Options::default(), &limits),
            Err(Error::LimitExceeded { .. })
        ));
    }
    let layout = plan(&tracks, &packets, Options::default(), &Limits::default()).unwrap();
    assert!(layout.write(Vec::new(), |_, _| Ok(())).is_err());
    assert!(
        layout
            .write(Vec::new(), |_, out| out
                .write_all(&[0; 4])
                .map_err(|e| Error::Io(e.kind())))
            .is_err()
    );
    assert!(
        layout
            .write(Vec::new(), |_, _| Err(Error::Io(std::io::ErrorKind::Other)))
            .is_err()
    );
}

#[test]
fn unknown_end_and_missing_keyframes_do_not_invent_metadata() {
    let mut track = video(CodecId::Vp9);
    track.default_duration_ns = None;
    let mut p = packet(0, 0, false);
    p.duration_ns = None;
    let data = output(&[track], &[p], Options::default());
    let segment = probe(
        SliceSource::new(&data),
        &Limits::default(),
        &Allowlist::any(),
    )
    .unwrap();
    assert_eq!(segment.duration, None);
    assert_eq!(segment.cues, None);
}

#[test]
fn nonpositive_presentation_ends_omit_duration_without_losing_packets() {
    for (pts_ns, padding) in [(-1_000_000, None), (0, Some(1_000_000))] {
        let mut track = video(CodecId::Vp9);
        track.default_duration_ns = None;
        let mut p = packet(0, pts_ns, true);
        p.duration_ns = Some(1_000_000);
        p.discard_padding_ns = padding;
        let data = output(&[track], &[p], Options::default());
        assert!(!data.windows(3).any(|b| b == [0x44, 0x89, 0x88]));
        let limits = Limits::default();
        let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
        assert_eq!(segment.duration, None);
        let packets: Vec<_> = segment
            .packets(SliceSource::new(&data), &limits)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].pts, Some(pts_ns / 1_000_000));
        assert_eq!(packets[0].discard_padding, padding);
    }
}

#[test]
fn seek_head_obeys_the_element_byte_limit() {
    let mut track = video(CodecId::Vp9);
    track.name = None;
    let tracks = [track];
    let packets = [packet(0, 0, true)];
    let limits = Limits {
        max_element_bytes: 60,
        ..Limits::default()
    };
    let without_cues = [Packet {
        keyframe: false,
        ..packets[0]
    }];
    assert!(plan(&tracks, &without_cues, Options::default(), &limits).is_ok());
    assert!(matches!(
        plan(&tracks, &packets, Options::default(), &limits),
        Err(Error::LimitExceeded {
            limit: coreav_mkv::LimitKind::ElementBytes,
            ..
        })
    ));
}

#[test]
fn multibyte_track_numbers_and_interleaved_tracks_roundtrip() {
    let tracks = vec![video(CodecId::Vp9); 128];
    let packets: Vec<_> = (0..128).rev().map(|track| packet(track, 0, true)).collect();
    let data = output(&tracks, &packets, Options::default());
    let limits = Limits::default();
    let segment = probe(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    assert_eq!(segment.tracks.len(), 128);
    let listed: Vec<_> = segment
        .packets(SliceSource::new(&data), &limits)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        listed.iter().map(|p| p.track).collect::<Vec<_>>(),
        (0..128).rev().collect::<Vec<_>>()
    );
    let index = segment.index(SliceSource::new(&data), &limits).unwrap();
    assert_eq!(index.points.len(), 128);
    assert!(index.warnings.is_empty());
}

#[test]
fn the_seek_head_points_at_every_element_after_it() {
    let metadata = Metadata {
        chapters: vec![Chapter {
            uid: 1,
            start_ns: 0,
            end_ns: 20_000_000,
            title: None,
        }],
        tags: vec![Tag {
            target: Target::Chapter(0),
            name: "ARTIST".to_owned(),
            language: None,
            value: "a".repeat(300),
        }],
        ..Metadata::default()
    };
    let (tracks, packets) = ([opus()], [packet(0, 0, true)]);
    let options = Options::default();
    let limits = Limits::default();
    let layout = plan_with_metadata(&tracks, &packets, options, &metadata, &limits).unwrap();
    let mut data = Vec::new();
    layout
        .write(&mut data, |_, out| {
            out.write_all(&[1, 2, 3]).map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    let find = |bytes: &[u8]| data.windows(bytes.len()).position(|w| w == bytes).unwrap();
    let start = find(&[0x11, 0x4D, 0x9B, 0x74]);
    for id in [
        [0x15, 0x49, 0xA9, 0x66],
        [0x16, 0x54, 0xAE, 0x6B],
        [0x10, 0x43, 0xA7, 0x70],
        [0x12, 0x54, 0xC3, 0x67],
        [0x1C, 0x53, 0xBB, 0x6B],
    ] {
        let seek = find(&[&[0x53, 0xAB, 0x84][..], &id, &[0x53, 0xAC, 0x88]].concat()) + 10;
        let position = u64::from_be_bytes(data[seek..seek + 8].try_into().unwrap());
        let at = start + usize::try_from(position).unwrap();
        assert_eq!(data[at..at + 4], id);
    }
}

/// A second copy of the finished tags would take twice their size.
#[test]
fn a_plan_holds_its_tags_once() {
    let chapters = 0..64u32;
    let value = "a".repeat(64 << 10);
    let total = chapters.len() * value.len();
    let metadata = Metadata {
        chapters: chapters
            .clone()
            .map(|n| Chapter {
                uid: u64::from(n) + 1,
                start_ns: u64::from(n),
                end_ns: u64::from(n) + 1,
                title: None,
            })
            .collect(),
        tags: chapters
            .map(|n| Tag {
                target: Target::Chapter(n as usize),
                name: "ARTIST".to_owned(),
                language: None,
                value: value.clone(),
            })
            .collect(),
        ..Metadata::default()
    };
    let (tracks, packets) = ([opus()], [packet(0, 0, true)]);
    let (options, limits) = (Options::default(), Limits::default());
    let (layout, counters) =
        measure(|| plan_with_metadata(&tracks, &packets, options, &metadata, &limits).unwrap());
    report("a_plan_holds_its_tags_once", &counters);
    assert!(layout.bytes() > total as u64);
    let peak = usize::try_from(counters.peak_bytes).unwrap();
    assert!(peak < total * 3 / 2, "{peak} bytes for {total} of tags");
}

#[test]
fn chapters_and_flags_are_read_back() {
    let chapter = |uid, start_ns, end_ns, title: Option<&str>| Chapter {
        uid,
        start_ns,
        end_ns,
        title: title.map(str::to_owned),
    };
    let mut commented = opus();
    commented.flags = Flags {
        default: false,
        forced: true,
        hearing_impaired: true,
        visual_impaired: true,
        original: Some(true),
        commentary: true,
    };
    let tracks = [opus(), commented];
    let packets = [packet(0, 0, true), packet(1, 0, true)];
    let metadata = |chapters| Metadata {
        chapters,
        tags: vec![Tag {
            target: Target::Chapter(1),
            name: "ARTIST".to_owned(),
            language: None,
            value: "a".to_owned(),
        }],
        ..Metadata::default()
    };
    let limits = Limits::default();
    let good = metadata(vec![
        chapter(u64::MAX, 0, 20_000_000, Some("Öne")),
        chapter(7, 20_000_000, 20_000_000, None),
    ]);
    let layout = plan_with_metadata(&tracks, &packets, Options::default(), &good, &limits).unwrap();
    let mut data = Vec::new();
    layout
        .write(&mut data, |_, out| {
            out.write_all(&[1, 2, 3]).map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    let segment = probe_with_metadata(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    assert!(segment.warnings.is_empty(), "{:?}", segment.warnings);
    let find = |bytes: &[u8]| data.windows(bytes.len()).position(|w| w == bytes).unwrap();
    let segment_start = find(&[0x11, 0x4D, 0x9B, 0x74]);
    let id = [0x10, 0x43, 0xA7, 0x70];
    let seek = find(&[&[0x53, 0xAB, 0x84][..], &id, &[0x53, 0xAC, 0x88]].concat()) + 10;
    let position = u64::from_be_bytes(data[seek..seek + 8].try_into().unwrap());
    let chapters = segment_start + usize::try_from(position).unwrap();
    assert_eq!(data[chapters..chapters + 4], id);
    let [edition] = segment.editions.as_slice() else {
        panic!("{:?}", segment.editions);
    };
    assert!(edition.default && !edition.hidden && !edition.ordered);
    let read: Vec<_> = edition
        .chapters
        .iter()
        .map(|c| (c.uid, c.start, c.end, c.displays.clone()))
        .collect();
    let und = |title: &str| vec![(title.to_owned(), vec!["und".to_owned()])];
    assert_eq!(
        read,
        [
            (Some(u64::MAX), Some(0), Some(20_000_000), und("Öne")),
            (Some(7), Some(20_000_000), Some(20_000_000), vec![]),
        ]
    );
    assert_eq!(segment.tags[0].chapter_uids, [7]);
    let flags = |t: &coreav_mkv::Track| {
        (
            [t.default, t.forced],
            [t.hearing_impaired, t.visual_impaired, t.commentary],
            t.original,
        )
    };
    assert_eq!(flags(&segment.tracks[0]), ([true, false], [false; 3], None));
    assert_eq!(
        flags(&segment.tracks[1]),
        ([false, true], [true; 3], Some(true))
    );

    let webm = Options {
        doc_type: DocType::Webm,
        ..Options::default()
    };
    let layout = plan_with_metadata(&tracks, &packets, webm, &good, &limits).unwrap();
    let mut data = Vec::new();
    layout
        .write(&mut data, |_, out| {
            out.write_all(&[1, 2, 3]).map_err(|e| Error::Io(e.kind()))
        })
        .unwrap();
    let segment = probe_with_metadata(SliceSource::new(&data), &limits, &Allowlist::any()).unwrap();
    let [edition] = segment.editions.as_slice() else {
        panic!("{:?}", segment.editions);
    };
    assert!(!edition.default && edition.chapters.len() == 2);
    assert_eq!(flags(&segment.tracks[1]), ([false, true], [false; 3], None));
    assert!(segment.tags.is_empty());
    // The four flags, TagChapterUID and EditionFlagDefault.
    for id in [0x55AB_u16, 0x55AC, 0x55AE, 0x55AF, 0x63C4, 0x45DB] {
        let id = id.to_be_bytes();
        assert!(!data.windows(2).any(|bytes| bytes == id), "{id:x?}");
    }

    for bad in [
        vec![chapter(1, 0, 1, None)],
        vec![chapter(1, 0, 1, None), chapter(1, 1, 2, None)],
        vec![chapter(1, 0, 1, None), chapter(0, 1, 2, None)],
        vec![chapter(1, 0, 1, None), chapter(2, 2, 1, None)],
        vec![chapter(1, 0, 1, None), chapter(2, 1, 2, Some("a\0"))],
        vec![
            chapter(1, 0, 1, None),
            chapter(2, 1, 2, Some(&"a".repeat(1 << 20))),
        ],
    ] {
        let metadata = metadata(bad);
        assert!(
            plan_with_metadata(&tracks, &packets, Options::default(), &metadata, &limits).is_err(),
            "{:?}",
            metadata.chapters.len()
        );
    }
}

#[test]
fn texts_with_the_replacement_character_are_counted() {
    let tag = |name: &str, value: &str| Tag {
        target: Target::File,
        name: name.to_owned(),
        language: None,
        value: value.to_owned(),
    };
    let bad = "Caf\u{fffd}";
    let mut metadata = Metadata {
        title: Some("Café".to_owned()),
        tags: vec![tag("ARTIST", "Café"), tag("MOOD", bad), tag(bad, bad)],
        ..Metadata::default()
    };
    let mut tracks = [video(CodecId::H264), opus()];
    let mut replaced = coreav_mkv::ReplacedTexts::default();
    assert_eq!(metadata.replaced_texts(&tracks, &replaced), 0);
    replaced.insert(bad);
    assert_eq!(metadata.replaced_texts(&tracks, &replaced), 2);
    metadata.title = Some(bad.to_owned());
    assert_eq!(metadata.replaced_texts(&tracks, &replaced), 3);
    tracks[0].name = Some(bad.to_owned());
    assert_eq!(metadata.replaced_texts(&tracks, &replaced), 4);
    metadata.chapters = vec![Chapter {
        uid: 1,
        start_ns: 0,
        end_ns: 1,
        title: Some(bad.to_owned()),
    }];
    assert_eq!(metadata.replaced_texts(&tracks, &replaced), 5);
}
