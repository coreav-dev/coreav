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
use coreav_isobmff_write::ExtractError;
use coreav_isobmff_write::ts_output::{AudioType, Cutting, Service, Streams, copy, segments};
use movies::{S, TrackSpec, aac_audio, h264_slices, movie};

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

fn find(file: &[u8], kind: &[u8; 4]) -> usize {
    file.windows(4).position(|bytes| bytes == kind).unwrap()
}

/// Puts `bytes` at `at` in the first of each of the boxes `kinds`, and moves
/// the samples behind them.
fn insert(file: &mut Vec<u8>, at: usize, bytes: &[u8], kinds: &[&[u8; 4]]) {
    let add = |file: &mut [u8], at: usize| {
        let value = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        file[at..at + 4].copy_from_slice(&(value + bytes.len() as u32).to_be_bytes());
    };
    for kind in kinds {
        let at = find(file, kind);
        add(file, at - 4);
    }
    let offsets: Vec<_> = (0..file.len() - 4)
        .filter(|at| &file[*at..at + 4] == b"stco")
        .collect();
    for at in offsets {
        add(file, at + 12);
    }
    file.splice(at..at, bytes.iter().copied());
}

const ENTRIES: [&[u8; 4]; 6] = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"];

/// `tracks`, a video first, whose `avcC` holds `sps`.
fn source(tracks: &[TrackSpec], sps: &[u8]) -> Vec<u8> {
    let mut file = movie(tracks);
    let sync = |sample: &S| sample.sync;
    let idr: Vec<_> = tracks[0].samples.iter().map(sync).collect();
    h264_slices(&mut file, &idr);
    let config = find(&file, b"avcC") + 4;
    file[config + 5] = 0xe1;
    let size = (sps.len() as u16).to_be_bytes();
    let mut kinds = ENTRIES.to_vec();
    kinds.extend([b"avc1", b"avcC"]);
    // The record ends with a count of no picture parameter sets.
    file[config + 6] = 1;
    insert(&mut file, config + 6, &[&size[..], sps].concat(), &kinds);
    let end = config + 6 + 2 + sps.len() + 1;
    insert(&mut file, end, &[0, 2, 0x68, 0xee], &kinds);
    file
}

fn unnamed() -> Service {
    Service::new(None, None).unwrap()
}

fn try_copied(source: &[u8], audio: Option<usize>) -> Result<Vec<u8>, ExtractError> {
    let mut out = Vec::new();
    let streams = Streams {
        video: 0,
        audio,
        repeats_sets: false,
        audio_type: AudioType::Undefined,
    };
    copy(
        SliceSource::new(source),
        streams,
        &unnamed(),
        &Limits::default(),
        &mut out,
    )?;
    Ok(out)
}

fn copied(source: &[u8], audio: Option<usize>) -> Vec<u8> {
    try_copied(source, audio).unwrap()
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
    let read = |timescale: u32, durations: &[u32]| {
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
    let (times, packets) = read(48_000, &even);
    assert_eq!(times, expected(48_000, &even));

    // The last is longer than the clock is behind, once beside video and once
    // after it.
    for gap in [4, 1_024, 4_096, 12_000, 60_000] {
        let mut durations = even;
        (durations[3], durations[40]) = (1_024 + gap, 1_024 + gap);
        let (times, more) = read(48_000, &durations);
        assert_eq!(times, expected(48_000, &durations), "{gap}");
        assert!(more > packets, "{gap}");
    }

    // Whole milliseconds, and one sample more now and then.
    let rounded: Vec<u32> = (0..60u32).map(|n| (n + 1) * 64 / 3 - n * 64 / 3).collect();
    let mut late = even;
    late[3] = 1_025;
    for (timescale, durations) in [(1_000, &rounded[..]), (48_000, &late)] {
        assert_eq!(read(timescale, durations).1, packets, "{timescale}");
    }
}

/// Audio frames of `sizes` bytes beside 60 frames of video at 25 a second.
fn sounding(sizes: &[u32]) -> [TrackSpec; 2] {
    let mut sound = aac_audio(sizes.len(), Vec::new());
    for (sample, size) in sound.samples.iter_mut().zip(sizes) {
        sample.size = *size;
    }
    [video(12_800, &[512; 60]), sound]
}

/// Each frame of an audio PES packet has 7 bytes of ADTS header, and all of
/// them have at most 2,930 bytes.
#[test]
fn audio_packets_hold_as_many_bytes_as_those_of_ffmpeg() {
    for (size, packets) in [(1_458, 2), (1_459, 4)] {
        let file = source(&sounding(&[size; 4]), &sps("0"));
        assert_eq!(audio_times(&copied(&file, Some(1))).1, packets, "{size}");
    }
}

/// FFmpeg starts another audio PES packet at 0.35 s, not only after it.
#[test]
fn audio_packets_last_as_long_as_those_of_ffmpeg() {
    for (first, packets) in [(416, 2), (415, 1)] {
        let mut tracks = sounding(&[100; 18]);
        // The last frame but one starts at 16,800 of 48,000 ticks, or before.
        tracks[1].samples[0].duration = first;
        let file = source(&tracks, &sps("0"));
        assert_eq!(audio_times(&copied(&file, Some(1))).1, packets, "{first}");
    }
}

/// Audio that ends in the last second of a video with one frame a second is
/// due before the clock of the last frame.
#[test]
fn the_last_audio_beside_slow_video_is_copied() {
    let mut tracks = sounding(&[100; 60]);
    tracks[0] = video(12_800, &[12_800; 3]);
    let (times, _) = audio_times(&copied(&source(&tracks, &sps("0")), Some(1)));
    assert_eq!(times.len(), 60);
}

/// FFmpeg writes the last audio after all the video. Here it comes before that
/// only where the next clock would be past its time, 0.7 s behind the video.
#[test]
fn the_last_audio_waits_for_the_video_while_it_can() {
    for (frames, before) in [(60, 17), (17, 17)] {
        let mut tracks = sounding(&[100; 4]);
        tracks[0] = video(12_800, &vec![512; frames]);
        let stream = copied(&source(&tracks, &sps("0")), Some(1));
        let sound = |packet: &[u8]| packet[1] & 31 == 1 && packet[2] == 1;
        let first = stream.chunks(188).position(sound).unwrap();
        let earlier = payloads(&stream[..first * 188], 0x100);
        assert_eq!(earlier.iter().filter(|unit| unit.0).count(), before);
    }
}

/// The scan of the frame durations for the descriptor counts as work.
#[test]
fn the_work_limit_covers_the_scan_and_the_copy() {
    let least = |vui: &str| {
        let file = source(&[video(12_800, &[512; 60])], &sps(vui));
        let fails = |work: &u64| {
            let limits = Limits {
                max_sample_work: *work,
                ..Limits::default()
            };
            let streams = Streams {
                video: 0,
                audio: None,
                repeats_sets: false,
                audio_type: AudioType::Undefined,
            };
            copy(
                SliceSource::new(&file),
                streams,
                &unnamed(),
                &limits,
                Vec::new(),
            )
            .is_err()
        };
        (1..10_000).find(|work| !fails(work)).unwrap()
    };
    // The second has a clock of its own, 25 frames a second.
    let timed = format!("1 0 0 0 0 1 {:032b} {:032b} 0 0 0 0 0", 1, 50);
    assert!(least("0") > least(&timed));
}

#[test]
fn tables_come_with_every_keyframe_and_every_100_ms() {
    let mut frames = video(12_800, &[512; 60]);
    let tables = |frames: &TrackSpec| {
        let stream = copied(&source(std::slice::from_ref(frames), &sps("0")), None);
        [0, 0x1000].map(|pid| payloads(&stream, pid).len())
    };
    assert_eq!(tables(&frames), [60; 2]);
    // The first frame, and each third one: 120 ms.
    for sample in &mut frames.samples[1..] {
        sample.sync = false;
    }
    assert_eq!(tables(&frames), [20; 2]);
}

/// Segments are the whole copy in pieces, but for the places of the tables and
/// of the audio that waits at a cut.
#[test]
fn segments_start_with_tables_and_a_keyframe_and_run_on() {
    let mut tracks = sounding(&[200; 110]);
    for (number, sample) in tracks[0].samples.iter_mut().enumerate() {
        sample.sync = number % 15 == 0;
    }
    let file = source(&tracks, &sps("0"));
    let streams = Streams {
        video: 0,
        audio: Some(1),
        repeats_sets: false,
        audio_type: AudioType::Undefined,
    };
    let cutting = Cutting {
        every: 1_000_000,
        encoded: false,
    };
    let outputs = [(); 3].map(|()| Shared::default());
    let open = |number: usize| {
        // The one before is complete: it ends with the audio that waited.
        if let Some(before) = number.checked_sub(1) {
            let before = outputs[before].0.borrow();
            let last = before.rchunks_exact(188).next().unwrap();
            assert_eq!(u16::from(last[1] & 31) << 8 | u16::from(last[2]), 0x101);
        }
        Ok(outputs[number].clone())
    };
    let input = SliceSource::new(&file);
    let lengths = segments(
        input,
        streams,
        &unnamed(),
        cutting,
        &Limits::default(),
        open,
    )
    .unwrap();
    // Keyframes are 0.6 s apart, so the second cut would be at 2.4 s.
    assert_eq!(lengths.len(), 2);
    assert!(lengths.iter().all(|length| (length - 1.2).abs() < 1e-9));

    let pieces = outputs.map(|output| output.0.take());
    assert!(pieces[2].is_empty());
    for piece in &pieces[..2] {
        let packets: Vec<_> = piece.chunks_exact(188).take(4).collect();
        let pids = packets
            .iter()
            .map(|p| u16::from(p[1] & 31) << 8 | u16::from(p[2]));
        assert_eq!(pids.collect::<Vec<_>>(), [0x11, 0, 0x1000, 0x100]);
        // Random access, with a clock.
        assert_eq!(packets[3][5] & 0x50, 0x50);
        assert_eq!(
            [0x11, 0, 0x1000].map(|pid| payloads(piece, pid).len()),
            [1, 2, 2]
        );
    }
    let joined = pieces.concat();
    let whole = copied(&file, Some(1));
    assert!(payloads(&joined, 0x100) == payloads(&whole, 0x100));
    // The audio that waits at a cut is written there.
    assert_eq!(audio_times(&joined).0, audio_times(&whole).0);
    for pid in [0x100, 0x101] {
        let own = |p: &&[u8]| u16::from(p[1] & 31) << 8 | u16::from(p[2]) == pid;
        let counters: Vec<_> = joined.chunks_exact(188).filter(own).collect();
        assert!(counters.windows(2).all(|pair| {
            let step = u8::from(pair[1][3] & 0x10 != 0);
            pair[1][3] & 15 == (pair[0][3] + step) & 15
        }));
    }
}

/// An output that can be read after the writer is done with it.
#[derive(Clone, Default)]
struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn audio_is_random_access_and_keeps_an_open_language_open() {
    let mut file = source(&sounding(&[200; 90]), &sps("0"));
    // The mdhd of the audio, the second one.
    let video = find(&file, b"mdhd") + 4;
    let sound = video + find(&file[video..], b"mdhd");
    for (code, expected) in [
        ([0x55, 0xc4], &[0x0a, 4, b'u', b'n', b'd', 0][..]),
        ([0x7f, 0xff], &[]),
    ] {
        file[sound + 24..sound + 26].copy_from_slice(&code);
        let stream = copied(&file, Some(1));
        let maps = payloads(&stream, 0x1000);
        let entry = maps[0].1.windows(3).position(|b| b == [0x0f, 0xe1, 1]);
        let entry = &maps[0].1[entry.unwrap() + 3..];
        assert_eq!(entry[..2], [0xf0, expected.len() as u8]);
        assert_eq!(&entry[2..2 + expected.len()], expected);
        let starts = |packet: &&[u8]| packet[1] & 0x5f == 0x41 && packet[2] == 1;
        let mut starts = stream.chunks_exact(188).filter(starts).peekable();
        assert!(starts.peek().is_some());
        assert!(starts.all(|packet| packet[3] & 0x20 != 0 && packet[5] & 0x40 != 0));
    }
}

/// Sources whose copies would break a rule or differ from FFmpeg's.
#[test]
fn sources_outside_the_scope_are_refused() {
    let set = sps("0");
    let plain = || sounding(&[200; 90]);
    let file = source(&plain(), &set);
    assert!(try_copied(&file, Some(1)).is_ok());
    let refused = |file: &[u8], reason: &str| {
        let error = try_copied(file, Some(1)).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}, not {reason}");
    };

    let mut tracks = plain();
    tracks[0].samples[30].offset = -1;
    let early = source(&tracks, &set);
    refused(&early, "a frame shown before its decode time");

    let mut tracks = plain();
    tracks[0].samples[30].duration = 0;
    let still = source(&tracks, &set);
    refused(&still, "decode times that do not increase");

    let mut tracks = plain();
    tracks[1].samples[30].offset = 9;
    refused(&source(&tracks, &set), "reordered audio");

    // MPEG-2 AAC-LC in place of MPEG-4 audio.
    let mut other = file.clone();
    let esds = find(&other, b"esds");
    let object = other[esds..].windows(3).position(|b| b == [4, 17, 0x40]);
    other[esds + object.unwrap() + 2] = 0x67;
    refused(&other, "AAC without a configuration");

    // Data in another file.
    let mut external = file.clone();
    let url = find(&external, b"url ");
    external[url + 7] = 0;
    refused(&external, "these sample tables");

    // A second sample description, equal to the first.
    let mut described = file.clone();
    let entry = find(&described, b"avc1") - 4;
    let size = u32::from_be_bytes(described[entry..entry + 4].try_into().unwrap());
    let copy = described[entry..entry + size as usize].to_vec();
    described[entry - 1] = 2;
    insert(&mut described, entry, &copy, &ENTRIES);
    refused(&described, "these sample tables");

    // More times than samples.
    let mut uneven = file;
    let times = find(&uneven, b"stts") + 12;
    uneven[times + 3] = 2;
    refused(&uneven, "these sample tables");
}
