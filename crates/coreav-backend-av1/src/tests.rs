#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use coreav_decode::{
    Backend, Codec, CodecConfig, ConfigKind, Decoder, ErrorKind, Limits, Packet, Policy,
    StreamConfig, Support,
};
use coreav_frame::{ColorInfo, Frame, PixelFormat};

use super::{NativeAv1, NativeOptions, Output, Unit};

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

/// The backend whose `send_packet` returns with the packet's frame ready.
fn one_thread() -> NativeAv1 {
    NativeAv1::with_options(NativeOptions {
        threads: Some(1),
        ..NativeOptions::default()
    })
}

fn open_with(stream: &StreamConfig, limits: &Limits) -> Result<Box<dyn Decoder>, ErrorKind> {
    coreav_decode::open(stream, &Policy::default(), limits, &[&one_thread()])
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
        threads: Some(1),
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

/// The timestamps of the frames of `packets`, received after each packet,
/// and the first error.
fn received(threads: usize, packets: &[Vec<u8>], limits: &Limits) -> (Vec<i64>, Option<String>) {
    let backend = NativeAv1::with_options(NativeOptions {
        threads: Some(threads),
        ..NativeOptions::default()
    });
    let mut decoder = backend
        .open(&StreamConfig::new(Codec::Av1), limits)
        .unwrap();
    let mut frames = Vec::new();
    let mut receive = |decoder: &mut Box<dyn Decoder>| {
        while let Some(frame) = decoder.receive_frame()? {
            frames.push(frame.pts.unwrap());
        }
        Ok(())
    };
    let mut run = || {
        for (pts, data) in packets.iter().enumerate() {
            decoder.send_packet(&packet(data, pts as i64))?;
            receive(&mut decoder)?;
        }
        decoder.send_eof()?;
        receive(&mut decoder)
    };
    let error = run().err().map(|e: coreav_decode::Error| e.to_string());
    if error.is_some() {
        assert!(decoder.receive_frame().is_err());
        assert!(decoder.send_packet(&packet(&unit(), 0)).is_err());
    }
    (frames, error)
}

#[test]
fn threads_give_the_frames_and_the_error_of_one_thread() {
    let good = vec![unit(); 20];
    let mut cut = good.clone();
    cut[11].truncate(TD.len() + SEQUENCE.len() + 3);
    let room = Limits::default();
    let few = Limits {
        max_decoded_bytes: 12 * STILL_BYTES,
        ..Limits::default()
    };
    let one_pending = Limits {
        max_pending_bytes: STILL_BYTES,
        ..Limits::default()
    };
    let too_few_pending = Limits {
        max_pending_bytes: STILL_BYTES - 1,
        ..Limits::default()
    };
    for (packets, limits, frames, fails) in [
        (&good, &room, 20, false),
        (&good, &one_pending, 20, false),
        (&good, &too_few_pending, 0, true),
        (&good, &few, 12, true),
        (&cut, &room, 11, true),
    ] {
        let one = received(1, packets, limits);
        assert_eq!((one.0.len(), one.1.is_some()), (frames, fails));
        for threads in [0, 2, 3, 8, usize::MAX] {
            assert_eq!(received(threads, packets, limits), one, "{threads}");
        }
    }
}

/// A damaged frame that no one receives fails before the packet over the
/// limit that follows it.
#[test]
fn the_error_of_a_frame_without_output_comes_before_a_later_limit() {
    let damaged = [&TD[..], &SEQUENCE, &[0x32, 14], &FRAME[2..7], &[0x5a; 9]].concat();
    let limits = Limits {
        max_packet_bytes: 1000,
        ..Limits::default()
    };
    let errors = [1, 2, 8].map(|threads| {
        let options = NativeOptions {
            threads: Some(threads),
            ..NativeOptions::default()
        };
        let mut decoder = NativeAv1::with_options(options)
            .open(&StreamConfig::new(Codec::Av1), &limits)
            .unwrap();
        let mut discarded = packet(&damaged, 0);
        discarded.discard = true;
        let error = decoder
            .send_packet(&discarded)
            .and_then(|()| decoder.send_packet(&packet(&[0; 1001], 1)))
            .and_then(|()| decoder.receive_frame())
            .unwrap_err();
        (error.kind, error.message.to_string())
    });
    assert_eq!(errors[0].0, ErrorKind::InvalidData);
    assert!(errors.iter().all(|e| *e == errors[0]), "{errors:?}");
}

#[test]
fn frames_not_received_take_an_eighth_of_the_memory_budget_at_most() {
    let (mut one, mut several) = (0, 0);
    for size in 4..64 {
        let limits = Limits {
            max_memory_bytes: size << 16,
            ..Limits::default()
        };
        let backend = NativeAv1::with_options(NativeOptions {
            threads: Some(16),
            ..NativeOptions::default()
        });
        let mut decoder = backend
            .session(&StreamConfig::new(Codec::Av1), &limits)
            .unwrap();
        for pts in 0..20 {
            decoder.send_packet(&packet(&unit(), pts)).unwrap();
            let waiting = decoder.units.iter().filter_map(|unit| match &unit.output {
                Output::Decoding(picture) => Some(picture.held_bytes()),
                _ => None,
            });
            let waiting: Vec<u64> = waiting.collect();
            assert!(waiting.iter().sum::<u64>() <= limits.max_memory_bytes / 8);
            one += usize::from(waiting.len() == 1);
            several += usize::from(waiting.len() > 1);
        }
    }
    assert!(one > 0 && several > 0, "{one} {several}");
}

/// The picture of a frame holds more than the frame, so one that stays in the
/// queue is copied out.
#[test]
fn frames_left_in_the_queue_do_not_keep_their_pictures() {
    let backend = NativeAv1::with_options(NativeOptions {
        threads: Some(3),
        ..NativeOptions::default()
    });
    let mut decoder = backend
        .session(&StreamConfig::new(Codec::Av1), &Limits::default())
        .unwrap();
    for pts in 0..12 {
        decoder.send_packet(&packet(&unit(), pts)).unwrap();
        let ready = |unit: &&Unit| matches!(unit.output, Output::Ready(_));
        let copied = decoder.units.iter().filter(ready).count();
        assert_eq!(copied, usize::try_from(pts).unwrap().saturating_sub(2));
    }
}

#[test]
fn the_least_memory_a_stream_needs_is_the_same_at_every_thread_count() {
    let decodes = |threads, max_memory_bytes| {
        let limits = Limits {
            max_memory_bytes,
            ..Limits::default()
        };
        let (frames, error) = received(threads, &vec![unit(); 20], &limits);
        frames.len() == 20 && error.is_none()
    };
    let (mut too_little, mut enough) = (0, 1 << 30);
    while enough - too_little > 1 {
        let middle = (too_little + enough) / 2;
        if decodes(1, middle) {
            enough = middle;
        } else {
            too_little = middle;
        }
    }
    for threads in [2, 5, 8, 16] {
        assert!(decodes(threads, enough), "{threads}");
        assert!(!decodes(threads, too_little), "{threads}");
    }
}

#[test]
fn a_caller_that_receives_nothing_passes_the_pending_limit_at_every_thread_count() {
    let within = |max_memory_bytes| Limits {
        max_pending_bytes: 3 * STILL_BYTES,
        max_memory_bytes,
        ..Limits::default()
    };
    let room = Limits::default().max_memory_bytes;
    let one_frame = (0..)
        .map(|n| n << 10)
        .find(|&bytes| {
            received(1, &[unit(), unit(), unit()], &within(bytes))
                .1
                .is_none()
        })
        .unwrap();
    let pending = 4 * (STILL_BYTES + 1024);
    for (threads, in_flight, limits) in [
        (1, 1, within(room)),
        (4, 4, within(room)),
        (1, 1, within(one_frame + pending)),
        (4, 1, within(one_frame + pending)),
    ] {
        let backend = NativeAv1::with_options(NativeOptions {
            threads: Some(threads),
            ..NativeOptions::default()
        });
        let mut decoder = backend
            .open(&StreamConfig::new(Codec::Av1), &limits)
            .unwrap();
        let mut frames = 0;
        for pts in 0..20 {
            if decoder.send_packet(&packet(&unit(), pts)).is_err() {
                assert_eq!(threads, 1);
                break;
            }
            frames = pts + 1;
        }
        if threads > 1 {
            frames = 0;
            while let Ok(Some(_)) = decoder.receive_frame() {
                frames += 1;
            }
        }
        assert_eq!(frames, 3 + in_flight - 1, "{threads} threads");
        assert!(decoder.receive_frame().is_err());
    }
}
