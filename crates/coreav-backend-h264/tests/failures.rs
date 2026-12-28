//! A damaged stream ends the same way whatever the thread count and
//! however far the threads are: the frames one thread gives, then the
//! error of the first packet that fails.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
#![forbid(unsafe_code)]

#[path = "../../coreav-h264/tests/common/streams.rs"]
mod streams;

use std::time::Duration;

use coreav_backend_h264::{NativeH264, NativeOptions};
use coreav_decode::{
    Backend, Codec, CodecConfig, ConfigKind, Decoder, Error, ErrorKind, Limits, Packet,
    StreamConfig,
};
use streams::*;

const THREADS: [usize; 4] = [1, 2, 3, 8];

/// One NAL unit after its length in four bytes.
fn unit(ref_idc: u8, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut data = vec![ref_idc << 5 | kind];
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte <= 3 {
            data.push(3);
            zeros = 0;
        }
        data.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    let mut out = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
    out.extend(data);
    out
}

/// A stream of `mb_w` by `mb_h` macroblocks and `refs` reference frames,
/// and its first packet: an IDR picture that takes far longer to decode
/// than any packet takes to read.
fn stream(mb_w: u32, mb_h: u32, refs: u32) -> (StreamConfig, Vec<u8>) {
    let mut record = vec![1, 66, 0xc0, 40, 0xff];
    for payload in [sps_with_max_refs(mb_w, mb_h, refs), pps()] {
        let kind = if record.len() == 5 { 7 } else { 8 };
        let set = unit(3, kind, &payload);
        record.push(1);
        record.extend(&set[2..]);
    }
    let mut stream = StreamConfig::new(Codec::H264);
    stream.config = Some(CodecConfig {
        kind: ConfigKind::Avcc,
        data: record,
    });
    let macroblocks = (mb_w * mb_h) as usize;
    (
        stream,
        unit(
            3,
            5,
            &idr_pcm_slice(macroblocks, |addr| pcm_samples(addr % 100)),
        ),
    )
}

/// Packet `n`: a picture that repeats the one before it.
fn repeat(n: u32, macroblocks: usize) -> Vec<u8> {
    let slice = skipped_p_slice_ref(n % 16, (2 * n) % 64, macroblocks, true);
    unit(2, 1, &slice)
}

fn open(stream: &StreamConfig, threads: usize, strict: bool) -> Box<dyn Decoder> {
    let options = NativeOptions {
        threads: Some(threads),
        strict,
        ..NativeOptions::default()
    };
    let backend = NativeH264::with_options(options);
    backend.open(stream, &Limits::default()).unwrap()
}

/// What a caller that stops at the first error receives: the time and the
/// first samples of each frame, and the error.
type Ending = (Vec<(i64, Vec<u8>)>, Option<Error>);

fn receive(
    decoder: &mut dyn Decoder,
    settle: bool,
    frames: &mut Vec<(i64, Vec<u8>)>,
) -> Result<(), Error> {
    loop {
        let next = if settle {
            decoder.settled_frame()?
        } else {
            decoder.receive_frame()?
        };
        let Some(frame) = next else {
            return Ok(());
        };
        let picture = frame.pixels.into_cpu().unwrap();
        frames.push((frame.pts.unwrap(), picture.row(0, 0).unwrap().to_vec()));
    }
}

/// Decodes `packets`, waiting `pause` after each is sent, which lets the
/// threads get ahead of the caller.
fn decode(mut decoder: Box<dyn Decoder>, packets: &[Vec<u8>], pause: Duration) -> Ending {
    let mut frames = Vec::new();
    let mut run = || {
        for (pts, data) in (0..).zip(packets) {
            decoder.send_packet(&Packet {
                data,
                pts: Some(pts),
                dts: Some(pts),
                keyframe: pts == 0,
                discard: false,
            })?;
            std::thread::sleep(pause);
            receive(decoder.as_mut(), false, &mut frames)?;
        }
        receive(decoder.as_mut(), true, &mut frames)?;
        decoder.send_eof()?;
        receive(decoder.as_mut(), false, &mut frames)
    };
    let error = run().err();
    (frames, error)
}

/// The ways to damage a packet: found by the caller's thread in the split
/// and in a header, and by a thread of the decoder in the samples.
fn damaged(packet: &[u8]) -> [Vec<u8>; 3] {
    let mut length = packet.to_vec();
    length[0] = 0x7f;
    let mut header = packet.to_vec();
    header[5..].fill(0);
    let mut samples = packet[..packet.len() - 1].to_vec();
    let size = u32::try_from(samples.len() - 4).unwrap();
    samples[..4].copy_from_slice(&size.to_be_bytes());
    [length, header, samples]
}

#[test]
fn an_error_comes_after_the_frames_before_it_and_names_its_packet() {
    // The first picture is large, so it is still being decoded when the
    // caller's thread reaches the damage in a later packet.
    let (mb_w, mb_h) = (120, 68);
    let (stream, first) = stream(mb_w, mb_h, 1);
    let mut whole = vec![first];
    whole.extend((1..6).map(|n| repeat(n, (mb_w * mb_h) as usize)));
    for at in [1, 3, 5] {
        for (kind, packet) in damaged(&whole[at]).into_iter().enumerate() {
            let mut packets = whole.clone();
            packets[at] = packet;
            let want = decode(open(&stream, 1, false), &packets, Duration::ZERO);
            let error = want.1.as_ref().unwrap();
            assert_eq!(error.packet, Some(at as u64), "damage {kind} at {at}");
            for threads in THREADS {
                for pause in [0, 0, 30] {
                    let pause = Duration::from_millis(pause);
                    let got = decode(open(&stream, threads, false), &packets, pause);
                    let times = |ending: &Ending| -> Vec<i64> {
                        ending.0.iter().map(|(pts, _)| *pts).collect()
                    };
                    let case = format!("damage {kind} at {at}, {threads} threads, {pause:?}");
                    assert_eq!((times(&got), &got.1), (times(&want), &want.1), "{case}");
                    assert!(got == want, "{case}: other samples");
                }
            }
        }
    }
}

#[test]
fn a_frame_refused_at_the_end_names_no_packet() {
    let (mb_w, mb_h) = (6, 5);
    let (stream, first) = stream(mb_w, mb_h, 1);
    let mut packets = vec![first];
    packets.extend((1..4).map(|n| repeat(n, (mb_w * mb_h) as usize)));
    // Two of the four frames, all held back for their order until the end.
    let limits = Limits {
        max_pending_bytes: 2 * u64::from(mb_w * mb_h) * 384,
        ..Limits::default()
    };
    for threads in THREADS {
        let backend = NativeH264::with_options(NativeOptions {
            threads: Some(threads),
            ..NativeOptions::default()
        });
        let decoder = backend.open(&stream, &limits).unwrap();
        let (frames, error) = decode(decoder, &packets, Duration::ZERO);
        let error = error.unwrap();
        assert_eq!((frames.len(), error.kind), (0, ErrorKind::Limit));
        assert_eq!(error.packet, None, "{threads} threads");
    }
}

/// A small deterministic generator (xorshift).
fn random(state: &mut u64, below: usize) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state % below as u64) as usize
}

#[test]
fn random_damage_ends_as_on_one_thread() {
    let (mb_w, mb_h) = (6, 5);
    let (mut failed, mut gave) = (0, 0);
    for seed in 1..=100u64 {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        // The decoder holds frames back for their order, 16 of this size,
        // so the first damage is before or after the first frame.
        let (stream, first) = stream(mb_w, mb_h, 1);
        let mut packets = vec![first];
        packets.extend((1..30).map(|n| repeat(n, (mb_w * mb_h) as usize)));
        for _ in 0..1 + random(&mut state, 2) {
            let at = 1 + random(&mut state, packets.len() - 2);
            match random(&mut state, 5) {
                kind @ 0..3 if packets[at].len() > 6 => {
                    packets[at] = damaged(&packets[at])[kind].clone();
                }
                // A packet of two pictures.
                3 => {
                    let next = packets.remove(at + 1);
                    packets[at].extend(next);
                }
                _ => {
                    let bit = random(&mut state, 8 * (packets[at].len() - 4));
                    packets[at][4 + bit / 8] ^= 1 << (bit % 8);
                }
            }
        }
        for strict in [false, true] {
            let want = decode(open(&stream, 1, strict), &packets, Duration::ZERO);
            failed += usize::from(want.1.is_some());
            gave += usize::from(!want.0.is_empty());
            for threads in &THREADS[1..] {
                let got = decode(open(&stream, *threads, strict), &packets, Duration::ZERO);
                let case = format!("seed {seed}, {threads} threads, strict {strict}");
                assert_eq!(got.1, want.1, "{case}");
                assert!(got == want, "{case}: {} frames", got.0.len());
            }
        }
    }
    assert!(
        failed > 100 && gave > 50,
        "{failed} failed, {gave} gave frames"
    );
}
