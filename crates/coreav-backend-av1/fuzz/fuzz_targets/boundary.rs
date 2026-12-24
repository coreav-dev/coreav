//! Bounded packet, discard, receive and EOF transitions through the
//! backend opened by the decode boundary: no panic, and after a failure
//! every call fails.
#![no_main]

use std::time::Duration;

use coreav_backend_av1::{NativeAv1, NativeOptions};
use coreav_decode::{Codec, CodecConfig, ConfigKind, Limits, Packet, Policy, StreamConfig};
use libfuzzer_sys::fuzz_target;

/// A sequence header for a 64x48 8-bit 4:2:0 still picture.
const SEQUENCE: [u8; 8] = [0x0a, 0x06, 0x18, 0x15, 0x7f, 0xbc, 0x00, 0x08];

fuzz_target!(|data: &[u8]| {
    let Some((&options, mut rest)) = data.split_first() else {
        return;
    };
    let limits = Limits {
        max_width: 256,
        max_height: 256,
        max_pixels: 256 * 256,
        max_frame_bytes: 256 * 256 * 6,
        max_decoded_bytes: 4 << 20,
        max_pending_bytes: 1 << 20,
        max_packet_bytes: 4096,
        max_memory_bytes: 64 << 20,
        timeout: Duration::from_millis(500),
        ..Limits::default()
    };
    let backend = NativeAv1::with_options(NativeOptions {
        keyframes_only: options & 1 != 0,
        threads: Some(1 + usize::from(options >> 2 & 3)),
    });
    let stream = StreamConfig {
        config: (options & 2 != 0).then(|| CodecConfig {
            kind: ConfigKind::Av1c,
            data: [&[0x81, 0x00, 0x0c, 0x00], SEQUENCE.as_slice()].concat(),
        }),
        ..StreamConfig::new(Codec::Av1)
    };
    let Ok(opened) = coreav_decode::open(&stream, &Policy::default(), &limits, &[&backend]) else {
        return;
    };
    let mut decoder = opened.decoder;
    let mut failed = false;
    for pts in 0..64 {
        let Some((&operation, tail)) = rest.split_first() else {
            break;
        };
        rest = tail;
        match operation & 3 {
            0 | 1 => {
                let [low, high, tail @ ..] = rest else { break };
                let len = usize::from(u16::from_le_bytes([*low, *high])) % 4097;
                let Some((packet, tail)) = tail.split_at_checked(len) else {
                    break;
                };
                rest = tail;
                let result = decoder.send_packet(&Packet {
                    data: packet,
                    pts: Some(pts),
                    dts: None,
                    keyframe: operation & 8 != 0,
                    discard: operation & 4 != 0,
                });
                settle(result, &mut failed);
            }
            2 => {
                let result = decoder.receive_frame().map(|_| ());
                settle(result, &mut failed);
            }
            _ => {
                let result = decoder.send_eof();
                settle(result, &mut failed);
            }
        }
    }
    let result = decoder.send_eof();
    settle(result, &mut failed);
    for _ in 0..8 {
        let result = decoder.receive_frame().map(|_| ());
        settle(result, &mut failed);
    }
});

/// Records a call's result: after a failure, every call must fail.
fn settle(result: Result<(), coreav_decode::Error>, failed: &mut bool) {
    if *failed {
        assert!(result.is_err());
    }
    *failed |= result.is_err();
}
