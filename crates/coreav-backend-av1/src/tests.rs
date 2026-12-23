#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use coreav_decode::{
    Backend, Codec, CodecConfig, ConfigKind, Decoder, ErrorKind, Limits, Packet, Policy,
    StreamConfig, Support,
};
use coreav_frame::{ColorInfo, Frame, PixelFormat};

use super::{NativeAv1, NativeOptions};

/// A temporal delimiter.
const TD: [u8; 2] = [0x12, 0x00];
/// A sequence header for a 64x48 8-bit 4:2:0 still picture.
const SEQUENCE: [u8; 8] = [0x0a, 0x06, 0x18, 0x15, 0x7f, 0xbc, 0x00, 0x08];
/// Its key frame: a frame OBU with one tile.
const FRAME: [u8; 8] = [0x32, 0x06, 0x12, 0x00, 0x00, 0x00, 0x00, 0x32];

fn unit() -> Vec<u8> {
    [TD.as_slice(), &SEQUENCE, &FRAME].concat()
}

fn packet(data: &[u8], pts: i64) -> Packet<'_> {
    Packet {
        data,
        pts: Some(pts),
        dts: None,
        keyframe: true,
        discard: false,
    }
}

fn open_with(stream: &StreamConfig, limits: &Limits) -> Result<Box<dyn Decoder>, ErrorKind> {
    coreav_decode::open(stream, &Policy::default(), limits, &[&NativeAv1::new()])
        .map(|opened| opened.decoder)
        .map_err(|e| e.kind)
}

fn open(limits: &Limits) -> Box<dyn Decoder> {
    open_with(&StreamConfig::new(Codec::Av1), limits).unwrap()
}

fn av1c(obus: &[u8]) -> StreamConfig {
    StreamConfig {
        config: Some(CodecConfig {
            kind: ConfigKind::Av1c,
            data: [&[0x81, 0x00, 0x0c, 0x00], obus].concat(),
        }),
        ..StreamConfig::new(Codec::Av1)
    }
}

fn check_still(frame: &Frame, pts: i64) {
    assert_eq!(frame.pts, Some(pts));
    let picture = frame.to_cpu().unwrap();
    assert_eq!((picture.width(), picture.height()), (64, 48));
    assert_eq!(picture.format(), PixelFormat::YUV420P);
    let sizes: Vec<usize> = picture.planes().iter().map(|p| p.data().len()).collect();
    assert_eq!(sizes, [64 * 48, 32 * 24, 32 * 24]);
}

#[test]
fn a_temporal_unit_gives_out_its_shown_frame_with_the_packet_pts() {
    let mut decoder = open(&Limits::default());
    decoder.send_packet(&packet(&unit(), 7)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 7);
    assert!(decoder.receive_frame().unwrap().is_none());
    decoder.send_packet(&packet(&FRAME, 8)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 8);
    decoder.send_eof().unwrap();
    assert!(decoder.receive_frame().unwrap().is_none());
    assert!(decoder.send_packet(&packet(&FRAME, 9)).is_err());
}

#[test]
fn the_record_supplies_a_sequence_header_and_a_bad_record_is_left_to_the_samples() {
    const PADDING: [u8; 3] = [0x7a, 0x01, 0x80];
    for record in [
        SEQUENCE.to_vec(),
        [SEQUENCE.as_slice(), &PADDING].concat(),
        [SEQUENCE.as_slice(), &FRAME].concat(),
        [FRAME.as_slice(), &PADDING, &SEQUENCE].concat(),
    ] {
        let mut decoder = open_with(&av1c(&record), &Limits::default()).unwrap();
        decoder.send_packet(&packet(&FRAME, 0)).unwrap();
        check_still(&decoder.receive_frame().unwrap().unwrap(), 0);
        assert!(decoder.receive_frame().unwrap().is_none());
    }

    let mut decoder = open_with(&av1c(&[0xff, 0xff]), &Limits::default()).unwrap();
    decoder.send_packet(&packet(&unit(), 0)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 0);
}

#[test]
fn only_av1_with_no_record_or_a_valid_av1c_is_supported() {
    let backend = NativeAv1::new();
    let supports = |stream: &StreamConfig| backend.supports(stream, &stream.traits());
    assert_eq!(supports(&StreamConfig::new(Codec::Av1)), Support::Yes);
    assert_eq!(supports(&av1c(&SEQUENCE)), Support::Yes);
    assert!(matches!(
        supports(&StreamConfig::new(Codec::Vp9)),
        Support::No(_)
    ));
    for (kind, data) in [
        (ConfigKind::Av1c, vec![0x01, 0x00, 0x0c, 0x00]),
        (ConfigKind::Av1c, vec![0x81, 0x00, 0x0c]),
        (ConfigKind::Vpcc, vec![0x81, 0x00, 0x0c, 0x00]),
    ] {
        let stream = StreamConfig {
            config: Some(CodecConfig { kind, data }),
            ..StreamConfig::new(Codec::Av1)
        };
        assert!(matches!(supports(&stream), Support::No(_)));
        assert!(backend.open(&stream, &Limits::default()).is_err());
    }
}

#[test]
fn a_discarded_unit_is_decoded_without_output() {
    let mut decoder = open(&Limits::default());
    decoder
        .send_packet(&Packet {
            discard: true,
            ..packet(&unit(), 0)
        })
        .unwrap();
    assert!(decoder.receive_frame().unwrap().is_none());
    decoder.send_packet(&packet(&FRAME, 1)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 1);
}

#[test]
fn a_failed_packet_ends_the_session_and_drops_pending_frames() {
    let mut decoder = open(&Limits::default());
    decoder.send_packet(&packet(&unit(), 0)).unwrap();
    let error = decoder.send_packet(&packet(&[0xff, 0x00], 1)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidData);
    assert!(decoder.receive_frame().is_err());
    assert!(decoder.send_packet(&packet(&unit(), 2)).is_err());
    assert!(decoder.send_eof().is_err());
}

#[test]
fn keyframes_only_still_decodes_key_frames() {
    let backend = NativeAv1::with_options(NativeOptions {
        keyframes_only: true,
    });
    let mut decoder = backend
        .open(&StreamConfig::new(Codec::Av1), &Limits::default())
        .unwrap();
    decoder.send_packet(&packet(&unit(), 3)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 3);
}

const STILL_BYTES: u64 = 64 * 48 * 3 / 2;

#[test]
fn every_boundary_limit_is_checked() {
    let refused = |limits: Limits, stream: StreamConfig| open_with(&stream, &limits).err();
    let declared = StreamConfig {
        width: Some(65),
        height: Some(48),
        ..StreamConfig::new(Codec::Av1)
    };
    let narrow = Limits {
        max_width: 64,
        ..Limits::default()
    };
    assert_eq!(refused(narrow.clone(), declared), Some(ErrorKind::Limit));
    let exact = Limits {
        max_frame_bytes: STILL_BYTES,
        ..Limits::default()
    };
    let sized = StreamConfig {
        width: Some(64),
        height: Some(48),
        ..StreamConfig::new(Codec::Av1)
    };
    let mut decoder = open_with(&sized, &exact).unwrap();
    decoder.send_packet(&packet(&unit(), 0)).unwrap();
    check_still(&decoder.receive_frame().unwrap().unwrap(), 0);
    let slots = Limits {
        max_reference_frames: 7,
        ..Limits::default()
    };
    assert_eq!(
        refused(slots, StreamConfig::new(Codec::Av1)),
        Some(ErrorKind::Limit)
    );

    let send = |limits: Limits, units: usize| {
        let mut decoder = open(&limits);
        (0..units)
            .map(|i| {
                decoder
                    .send_packet(&packet(&unit(), i as i64))
                    .map_err(|e| e.kind)
            })
            .collect::<Result<Vec<()>, ErrorKind>>()
            .err()
    };
    assert_eq!(send(narrow, 1), None);
    for limits in [
        Limits {
            max_width: 63,
            ..Limits::default()
        },
        Limits {
            max_frame_bytes: STILL_BYTES - 1,
            ..Limits::default()
        },
        Limits {
            max_packet_bytes: unit().len() as u64 - 1,
            ..Limits::default()
        },
        Limits {
            max_memory_bytes: STILL_BYTES,
            ..Limits::default()
        },
    ] {
        assert_eq!(send(limits, 1), Some(ErrorKind::Limit));
    }
    let output = |decoded: u64, pending: u64| Limits {
        max_decoded_bytes: decoded,
        max_pending_bytes: pending,
        ..Limits::default()
    };
    assert_eq!(send(output(2 * STILL_BYTES, 2 * STILL_BYTES), 2), None);
    assert_eq!(
        send(output(2 * STILL_BYTES - 1, 2 * STILL_BYTES), 2),
        Some(ErrorKind::Limit)
    );
    assert_eq!(
        send(output(2 * STILL_BYTES, 2 * STILL_BYTES - 1), 2),
        Some(ErrorKind::Limit)
    );
    let expired = Limits {
        timeout: Duration::ZERO,
        ..Limits::default()
    };
    assert_eq!(send(expired.clone(), 1), Some(ErrorKind::Timeout));
    assert_eq!(
        NativeAv1::new()
            .open(&av1c(&SEQUENCE), &expired)
            .err()
            .map(|e| e.kind),
        Some(ErrorKind::Timeout)
    );
}

#[test]
fn the_colour_comes_from_the_container_then_the_sequence_header() {
    let mut decoder = open(&Limits::default());
    decoder.send_packet(&packet(&unit(), 0)).unwrap();
    let color = decoder.receive_frame().unwrap().unwrap().color;
    assert_eq!(
        color,
        ColorInfo {
            full_range: Some(false),
            ..ColorInfo::default()
        }
    );
    let tagged = ColorInfo {
        matrix: Some(1),
        full_range: Some(true),
        ..ColorInfo::default()
    };
    let mut decoder = open_with(
        &StreamConfig {
            color: tagged,
            ..StreamConfig::new(Codec::Av1)
        },
        &Limits::default(),
    )
    .unwrap();
    decoder.send_packet(&packet(&unit(), 0)).unwrap();
    assert_eq!(decoder.receive_frame().unwrap().unwrap().color, tagged);
}
