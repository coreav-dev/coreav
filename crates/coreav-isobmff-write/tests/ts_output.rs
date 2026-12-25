//! Copies into MPEG-TS, read back from their bytes.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    dead_code
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;
mod movies;

use coreav_isobmff::{Limits, SliceSource};
use coreav_isobmff_write::ts_output::{Streams, copy};
use movies::{S, TrackSpec, aac_audio, h264_frames, movie};

/// A Baseline SPS of 320x240 whose video usability information is `vui`.
fn sps(vui: &str) -> Vec<u8> {
    let bits = format!("1 1 1 1 010 0 000010100 0001111 1 1 0 {vui} 1").replace(' ', "");
    let byte = |bits: &[u8]| {
        let bit = |i: usize| u8::from(bits.get(i) == Some(&b'1'));
        (0..8).fold(0, |byte, i| byte << 1 | bit(i))
    };
    let coded = bits.as_bytes().chunks(8).map(byte);
    [0x67, 66, 0, 30].into_iter().chain(coded).collect()
}

fn video(timescale: u32, durations: &[u32]) -> TrackSpec {
    let sample = |duration: &u32| S {
        size: 40,
        duration: *duration,
        offset: 0,
        sync: true,
    };
    TrackSpec {
        video: true,
        timescale,
        samples: durations.iter().map(sample).collect(),
        edits: Vec::new(),
        entry: *b"avc1",
    }
}

/// `tracks`, a video first, whose `avcC` holds `sps`.
fn source(tracks: &[TrackSpec], sps: &[u8]) -> Vec<u8> {
    let mut file = movie(tracks);
    let kinds = "I".repeat(tracks[0].samples.len());
    h264_frames(&mut file, &kinds);
    let find = |file: &[u8], kind: &[u8]| file.windows(4).position(|w| w == kind).unwrap();
    let size = (sps.len() as u16).to_be_bytes();
    let sets = [&size[..], sps, &[1, 0, 2, 0x68, 0xee]].concat();
    let grown = sets.len() as u32 - 1;
    let add = |file: &mut [u8], at: usize| {
        let value = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        file[at..at + 4].copy_from_slice(&(value + grown).to_be_bytes());
    };
    for kind in [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1", b"avcC",
    ] {
        let at = find(&file[24..], kind) + 24;
        add(&mut file, at - 4);
    }
    let offsets: Vec<_> = (0..file.len() - 4)
        .filter(|at| &file[*at..at + 4] == b"stco")
        .collect();
    for at in offsets {
        add(&mut file, at + 12);
    }
    let config = find(&file, b"avcC") + 4;
    file[config + 5] = 0xe1;
    file.splice(config + 6..config + 7, sets);
    file
}

fn copied(source: &[u8], audio: Option<usize>) -> Vec<u8> {
    let mut out = Vec::new();
    let streams = Streams { video: 0, audio };
    copy(
        SliceSource::new(source),
        streams,
        &Limits::default(),
        &mut out,
    )
    .unwrap();
    out
}

/// The payloads of the packets of `pid`, each with whether it starts a unit.
fn payloads(stream: &[u8], pid: u16) -> Vec<(bool, &[u8])> {
    stream
        .chunks_exact(188)
        .filter(|packet| u16::from(packet[1] & 31) << 8 | u16::from(packet[2]) == pid)
        .filter(|packet| packet[3] & 0x10 != 0)
        .map(|packet| {
            let field = if packet[3] & 0x20 != 0 {
                1 + usize::from(packet[4])
            } else {
                0
            };
            (packet[1] & 0x40 != 0, &packet[4 + field..])
        })
        .collect()
}

/// The descriptors of the video in the program map, alike in every repetition.
fn descriptors(stream: &[u8]) -> Vec<u8> {
    let mut maps: Vec<_> = payloads(stream, 0x1000)
        .iter()
        .map(|(_, payload)| {
            let size = usize::from(payload[2] & 15) << 8 | usize::from(payload[3]);
            let (section, crc) = payload[1..][..3 + size].split_at(size - 1);
            assert_eq!(coreav_mpegts::crc32(section).to_be_bytes(), crc);
            assert_eq!(section[12], 0x1b);
            let size = usize::from(section[15] & 15) << 8 | usize::from(section[16]);
            section[17..][..size].to_vec()
        })
        .collect();
    maps.dedup();
    assert_eq!(maps.len(), 1);
    maps.remove(0)
}

/// H.222.0 2.6.66 requires the descriptor of a video whose SPS states no
/// timing. Its clock comes from the sample table or is left out.
#[test]
fn a_video_without_timing_of_its_own_gets_a_descriptor() {
    let clock = |scale: u32, units: u32| {
        let numbers = [scale, 27_000_000, units].map(u32::to_be_bytes).concat();
        [&[0x2a, 15, 0x7f, 0x7f][..], &numbers, &[0x1f]].concat()
    };
    let word = |value: u32| format!("{value:032b}");
    let stated = format!(
        "1 0 0 0 0 1 {} {} 1 0 0 0 0",
        word(0x0101_0101),
        word(0x0202_0202)
    );
    let even: &[u32] = &[512; 4];
    type Case<'a> = (&'a str, u32, &'a [u32], Vec<u8>);
    let cases: [Case<'_>; 10] = [
        ("0", 12_800, even, clock(25_600, 512)),
        ("1 0 0 0 0 0 0 0 0 0", 12_800, even, clock(25_600, 512)),
        ("0", 30_000, &[1_001; 3], clock(60_000, 1_001)),
        // The last duration separates no frames, unless it is the only one.
        ("0", 12_800, &[512, 512, 9], clock(25_600, 512)),
        ("0", 12_800, &[512], clock(25_600, 512)),
        // One frame in two seconds.
        ("0", 1_000, &[2_000; 3], clock(2_000, 2_000)),
        ("0", 1_000, &[33, 34, 33], vec![0x2a, 2, 0x7e, 0x1f]),
        // The clock of the descriptor cannot be faster than 27 MHz.
        ("0", 13_500_001, &[540_000; 3], vec![0x2a, 2, 0x7e, 0x1f]),
        // Messages that count in ticks of a clock the SPS does not state.
        (
            "1 0 0 0 0 0 0 0 1 0",
            12_800,
            even,
            vec![0x2a, 2, 0x7e, 0x3f],
        ),
        (&stated, 12_800, even, Vec::new()),
    ];
    for (vui, timescale, durations, expected) in cases {
        let file = source(&[video(timescale, durations)], &sps(vui));
        let case = (vui, timescale, durations);
        assert_eq!(descriptors(&copied(&file, None)), expected, "{case:?}");
    }
}

/// The time of each audio frame as a reader has it: stated for the first of a
/// PES packet, and 1,024 samples of 48 kHz more for each one after it. With it
/// the number of PES packets.
fn audio_times(stream: &[u8]) -> (Vec<u64>, usize) {
    let mut units: Vec<Vec<u8>> = Vec::new();
    for (starts, payload) in payloads(stream, 0x101) {
        if starts {
            units.push(Vec::new());
        }
        units.last_mut().unwrap().extend_from_slice(payload);
    }
    let mut times = Vec::new();
    for unit in &units {
        let bits = |i: usize, shift: u32| u64::from(unit[9 + i]) << shift;
        let start = (bits(0, 29) & 7 << 30)
            | bits(1, 22)
            | (bits(2, 14) & 0x7f << 15)
            | bits(3, 7)
            | bits(4, 0) >> 1;
        let (mut at, mut frames) = (14, 0);
        while at < unit.len() {
            assert_eq!(unit[at..at + 2], [0xff, 0xf1]);
            times.push(start + frames * 1_920);
            frames += 1;
            at += usize::from(unit[at + 3] & 3) << 11
                | usize::from(unit[at + 4]) << 3
                | usize::from(unit[at + 5] >> 5);
        }
    }
    (times, units.len())
}

/// H.222.0 2.7.5 requires a time for the first frame after a gap. Rounding of
/// the file's times is no gap.
#[test]
fn audio_after_a_gap_has_its_own_time() {
    let copied = |timescale: u32, durations: &[u32]| {
        let mut sound = aac_audio(durations.len(), Vec::new());
        sound.timescale = timescale;
        for (sample, duration) in sound.samples.iter_mut().zip(durations) {
            sample.duration = *duration;
        }
        let file = source(&[video(12_800, &[512; 60]), sound], &sps("0"));
        audio_times(&copied(&file, Some(1)))
    };
    let expected = |timescale: u64, durations: &[u32]| -> Vec<u64> {
        let mut time = 0;
        let start = |duration: &u32| {
            let start = 126_000 + (time * 90_000 + timescale / 2) / timescale;
            time += u64::from(*duration);
            start
        };
        durations.iter().map(start).collect()
    };
    let even = [1_024; 60];
    let (times, packets) = copied(48_000, &even);
    assert_eq!(times, expected(48_000, &even));

    for gap in [4, 1_024, 4_096, 12_000] {
        let mut durations = even;
        (durations[3], durations[40]) = (1_024 + gap, 1_024 + gap);
        let (times, more) = copied(48_000, &durations);
        assert_eq!(times, expected(48_000, &durations), "{gap}");
        assert!(more > packets, "{gap}");
    }

    // Whole milliseconds, and one sample more now and then.
    let rounded: Vec<u32> = (0..60u32).map(|n| (n + 1) * 64 / 3 - n * 64 / 3).collect();
    let mut late = even;
    late[3] = 1_025;
    for (timescale, durations) in [(1_000, &rounded[..]), (48_000, &late)] {
        assert_eq!(copied(timescale, durations).1, packets, "{timescale}");
    }
}
