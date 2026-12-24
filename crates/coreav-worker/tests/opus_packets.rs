//! Hostile bytes through the parent's Opus packet reader, judged by a second
//! parser ([`opus_reference`]).
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod opus_reference;

use coreav_worker::opus::{
    FRAME_SIZES, PacketReader, ReadError, SAMPLE_RATES, Settings, multistream_samples,
};
use opus_reference::reference;

/// The tenths of a millisecond a frame of each configuration codes (RFC 6716
/// Table 2).
const TENTHS: [u32; 32] = [
    100, 200, 400, 600, 100, 200, 400, 600, 100, 200, 400, 600, 100, 200, 100, 200, 25, 50, 100,
    200, 25, 50, 100, 200, 25, 50, 100, 200, 25, 50, 100, 200,
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn put_len(out: &mut Vec<u8>, n: usize) {
    if n < 252 {
        out.push(n as u8);
    } else {
        let first = 252 + (n % 4);
        out.push(first as u8);
        out.push(((n - first) / 4) as u8);
    }
}

/// A valid packet of one stream coding `samples`.
fn valid(rng: &mut Rng, samples: u32, delimited: bool, out: &mut Vec<u8>) {
    let (config, count) = loop {
        let config = rng.below(32);
        let each = TENTHS[config] * 48 / 10;
        if samples % each == 0 && samples / each <= 48 {
            break (config, (samples / each) as usize);
        }
    };
    let top = [2, 30, 260, 1276][rng.below(4)];
    let code = match count {
        1 => [0, 3][rng.below(2)],
        2 => [1, 2, 3][rng.below(3)],
        _ => 3,
    };
    out.push((config << 3 | rng.below(2) << 2 | code) as u8);
    let cbr = match code {
        0 | 1 => true,
        2 => false,
        _ => rng.below(2) == 0,
    };
    let mut sizes: Vec<usize> = (0..count).map(|_| rng.below(top)).collect();
    if cbr {
        let n = sizes[0];
        sizes.iter_mut().for_each(|s| *s = n);
    }
    let mut pad = 0;
    if code == 3 {
        let padded = rng.below(2);
        out.push((usize::from(!cbr) << 7 | padded << 6 | count) as u8);
        if padded == 1 {
            pad = rng.below(700);
            let mut left = pad;
            while left >= 255 {
                out.push(255);
                left -= 254;
            }
            out.push(left as u8);
        }
    }
    if !cbr {
        for n in &sizes[..count - 1] {
            put_len(out, *n);
        }
    }
    if delimited {
        put_len(out, sizes[count - 1]);
    }
    let bytes = sizes.iter().sum::<usize>() + pad;
    for _ in 0..bytes {
        out.push(rng.next() as u8);
    }
}

fn judge(packet: &[u8], streams: u8) {
    let mine = multistream_samples(packet, streams).ok();
    let want = reference(packet, streams);
    assert_eq!(
        mine,
        want,
        "{streams} streams: {:?}",
        &packet[..packet.len().min(80)]
    );
}

#[test]
fn every_short_packet_is_judged_as_the_rfc_does() {
    for streams in 1..=3 {
        for n in 0..=0xFFFFu32 {
            let b = n.to_le_bytes();
            judge(&b[..1], streams);
            judge(&b[..2], streams);
        }
        for n in (0..1u32 << 24).step_by(641) {
            judge(&n.to_le_bytes()[..3], streams);
        }
    }
}

#[test]
fn valid_mutated_and_random_packets_are_judged_as_the_rfc_does() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut good, mut bad) = (0, 0);
    for _ in 0..40_000 {
        let streams = 1 + rng.below(5) as u8;
        let samples = FRAME_SIZES[rng.below(9)];
        let mut p = Vec::new();
        for s in 1..=streams {
            valid(&mut rng, samples, s < streams, &mut p);
        }
        assert_eq!(
            multistream_samples(&p, streams),
            Ok(samples),
            "{streams} {:?}",
            &p[..p.len().min(60)]
        );
        // Another stream count than was written.
        judge(&p, 1 + rng.below(5) as u8);
        for _ in 0..4 {
            let mut m = p.clone();
            match rng.below(5) {
                0 => m.truncate(rng.below(p.len() + 1)),
                1 => m.push(rng.next() as u8),
                2 => {
                    let at = rng.below(m.len());
                    m.remove(at);
                }
                _ => {
                    let at = rng.below(m.len().min(12));
                    m[at] = [0, 1, 251, 252, 255, rng.next() as u8][rng.below(6)];
                }
            }
            if reference(&m, streams).is_some() {
                good += 1
            } else {
                bad += 1
            }
            judge(&m, streams);
        }
        let mut r: Vec<u8> = (0..rng.below(40)).map(|_| rng.next() as u8).collect();
        judge(&r, streams);
        r.truncate(rng.below(8));
        judge(&r, streams);
    }
    assert!(good > 1_000 && bad > 1_000);
}

/// The reader against a model: what it hands on is exactly the packets
/// before the first bad one, whatever the pieces.
#[test]
fn the_reader_hands_on_exactly_the_packets_before_the_first_fault() {
    let mut rng = Rng(42);
    for _ in 0..15_000 {
        let channels = 1 + rng.below(8) as u8;
        let mut settings = Settings::new(channels, SAMPLE_RATES[rng.below(5)]);
        settings.frame_samples = FRAME_SIZES[rng.below(9)];
        let streams = settings.streams();
        let mut bytes = b"Opus".to_vec();
        bytes.extend_from_slice(&312u16.to_le_bytes());
        let mut want = Vec::new();
        let mut fault = None;
        for _ in 0..rng.below(4) {
            let kind = rng.below(12);
            let samples = if kind == 0 {
                FRAME_SIZES[rng.below(9)]
            } else {
                settings.frame_samples
            };
            let count = if kind == 1 {
                1 + rng.below(5) as u8
            } else {
                streams
            };
            let mut p = Vec::new();
            for s in 1..=count {
                valid(&mut rng, samples, s < count, &mut p);
            }
            if kind == 2 {
                p.clear();
            }
            if p.len() > usize::from(u16::MAX) {
                continue;
            }
            bytes.extend_from_slice(&(p.len() as u16).to_le_bytes());
            bytes.extend_from_slice(&p);
            if p.is_empty() || p.len() > settings.max_packet_bytes() {
                fault = Some("length");
            } else {
                match reference(&p, streams) {
                    None => fault = Some("packet"),
                    Some(d) if d != settings.frame_samples => fault = Some("duration"),
                    Some(_) => {}
                }
            }
            if fault.is_some() {
                break;
            }
            want.push(p);
        }
        let step = [1, 2, 3, 7, 4096, 65536][rng.below(6)];
        let mut reader = PacketReader::new(&settings);
        let mut got = Vec::new();
        let mut result = Ok(());
        for piece in bytes.chunks(step) {
            result = reader.push::<ReadError>(piece, &mut |p| {
                got.push(p.to_vec());
                Ok(())
            });
            if result.is_err() {
                break;
            }
        }
        assert_eq!(got, want, "{settings:?}");
        match (fault, result) {
            (None, Ok(())) => assert_eq!(reader.finish(), Ok(312)),
            (Some("length"), Err(ReadError::Length(_)))
            | (Some("packet"), Err(ReadError::Packet(_)))
            | (Some("duration"), Err(ReadError::Duration(..))) => {}
            other => panic!("{settings:?}: {other:?}"),
        }
    }
}

/// A record of the longest packet each stream can code is read, and one of a
/// byte over the limit is refused by its length alone.
#[test]
fn the_length_limit_is_the_largest_packet_of_the_settings() {
    for (channels, frame_samples, frames) in [(2, 960, 1u8), (6, 960, 1), (8, 5760, 6)] {
        let settings = Settings {
            frame_samples,
            ..Settings::new(channels, 48_000)
        };
        let mut packet = Vec::new();
        for stream in 1..=settings.streams() {
            // Code 3 with 20 ms frames of 1,275 bytes, all of one size.
            packet.extend_from_slice(&[31 << 3 | 3, frames]);
            if stream < settings.streams() {
                put_len(&mut packet, 1275);
            }
            packet.resize(packet.len() + 1275 * usize::from(frames), 7);
        }
        let read = |len: usize, packet: &[u8]| {
            let mut bytes = b"Opus\x38\x01".to_vec();
            bytes.extend_from_slice(&u16::try_from(len).unwrap().to_le_bytes());
            bytes.extend_from_slice(packet);
            let mut reader = PacketReader::new(&settings);
            reader.push::<ReadError>(&bytes, &mut |_| Ok(()))
        };
        assert_eq!(read(packet.len(), &packet), Ok(()), "{channels} channels");
        // Framing that no packet needs in full: RFC 6716 section 3.2.1's two
        // length bytes for each frame, and four for the packet.
        let most = usize::from(settings.streams()) * (usize::from(frames) * 1277 + 4);
        assert_eq!(read(most, &[]), Ok(()));
        assert_eq!(read(most + 1, &[]), Err(ReadError::Length(most + 1)));
    }
}
