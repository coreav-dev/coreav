//! The frame rates and duration of H.264 in MPEG-TS agree with the pinned
//! FFmpeg.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[path = "../../coreav-mpegts/tests/common/mod.rs"]
mod common;
mod nal;
#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use common::Mux;
use nal::Nal;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

/// `num_units_in_tick` and `time_scale`.
type Clock = Option<(u32, u32)>;

/// A sequence of 16x16 pictures.
fn sequence(id: u32, clock: Clock) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[id, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0b110, 3);
    let Some((units, scale)) = clock else {
        return nal.u(0, 1).end();
    };
    // Usability information with the clock and picture structures.
    let nal = nal.u(0b10_0001, 6).u(units, 32).u(scale, 32);
    nal.u(0b1_0010, 5).end()
}

/// The same with one clock, and that no picture is reordered.
fn ordered_sequence((units, scale): (u32, u32)) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[0, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0b110, 3);
    let nal = nal.u(0b10_0001, 6).u(units, 32).u(scale, 32);
    nal.u(0b1_0011, 5).u(1, 1).ue(&[0, 0, 10, 10, 0, 1]).end()
}

/// The same without a clock, and with up to `held` pictures held back.
fn reordered_sequence(held: u32) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[0, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0b110, 3);
    nal.u(0b1_0000_0001, 9)
        .u(1, 1)
        .ue(&[0, 0, 10, 10, held, held])
        .end()
}

fn picture_set(id: u32, sequence: u32) -> Vec<u8> {
    let nal = Nal::new(0x68).ue(&[id, sequence]).u(0, 2);
    nal.ue(&[0, 0, 0]).u(0, 3).ue(&[0, 0, 0]).u(0, 3).end()
}

/// A sequence of 16x32 frames, or pairs of 16x16 fields.
fn field_sequence((units, scale): (u32, u32)) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[0, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0b0010, 4);
    let nal = nal.u(0b10_0001, 6).u(units, 32).u(scale, 32);
    nal.u(0b1_0010, 5).end()
}

/// The same with a buffer model (E.1.2), whose removal delays have 24 bits and
/// output delays 8, for `adaptive` pairs of macroblocks, and with pictures held
/// back where `reorder`.
fn buffered_sequence((units, scale): (u32, u32), adaptive: bool, reorder: bool) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[0, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0, 1);
    let nal = nal.u(u32::from(adaptive), 1).u(0b10, 2);
    let nal = nal.u(0b10_0001, 6).u(units, 32).u(scale, 32).u(0b11, 2);
    let nal = nal.ue(&[0]).u(0x11, 8).ue(&[1000, 1000]).u(0, 1);
    let nal = nal.u(23, 5).u(23, 5).u(7, 5).u(24, 5).u(0b001, 3);
    let nal = nal.u(u32::from(reorder), 1);
    let nal = if reorder {
        nal.u(1, 1).ue(&[0, 0, 10, 10, 1, 1])
    } else {
        nal
    };
    nal.end()
}

/// The start of a buffering period (D.1.2).
fn buffering() -> Vec<u8> {
    let nal = Nal::new(0x06).u(0, 8).u(7, 8).ue(&[0]);
    nal.u(45_000, 24).u(0, 24).align().end()
}

/// The removal and output delay and the structure of a picture (D.1.3).
fn delays(removal: u32, output: u32, structure: u32) -> Vec<u8> {
    let stamps = if structure < 3 { 1 } else { 2 };
    let nal = Nal::new(0x06).u(1, 8).u(5, 8).u(removal, 24).u(output, 8);
    nal.u(structure, 4).u(0, stamps).u(1, 1).align().end()
}

/// The top or the bottom field of an IDR picture.
fn field(bottom: bool) -> Vec<u8> {
    let nal = Nal::new(0x65).ue(&[0, 7, 0]).u(0, 4).u(1, 1);
    let nal = nal.u(u32::from(bottom), 1).ue(&[0]);
    let nal = nal.u(0, 2).se(0).ue(&[25]).align();
    (0..384).fold(nal, |nal, _| nal.u(100, 8)).end()
}

/// An IDR picture of a sequence that allows fields, coded as one frame of two
/// macroblocks, a pair of its own mode where `adaptive`.
fn frame(adaptive: bool) -> Vec<u8> {
    let nal = Nal::new(0x65).ue(&[0, 7, 0]).u(0, 5).ue(&[0]);
    let mut nal = nal.u(0, 2).se(0).u(0, usize::from(adaptive));
    for _ in 0..2 {
        nal = nal.ue(&[25]).align();
        nal = (0..384).fold(nal, |nal, _| nal.u(100, 8));
    }
    nal.end()
}

/// An IDR picture of one macroblock of raw samples (`I_PCM`).
fn picture(set: u32) -> Vec<u8> {
    let nal = Nal::new(0x65).ue(&[0, 7, set]).u(0, 4).ue(&[0]);
    let nal = nal.u(0, 2).se(0).ue(&[25]).align();
    (0..384).fold(nal, |nal, _| nal.u(100, 8)).end()
}

/// Access units, each in a PES packet of its own that states its time, where
/// it has one, after the first second.
fn packets(units: impl Iterator<Item = (Vec<u8>, Option<u64>)>) -> Vec<u8> {
    stamped(units.map(|(unit, time)| (unit, time.map(|time| (time, None)))))
}

/// Pictures with a presentation time and a decoding time, if any.
fn stamped(units: impl Iterator<Item = (Vec<u8>, Option<(u64, Option<u64>)>)>) -> Vec<u8> {
    let mut mux = Mux::default();
    mux.pat(&[(1, 0x1000)]);
    mux.pmt(0x1000, 1, &[(0x1B, 0x101)]);
    // A service name (EN 300 468 5.2.3), without which `coreav` reads on.
    let name = [0x48, 5, 1, 1, b'p', 1, b's'];
    let service = [&[0, 1, 0xFF, 0, 1, 0xFC, 0x80, name.len() as u8], &name[..]].concat();
    mux.section(0x11, 0x42, 1, &service);
    for (nals, time) in units {
        let unit = [vec![0, 0, 0, 1, 0x09, 0xF0], nals].concat();
        match time {
            Some((shown, decoded)) => {
                let decoded = decoded.map(|time| 90_000 + time);
                mux.pes_times(0x101, 0xE0, 90_000 + shown, decoded, &unit, false);
            }
            None => mux.unit(
                0x101,
                &[&[0, 0, 1, 0xE0, 0, 0, 0x80, 0, 0], &*unit].concat(),
            ),
        }
    }
    for _ in 0..40 {
        mux.packet(0x1FFF, false, &[0xFF; 184]);
    }
    mux.out
}

/// Pictures after `before`, shown at `times`.
fn transport(before: &[Vec<u8>], set: u32, times: &[u64]) -> Vec<u8> {
    let unit = [before.concat(), picture(set)].concat();
    packets(times.iter().map(|time| (unit.clone(), Some(*time))))
}

fn output(program: &OsStr, options: &[&str], entries: &str, path: &Path) -> String {
    let out = Command::new(program)
        .args(options)
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(path)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{path:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn summary(program: &OsStr, options: &[&str], path: &Path) -> String {
    let entries = "stream=r_frame_rate,avg_frame_rate,duration_ts";
    let text = output(program, options, entries, path);
    text.lines().next().unwrap().to_owned()
}

/// Requires the entries of the pinned `ffprobe`, and that they are `expected`.
fn same(name: &str, bytes: &[u8], expected: &str) {
    let (native, reference) = summaries(name, bytes);
    check(name, &native, &reference, expected);
}

/// The entries of `coreav ffprobe` and of the pinned one.
fn summaries(name: &str, bytes: &[u8]) -> (String, String) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-rate-{name}-{}.ts", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let native = summary(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"], &path);
    let reference = summary(test_oracle::require().ffprobe().as_ref(), &[], &path);
    std::fs::remove_file(&path).unwrap();
    (native, reference)
}

/// Requires the average rate and the packet durations of the pinned `ffprobe`,
/// and that they are `expected`: each duration and how many packets have it.
fn same_packets(name: &str, bytes: &[u8], expected: &str) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-packets-{name}-{}.ts", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let entries = "stream=avg_frame_rate:packet=duration";
    let read = |program: &OsStr, options: &[&str]| {
        let text = output(program, options, entries, &path);
        let mut runs: Vec<(&str, u32)> = Vec::new();
        for line in text.lines().map(|line| line.trim_end_matches(',')) {
            match runs.last_mut() {
                Some((last, count)) if *last == line => *count += 1,
                _ => runs.push((line, 1)),
            }
        }
        // The packets come first, then the program's and the stream's rate.
        let (rate, _) = runs.pop().unwrap();
        let counted = runs
            .iter()
            .filter(|(run, _)| !run.is_empty() && *run != rate);
        let counted = counted.map(|(run, count)| format!(" {run}*{count}"));
        format!("{rate}{}", counted.collect::<String>())
    };
    let native = read(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"]);
    let reference = read(test_oracle::require().ffprobe().as_ref(), &[]);
    std::fs::remove_file(&path).unwrap();
    check(name, &native, &reference, expected);
}

fn check(name: &str, native: &str, reference: &str, expected: &str) {
    assert_eq!((native, reference), (expected, expected), "{name}");
}

fn every(step: u64, pictures: u64) -> Vec<u64> {
    (0..pictures).map(|n| n * step).collect()
}

fn with_clock(clock: Clock, times: &[u64]) -> Vec<u8> {
    transport(&[sequence(0, clock), picture_set(0, 0)], 0, times)
}

#[test]
fn h264_rates_follow_the_clock_and_the_times_as_the_pinned_ffmpeg_has_them() {
    let missing: Vec<u64> = every(3600, 40)
        .into_iter()
        .filter(|t| t % 25_200 != 0)
        .collect();
    let uneven = |step: u64, count: u64| -> Vec<u64> {
        (0..count).map(|n| step * (n * n + 3 * n) / 2).collect()
    };
    let unsteady = |by: u64| -> Vec<u64> { (0..30).map(|n| 3600 * n + by * (n * n % 3)).collect() };
    let film: Vec<u64> = (0..30).map(|n| n * 15_015 / 4).collect();
    let cases: &[(&str, Clock, &[u64], &str)] = &[
        ("agree", Some((1, 50)), &every(3600, 30), "25/1,25/1,108000"),
        (
            "ntsc",
            Some((1001, 60_000)),
            &every(3003, 30),
            "30000/1001,30000/1001,90090",
        ),
        (
            "film",
            Some((1001, 48_000)),
            &every(3754, 30),
            "45000/1877,24000/1001,112620",
        ),
        (
            "film-rounded",
            Some((1001, 48_000)),
            &film,
            "24000/1001,24000/1001,112611",
        ),
        (
            "clock-of-fields",
            Some((1, 100)),
            &every(3600, 30),
            "25/1,50/1,108000",
        ),
        (
            "near-15",
            Some((100, 2999)),
            &every(6000, 30),
            "15/1,15/1,180000",
        ),
        (
            "near-49-exactly",
            Some((1, 97)),
            &every(3600, 30),
            "25/1,49/1,108000",
        ),
        (
            "near-240-in-ticks",
            Some((1, 484)),
            &every(3600, 30),
            "25/1,240/1,108000",
        ),
        (
            "near-80",
            Some((100, 16_100)),
            &every(3600, 30),
            "25/1,80/1,108000",
        ),
        (
            "eighty-one",
            Some((100, 16_200)),
            &every(3600, 30),
            "25/1,49982/617,108000",
        ),
        (
            "seventy",
            Some((1, 140)),
            &every(3600, 30),
            "25/1,18000/257,108000",
        ),
        ("slow", Some((5, 1)), &every(3600, 30), "25/1,1/10,108000"),
        (
            "under-1000",
            Some((1, 1999)),
            &every(3600, 30),
            "25/1,1000/1,108000",
        ),
        (
            "from-1000",
            Some((1, 2000)),
            &every(3600, 30),
            "25/1,25/1,108000",
        ),
        ("fast-missing", Some((1, 2000)), &missing, "25/1,0/0,140400"),
        (
            "fast-of-three",
            Some((1, 2000)),
            &every(3600, 3),
            "25/1,0/0,10800",
        ),
        (
            "no-units",
            Some((0, 50)),
            &every(3600, 30),
            "25/1,25/1,108000",
        ),
        ("no-clock", None, &every(3600, 30), "25/1,25/1,108000"),
        ("no-clock-missing", None, &missing, "25/1,0/0,140400"),
        ("two", Some((1, 50)), &every(3600, 2), "50/1,0/0,5400"),
        ("one", Some((1, 50)), &[0], "50/1,0/0,1800"),
        (
            "step-of-16",
            Some((1, 50)),
            &uneven(1300, 16),
            "50/1,25/1,177300",
        ),
        (
            "step-of-17",
            Some((1, 50)),
            &uneven(1300, 17),
            "900/13,25/1,198900",
        ),
        (
            "step-of-181-ticks",
            Some((1, 50)),
            &uneven(181, 30),
            "90000/181,25/1,84165",
        ),
        (
            "step-of-180-ticks",
            Some((1, 50)),
            &uneven(180, 30),
            "50/1,25/1,85320",
        ),
        (
            "nearly-steady",
            Some((1, 50)),
            &unsteady(760),
            "25/1,25/1,108760",
        ),
        (
            "less-steady",
            Some((1, 50)),
            &unsteady(820),
            "50/1,25/1,107020",
        ),
        (
            "unsteady",
            Some((1, 50)),
            &unsteady(977),
            "50/1,25/1,107177",
        ),
        (
            "unsteady-no-clock",
            None,
            &unsteady(977),
            "90000/1,0/0,105378",
        ),
        ("ticks", Some((1, 180_000)), &every(1, 30), "90000/1,0/0,30"),
    ];
    for (name, clock, times, expected) in cases {
        same(name, &with_clock(*clock, times), expected);
    }
}

/// A timing message whose `pic_struct` is `structure`: 7 shows a frame twice,
/// 8 three times.
fn timing_message(structure: u32) -> Vec<u8> {
    let nal = Nal::new(0x06).u(1, 8).u(1, 8).u(structure, 4);
    nal.u(0, 2).align().end()
}

#[test]
fn a_repeated_picture_and_an_unused_clock_leave_the_h264_rates_alone() {
    let clock = sequence(0, Some((1, 50)));
    let sets = [clock.clone(), picture_set(0, 0), timing_message(7)];
    same(
        "twice",
        &transport(&sets, 0, &every(3600, 30)),
        "25/1,25/1,108000",
    );
    let sets = [
        clock,
        sequence(1, Some((1, 60))),
        picture_set(0, 0),
        picture_set(1, 1),
    ];
    same(
        "second-set",
        &transport(&sets, 1, &every(3000, 30)),
        "30/1,30/1,90000",
    );
    same(
        "first-set",
        &transport(&sets, 0, &every(3000, 30)),
        "30/1,25/1,90000",
    );
}

#[test]
fn h264_repeated_pictures_and_fields_count_in_the_average_as_the_pinned_ffmpeg_has_it() {
    // Frames of one structure, and then frames of a faster clock.
    let frames = |clock, structure, count: usize, then: usize| {
        let unit = |clock, structure| {
            let sets = [sequence(0, Some(clock)), picture_set(0, 0)].concat();
            [sets, timing_message(structure), picture(0)].concat()
        };
        let units = [
            vec![unit(clock, structure); count],
            vec![unit((1, 60), 0); then],
        ];
        packets(
            units
                .concat()
                .into_iter()
                .zip(every(3600, 400).into_iter().map(Some)),
        )
    };
    let pairs = |clock, count: usize, then: usize| {
        let unit = |clock| {
            let sets = [field_sequence(clock), picture_set(0, 0)].concat();
            [sets, field(false), field(true)].concat()
        };
        let units = [vec![unit(clock); count], vec![unit((1, 60)); then]].concat();
        packets(
            units
                .into_iter()
                .zip(every(3600, 400).into_iter().map(Some)),
        )
    };
    for (name, bytes, expected) in [
        ("eight-twice", frames((1, 60), 7, 8, 0), "25/1,55/2,28800"),
        ("eight-thrice", frames((1, 48), 8, 8, 0), "25/1,64/3,28800"),
        (
            "twice-then-once",
            frames((1, 50), 7, 52, 200),
            "25/1,26/1,907200",
        ),
        (
            "three-fields-then-two",
            frames((1, 50), 5, 77, 200),
            "25/1,51/2,997200",
        ),
        ("pairs", pairs((17_985, 592_817), 30, 0), "25/1,67/4,108000"),
        (
            "pairs-then-faster",
            pairs((1, 50), 76, 200),
            "25/1,27/1,993600",
        ),
        (
            "pairs-for-five-seconds",
            pairs((1, 50), 126, 200),
            "25/1,25/1,1173600",
        ),
    ] {
        same(name, &bytes, expected);
    }
}

/// Which parameter sets a picture carries.
#[derive(Clone, Copy)]
enum Sent {
    /// All of them, with every picture.
    Always,
    /// All of them, with the first picture only.
    First,
    /// Its own, with the first of the pictures in a row that name it.
    Own,
}

/// Pictures `step` ticks apart that name the sets of `order` by turns, each a
/// count and an index of `clocks`.
fn switching(clocks: &[Clock], order: &[(usize, u32)], step: u64, sent: Sent) -> Vec<u8> {
    let set = |id: u32, clock: Clock| [sequence(id, clock), picture_set(id, id)].concat();
    let sets: Vec<Vec<u8>> = (0..)
        .zip(clocks)
        .map(|(id, clock)| set(id, *clock))
        .collect();
    let mut units = Vec::new();
    for (count, id) in order {
        for n in 0..*count {
            let carried = match sent {
                Sent::Always => sets.concat(),
                Sent::First if units.is_empty() => sets.concat(),
                Sent::Own if n == 0 => sets[*id as usize].clone(),
                _ => Vec::new(),
            };
            let time = units.len() as u64 * step;
            units.push(([carried, picture(*id)].concat(), Some(time)));
        }
    }
    packets(units.into_iter())
}

/// Pictures by turns, each a count and a clock, that state that none is
/// reordered, so that `coreav` reads no further for that.
fn ordered(order: &[(usize, (u32, u32))]) -> Vec<u8> {
    let unit = |clock| [ordered_sequence(clock), picture_set(0, 0), picture(0)].concat();
    let units = order
        .iter()
        .flat_map(|(count, clock)| vec![unit(*clock); *count]);
    packets(units.zip((0..).map(|n| Some(n * 3600))))
}

#[test]
fn h264_packets_and_their_average_follow_each_pictures_clock_as_the_pinned_ffmpeg_has_them() {
    let (c25, c30) = (Some((1, 50)), Some((1, 60)));
    let sent = |sent| move |order: &[(usize, u32)]| switching(&[c25, c30], order, 3600, sent);
    let (all, once) = (sent(Sent::Always), sent(Sent::Own));
    let first = sent(Sent::First);
    let ntsc = Some((1001, 48_000));
    let cases: &[(&str, Vec<u8>, &str)] = &[
        (
            "second-picture",
            all(&[(1, 1), (29, 0)]),
            "25/1 3000*1 3600*29",
        ),
        ("halfway", all(&[(15, 1), (15, 0)]), "25/1 3000*15 3600*15"),
        (
            "there-and-back",
            all(&[(10, 1), (10, 0), (10, 1)]),
            "28/1 3000*10 3600*10 3000*10",
        ),
        (
            "sent-first",
            first(&[(10, 1), (20, 0)]),
            "25/1 3000*10 3600*20",
        ),
        (
            "sent-once",
            once(&[(10, 1), (20, 0)]),
            "25/1 3000*10 3600*20",
        ),
        (
            "to-fast",
            switching(
                &[c25, Some((1, 4000))],
                &[(10, 0), (10, 1)],
                3600,
                Sent::Always,
            ),
            "25/1 3600*10 N/A*10",
        ),
        (
            "from-fast",
            switching(
                &[c25, Some((1, 4000))],
                &[(10, 1), (10, 0)],
                3600,
                Sent::Always,
            ),
            "25/1 N/A*10 3600*10",
        ),
        (
            "between-fast",
            switching(
                &[c25, Some((1, 4000)), c30],
                &[(6, 0), (6, 1), (6, 2), (6, 1)],
                3600,
                Sent::Always,
            ),
            "111/4 3600*6 N/A*6 3000*6 N/A*6",
        ),
        (
            "fast-then-two",
            switching(
                &[c30, Some((1, 4000))],
                &[(5, 1), (2, 0)],
                3600,
                Sent::Always,
            ),
            "30/1 N/A*5 3000*2",
        ),
        (
            "one-between-fast",
            switching(
                &[c30, Some((1, 4000))],
                &[(5, 1), (1, 0), (5, 1)],
                3600,
                Sent::Always,
            ),
            "30/1 N/A*5 3000*1 N/A*5",
        ),
        (
            "no-clock-then-two",
            switching(&[c30, None], &[(5, 1), (2, 0)], 3600, Sent::Always),
            "30/1 3000*7",
        ),
        (
            "to-no-clock",
            switching(&[c25, None], &[(10, 0), (10, 1)], 3600, Sent::Always),
            "25/1 3600*20",
        ),
        (
            "from-no-clock",
            switching(&[c25, None], &[(10, 1), (10, 0)], 3600, Sent::Always),
            "25/1 3600*20",
        ),
        (
            "odd",
            switching(
                &[Some((1, 140)), Some((1, 170))],
                &[(10, 0), (20, 1)],
                3600,
                Sent::Always,
            ),
            "80/1 1285*10 1058*20",
        ),
        (
            "after-five-seconds",
            all(&[(152, 1), (28, 0)]),
            "25/1 3000*152 3600*28",
        ),
        ("later", all(&[(153, 1), (27, 0)]), "30/1 3000*153 3600*27"),
        (
            "fast-after-five-seconds",
            switching(
                &[Some((1, 100)), Some((1, 4000)), c30],
                &[(252, 0), (27, 1), (61, 2)],
                1800,
                Sent::Always,
            ),
            "50/1 1800*252 N/A*27 3000*61",
        ),
        (
            "fast-within-five-seconds",
            switching(
                &[Some((1, 100)), Some((1, 4000)), c30],
                &[(251, 0), (28, 1), (61, 2)],
                1800,
                Sent::Always,
            ),
            "30/1 1800*251 N/A*28 3000*61",
        ),
        (
            "fast-to-five-seconds",
            switching(
                &[Some((1, 2000)), Some((1, 96))],
                &[(126, 0), (40, 1)],
                3600,
                Sent::Always,
            ),
            "48/1 N/A*126 1875*40",
        ),
        (
            "fast-past-five-seconds",
            switching(
                &[Some((1, 2000)), Some((1, 96))],
                &[(127, 0), (40, 1)],
                3600,
                Sent::Always,
            ),
            "25/1 N/A*127 1875*40",
        ),
        (
            "slow-at-five-seconds",
            switching(
                &[Some((1, 2000)), c25, c30],
                &[(125, 0), (1, 1), (40, 2)],
                3600,
                Sent::Always,
            ),
            "30/1 N/A*125 3600*1 3000*40",
        ),
        (
            "slow-after-five-seconds",
            switching(
                &[Some((1, 2000)), c30, c25],
                &[(126, 0), (1, 1), (40, 2)],
                3600,
                Sent::Always,
            ),
            "25/1 N/A*126 3000*1 3600*40",
        ),
        (
            "joined-after-fast",
            [
                with_clock(Some((1, 2000)), &every(3600, 200)),
                with_clock(Some((1, 100)), &every(1800, 150)),
            ]
            .concat(),
            "25/1 N/A*200 1800*150",
        ),
        (
            "slow-second",
            switching(
                &[Some((1970, 21_517)), Some((1330, 16_699)), Some((7, 400))],
                &[(10, 0), (5, 1), (12, 0), (20, 2)],
                3600,
                Sent::Always,
            ),
            "49/6 16479*10 14336*5 16479*12 3150*20",
        ),
        (
            "slow-second-then-many",
            ordered(&[(2, (1, 10)), (148, (1, 60)), (100, (1, 50))]),
            "25/1 18000*2 3000*148 3600*100",
        ),
        (
            "mean-of-26",
            all(&[(102, 0), (98, 1)]),
            "26/1 3600*102 3000*98",
        ),
        (
            "ntsc-tie",
            switching(&[c25, ntsc], &[(127, 0), (20, 1)], 3600, Sent::Always),
            "25/1 3600*127 3753*20",
        ),
        (
            "joined",
            [
                with_clock(c30, &every(3000, 90)),
                with_clock(c25, &every(3600, 75)),
            ]
            .concat(),
            "25/1 3000*90 3600*75",
        ),
    ];
    for (name, bytes, expected) in cases {
        same_packets(name, bytes, expected);
    }
}

#[test]
fn h264_times_rounded_to_a_fast_clock_keep_their_average_as_the_pinned_ffmpeg_has_it() {
    let rounded = |num: u64, den: u64| -> Vec<u64> {
        (0..40)
            .map(|n| (n * 1000 * den + num / 2) / num * 90)
            .collect()
    };
    let fast = Some((1, 2000));
    let late = |by: u64| {
        let mut times = every(3600, 40);
        times[39] += by;
        times
    };
    let cases: &[(&str, Clock, &[u64], &str)] = &[
        (
            "ms-film",
            fast,
            &rounded(24_000, 1001),
            "24000/1001,24000/1001,150183",
        ),
        ("ms-24", fast, &rounded(24, 1), "24/1,24/1,150000"),
        (
            "ms-ntsc",
            fast,
            &rounded(30_000, 1001),
            "30000/1001,30000/1001,120093",
        ),
        (
            "ms-60-ntsc",
            fast,
            &rounded(60_000, 1001),
            "60000/1001,60000/1001,60091",
        ),
        (
            "ms-no-clock",
            None,
            &rounded(24_000, 1001),
            "24000/1001,24000/1001,150183",
        ),
        ("a-tick-each", fast, &late(39), "25/1,25/1,144039"),
        ("over-a-tick-each", fast, &late(40), "25/1,0/0,144040"),
        ("four", fast, &every(3600, 4), "25/1,25/1,14400"),
        ("hundreds", None, &every(900, 40), "100/1,100/1,36000"),
        ("ticks-no-clock", None, &every(1, 40), "90000/1,0/0,40"),
        (
            "units-2-31",
            Some((1 << 31, 60)),
            &every(3600, 30),
            "25/1,25/1,108000",
        ),
        (
            "film-12",
            Some((1001, 24_000)),
            &every(7508, 8),
            "12000/1001,12000/1001,60063",
        ),
        (
            "film-48",
            Some((1001, 96_000)),
            &rounded(48_000, 1001)[..8],
            "48/1,48000/1001,15015",
        ),
        (
            "steps-of-120",
            Some((1, 50)),
            &[0, 750, 1501, 2250, 3001, 3750],
            "120/1,25/1,4500",
        ),
        (
            "steps-of-60",
            Some((1, 50)),
            &[0, 1500, 3001, 4500, 6001, 7500],
            "60/1,25/1,9000",
        ),
        (
            "every-third",
            Some((1, 50)),
            &every(10_800, 13),
            "25/3,25/1,140400",
        ),
        (
            "three-of-100",
            Some((1, 200)),
            &every(900, 3),
            "200/1,100/1,2250",
        ),
        (
            "near-half",
            Some((1, 50)),
            &[0, 3000, 6000, 15_000],
            "30/1,25/1,18000",
        ),
        (
            "over-1-in-100",
            Some((100, 16_168)),
            &every(3600, 30),
            "25/1,30000/371,108000",
        ),
        (
            "closest-terms",
            Some((319, 22_055)),
            &every(3600, 5),
            "25/1,54733/1583,18000",
        ),
        (
            "large-terms",
            Some((601, 180_000)),
            &every(3600, 30),
            "25/1,59451/397,108000",
        ),
    ];
    for (name, clock, times, expected) in cases {
        same(name, &with_clock(*clock, times), expected);
    }
    let slower: Vec<u64> = (0..100u64)
        .map(|n| n * 3000 + n.saturating_sub(70) * 600)
        .collect();
    let ordered = [ordered_sequence((1, 60)), picture_set(0, 0)];
    let restarted = [every(900, 60), every(3600, 20)].concat();
    let later = every(3000, 40).into_iter().map(|time| time + 457_200);
    let later: Vec<u64> = every(3600, 127).into_iter().chain(later).collect();
    // Steps of 41 and 42 milliseconds.
    let film: Vec<u64> = (0..40).map(|n| n * 1001 / 24 * 90).collect();
    let film = with_clock(Some((1, 2_000_000)), &film);
    let unnamed = [sequence(0, Some((1, 50))), picture_set(0, 0)];
    let twice: Vec<u64> = every(3003, 6).iter().flat_map(|t| [*t, *t]).collect();
    for (name, bytes, expected) in [
        (
            "times-twice",
            with_clock(None, &twice),
            "30000/1001,30000/1001,18018",
        ),
        (
            "under-0.8",
            with_clock(Some((1, 50)), &[0, 6000, 6274, 12_000, 18_000]),
            "30/1,25/1,21000",
        ),
        (
            "over-0.8",
            with_clock(Some((1, 50)), &[0, 3600, 7200, 10_800, 14_400, 15_226]),
            "287/12,25/1,18989",
        ),
        (
            "uneven",
            with_clock(Some((1, 50)), &[0, 3243, 10_800, 25_200, 39_600, 54_000]),
            "149/12,25/1,61248",
        ),
        (
            "uneven-close",
            with_clock(Some((1, 50)), &[0, 832, 5400, 7200, 14_400]),
            "40/1,25/1,16650",
        ),
        (
            "three-near",
            with_clock(None, &[0, 3243, 6487]),
            "111/4,0/0,9730",
        ),
        (
            "three-uneven",
            with_clock(Some((1, 60)), &[0, 3000, 15_000]),
            "30/1,30/1,18000",
        ),
        (
            "ticks-units-2-31",
            with_clock(Some((1 << 31, 180_000)), &every(1, 20)),
            "90000/1,0/0,20",
        ),
        (
            "steps-after-64",
            transport(&ordered, 0, &slower),
            "150/1,30/1,315000",
        ),
        (
            "steps-after-five-seconds",
            with_clock(fast, &later),
            "25/1,25/1,577800",
        ),
        ("restarted-uneven", film.repeat(2), "24000/1001,0/0,150093"),
        (
            "restarted-no-clock",
            with_clock(None, &restarted),
            "100/1,0/0,69300",
        ),
        (
            "unnamed",
            transport(&unnamed, 1, &every(3600, 30)),
            "25/1,25/1,108000",
        ),
    ] {
        same(name, &bytes, expected);
    }
}

/// How the fields of a frame are packed.
#[derive(Clone, Copy)]
enum Pair {
    /// One PES packet for both.
    Together,
    /// One each, and only the first states its time.
    FirstTimed,
    /// One each, half a frame apart.
    Timed,
}

/// 32 frames of two fields, `step` ticks apart.
fn fields(clock: (u32, u32), step: u64, pair: Pair) -> Vec<u8> {
    let sets = [field_sequence(clock), picture_set(0, 0)].concat();
    let units = (0..32).flat_map(|n| {
        let first = [sets.clone(), field(false)].concat();
        let time = n * step;
        match pair {
            Pair::Together => vec![([first, field(true)].concat(), Some(time))],
            Pair::FirstTimed => vec![(first, Some(time)), (field(true), None)],
            Pair::Timed => vec![(first, Some(time)), (field(true), Some(time + step / 2))],
        }
    });
    packets(units)
}

#[test]
fn h264_field_pictures_keep_their_rates_and_duration() {
    let ntsc = (1001, 60_000);
    for (name, clock, step, pair, expected) in [
        ("fields", (1, 50), 3600, Pair::Timed, "50/1,25/1,115200"),
        (
            "fields-first-timed",
            (1, 50),
            3600,
            Pair::FirstTimed,
            "25/1,25/1,115200",
        ),
        (
            "fields-together",
            (1, 50),
            3600,
            Pair::Together,
            "25/1,25/1,115200",
        ),
        (
            "fields-ntsc",
            ntsc,
            3003,
            Pair::Timed,
            "60000/1001,30000/1001,96095",
        ),
        (
            "fields-ntsc-together",
            ntsc,
            3003,
            Pair::Together,
            "30000/1001,30000/1001,96096",
        ),
        (
            "fields-other",
            ntsc,
            1800,
            Pair::Together,
            "50/1,30000/1001,57600",
        ),
        (
            "fields-other-first",
            ntsc,
            1800,
            Pair::FirstTimed,
            "50/1,30000/1001,57600",
        ),
        (
            "fields-other-slow",
            (2, 25),
            3753,
            Pair::Together,
            "10000/417,25/4,120096",
        ),
        (
            "fields-other-3600",
            ntsc,
            3600,
            Pair::Together,
            "25/1,30000/1001,115200",
        ),
        (
            "fields-fast",
            (1, 2000),
            3003,
            Pair::Together,
            "30000/1001,30000/1001,96096",
        ),
        (
            "fields-120",
            (1001, 120_000),
            1800,
            Pair::Together,
            "50/1,60000/1001,57600",
        ),
        (
            "fields-60",
            (1, 60),
            3600,
            Pair::Together,
            "25/1,30/1,115200",
        ),
        (
            "fields-double",
            (1, 100),
            3600,
            Pair::Together,
            "25/1,50/1,115200",
        ),
    ] {
        same(name, &fields(clock, step, pair), expected);
    }
    // The second half comes hours later.
    let sets = [field_sequence((1, 50)), picture_set(0, 0)].concat();
    let unit = [
        sets,
        field(false),
        vec![0, 0, 0, 1, 0x09, 0xF0],
        field(true),
    ]
    .concat();
    let times = (0..244).map(|n| n * 3600 + n / 122 * 3_000_000_001);
    let later = packets(times.map(|time| (unit.clone(), Some(time))));
    same("fields-later", &later, "50/1,25/1,3000876601");
}

/// Requires the times of the first six packets of the pinned `ffprobe`, less
/// the first second, and its rates and duration, and that they are `expected`.
fn same_times(name: &str, bytes: &[u8], expected: &str) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-times-{name}-{}.ts", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let read = |program: &OsStr, options: &[&str]| {
        let text = output(program, options, "packet=pts,dts", &path);
        let time = |time: &str| {
            let time = time.parse::<i64>();
            time.map_or("-".to_owned(), |time| (time - 90_000).to_string())
        };
        let packets = text.lines().take(6).map(|line| {
            let mut times = line.split(',').map(time);
            format!(" {}/{}", times.next().unwrap(), times.next().unwrap())
        });
        let packets: String = packets.collect();
        summary(program, options, &path) + &packets
    };
    let native = read(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"]);
    let reference = read(test_oracle::require().ffprobe().as_ref(), &[]);
    std::fs::remove_file(&path).unwrap();
    check(name, &native, &reference, expected);
}

/// How the frames of a stream are coded.
#[derive(Clone, Copy, PartialEq)]
enum Coding {
    TopFirst,
    BottomFirst,
    Frames,
    Adaptive,
}

/// A stream of 60 pictures with a buffer model.
#[derive(Clone, Copy)]
struct Buffered {
    clock: (u32, u32),
    coding: Coding,
    /// Pictures to a stated time, in one PES packet unless `apart`.
    together: u32,
    apart: bool,
    /// Ticks from the start of a buffering period to the next.
    period: u32,
    reorder: bool,
}

const FIELDS: Buffered = Buffered {
    clock: (1, 50),
    coding: Coding::TopFirst,
    together: 2,
    apart: false,
    period: 1000,
    reorder: false,
};

/// Each picture has the delays that `stated` gives for its tick, if any.
fn buffered(stream: Buffered, stated: impl Fn(u32) -> Option<(u32, u32)>) -> Vec<u8> {
    let Buffered {
        clock: (units, scale),
        coding,
        together,
        ..
    } = stream;
    let adaptive = coding == Coding::Adaptive;
    let sets = buffered_sequence(stream.clock, adaptive, stream.reorder);
    let sets = [sets, picture_set(0, 0)].concat();
    let (top, bottom) = ((1, field(false)), (2, field(true)));
    let (each, coded) = match coding {
        Coding::TopFirst => (1, vec![top, bottom]),
        Coding::BottomFirst => (1, vec![bottom, top]),
        Coding::Frames => (2, vec![(3, frame(false))]),
        Coding::Adaptive => (2, vec![(3, frame(true))]),
    };
    let mut out: Vec<(Vec<u8>, Option<u64>)> = Vec::new();
    for (number, (structure, slice)) in (0..60).zip(coded.iter().cycle()) {
        let tick = number * each;
        let message = stated(tick).map(|(removal, output)| delays(removal, output, *structure));
        let mut unit = if number == 0 {
            sets.clone()
        } else {
            Vec::new()
        };
        if tick % stream.period == 0 {
            unit.extend(buffering());
        }
        unit.extend(message.unwrap_or_default());
        unit.extend(slice);
        let time = u64::from(tick) * 90_000 * u64::from(units) / u64::from(scale);
        let first = number % together == 0;
        match out.last_mut() {
            Some((last, _)) if !first && !stream.apart => {
                last.extend([0, 0, 0, 1, 0x09, 0xF0]);
                last.extend(unit);
            }
            _ => out.push((unit, first.then_some(time))),
        }
    }
    packets(out.into_iter())
}

#[test]
fn h264_pictures_without_a_time_take_their_stated_delays_as_the_pinned_ffmpeg_has_them() {
    let counted = |tick: u32| Some((tick, 0));
    let ntsc = Buffered {
        clock: (1001, 60_000),
        ..FIELDS
    };
    let apart = Buffered {
        coding: Coding::BottomFirst,
        apart: true,
        ..ntsc
    };
    let six = Buffered {
        together: 6,
        ..FIELDS
    };
    let frames = Buffered {
        coding: Coding::Frames,
        together: 3,
        ..ntsc
    };
    let adaptive = Buffered {
        clock: (1001, 48_000),
        coding: Coding::Adaptive,
        ..frames
    };
    let bottom = Buffered {
        coding: Coding::BottomFirst,
        ..FIELDS
    };
    let periods = Buffered { period: 4, ..six };
    // Delays that start again without the message for a buffering period.
    let fast = Buffered {
        clock: (1001, 120_000),
        ..six
    };
    let reordered = Buffered {
        reorder: true,
        ..FIELDS
    };
    let first = |tick: u32| (tick % 2 == 0).then_some((tick, 0));
    let from_period = |tick: u32| Some((if tick == 0 { 0 } else { (tick - 1) % 4 + 1 }, 0));
    for (name, bytes, expected) in [
        (
            "delays-top",
            buffered(FIELDS, counted),
            "50/1,25/1,106200 0/0 1800/1800 3600/3600 5400/5400 7200/7200 9000/9000",
        ),
        (
            "delays-bottom",
            buffered(bottom, counted),
            "50/1,25/1,106200 0/0 1800/1800 3600/3600 5400/5400 7200/7200 9000/9000",
        ),
        (
            "delays-ntsc",
            buffered(ntsc, counted),
            "60000/1001,30000/1001,88588 0/0 1502/1502 3003/3003 4505/4505 6006/6006 7508/7508",
        ),
        (
            "delays-apart",
            buffered(apart, counted),
            "60000/1001,30000/1001,88588 0/0 1502/1502 3003/3003 4505/4505 6006/6006 7508/7508",
        ),
        (
            "delays-unstated",
            buffered(FIELDS, |_| None),
            "25/1,25/1,108000 0/0 -/- 3600/3600 -/- 7200/7200 -/-",
        ),
        (
            "delays-first-stated",
            buffered(FIELDS, first),
            "25/1,25/1,108000 0/0 -/- 3600/3600 -/- 7200/7200 -/-",
        ),
        (
            "delays-shown-later",
            buffered(ntsc, |tick| Some((tick, tick % 2))),
            "60000/1001,30000/1001,88588 0/0 3004/1502 3003/3003 6007/4505 6006/6006 9010/7508",
        ),
        (
            "delays-reordered",
            buffered(reordered, |tick| Some((tick, 2))),
            "50/1,25/1,106200 0/- 5400/1800 3600/3600 9000/5400 7200/7200 12600/9000",
        ),
        (
            "delays-halved",
            buffered(six, |tick| Some((tick / 2, 0))),
            "50/1,25/1,99000 0/0 0/0 1800/1800 1800/1800 3600/3600 3600/3600",
        ),
        (
            "delays-periods",
            buffered(periods, from_period),
            "50/1,25/1,99000 0/0 1800/1800 3600/3600 5400/5400 7200/7200 9000/9000",
        ),
        (
            "delays-frames",
            buffered(frames, counted),
            "30000/1001,30000/1001,174174 0/0 3003/3003 6006/6006 9009/9009 12012/12012 15015/15015",
        ),
        (
            "delays-adaptive",
            buffered(adaptive, counted),
            "24000/1001,24000/1001,217716 0/0 3754/3754 7508/7508 11261/11261 15015/15015 18769/18769",
        ),
        (
            "delays-frames-unstated",
            buffered(frames, |_| None),
            "10000/1001,30000/1001,180180 0/0 -/- -/- 9009/9009 -/- -/-",
        ),
        (
            "delays-period-lost",
            buffered(fast, |tick| Some((tick % 20, 0))),
            "120/1,60000/1001,41290 0/0 751/751 1502/1502 2252/2252 3003/3003 3754/3754",
        ),
        (
            "delays-messages-lost",
            buffered(fast, |tick| (tick % 7 != 6).then_some((tick % 20, 0))),
            "120/1,60000/1001,41290 0/0 751/751 1502/1502 2252/2252 3003/3003 3754/3754",
        ),
        (
            "delays-adaptive-period-lost",
            buffered(adaptive, |tick| Some((tick % 20, 0))),
            "24000/1001,24000/1001,217716 0/0 3754/3754 7508/7508 11261/11261 15015/15015 18769/18769",
        ),
    ] {
        same_times(name, &bytes, expected);
    }
}

#[test]
fn h264_times_that_jump_keep_the_duration_of_the_pinned_ffmpeg() {
    let clock = Some((1, 60));
    let jump = |at: usize, by: u64| -> Vec<u64> {
        let times = every(3000, 90).into_iter().enumerate();
        times
            .map(|(n, time)| time + if n >= at { by } else { 0 })
            .collect()
    };
    for (name, times, expected) in [
        ("late-third", vec![0, 3000, 51_000], "30/1,30/1,54000"),
        (
            "jump",
            every(3003, 24)
                .iter()
                .map(|t| if *t > 3003 { t + (1 << 32) } else { *t })
                .collect(),
            "30000/1001,30/1,4295039368",
        ),
        ("uneven-jump", jump(20, 50_500), "180/1,30/1,318000"),
    ] {
        same(name, &with_clock(clock, &times), expected);
    }
    // By less than half a second.
    let back: Vec<u64> = every(3000, 6).iter().map(|time| time + 9000).collect();
    let stepped = [every(1800, 12), back].concat();
    same(
        "back",
        &with_clock(Some((1, 100)), &stepped),
        "150/1,50/1,24600",
    );
    let first = with_clock(clock, &every(3000, 90));
    let again: Vec<u64> = every(3000, 90).iter().map(|time| time + 700).collect();
    same(
        "joined-late",
        &[first, with_clock(clock, &again)].concat(),
        "30/1,30/1,270700",
    );
}

#[test]
fn joined_h264_clips_timed_in_milliseconds_keep_their_average_as_the_pinned_ffmpeg_has_it() {
    let rounded = |(num, den): (u64, u64), pictures: u64| -> Vec<u64> {
        (0..pictures)
            .map(|n| (n * 1000 * den + num / 2) / num * 90)
            .collect()
    };
    let (milliseconds, microseconds) = (Some((1, 2000)), Some((1, 2_000_000)));
    for (name, clock, rate, pictures, expected) in [
        (
            "joined-25",
            milliseconds,
            (25, 1),
            [50, 25],
            "25/1,25/1,180000",
        ),
        (
            "joined-film",
            milliseconds,
            (24_000, 1001),
            [24, 48],
            "24000/1001,24000/1001,180153",
        ),
        (
            "joined-ntsc",
            milliseconds,
            (30_000, 1001),
            [90, 30],
            "30000/1001,30000/1001,270303",
        ),
        (
            "joined-50",
            milliseconds,
            (50, 1),
            [150, 150],
            "50/1,50/1,270000",
        ),
        (
            "joined-microseconds",
            microseconds,
            (25, 1),
            [50, 25],
            "25/1,25/1,180000",
        ),
    ] {
        let clip = |pictures| with_clock(clock, &rounded(rate, pictures));
        same(name, &pictures.map(clip).concat(), expected);
    }
}

/// Pictures without a clock, `step` ticks apart, in groups of four that hold two
/// back, timed in multiples of `unit` ticks. As from VideoToolbox where `late`:
/// of each group two state no decoding time, one of them a tick after the
/// picture before it.
fn grouped(step: u64, unit: u64, pictures: u64, late: bool) -> Vec<u8> {
    let sets = [reordered_sequence(2), picture_set(0, 0)].concat();
    stamped((0..pictures).map(|n| {
        let headers = if n == 0 { &sets[..] } else { &[] };
        let start = n.saturating_sub(1) / 4 * 4 * step;
        let (shown, decoded) = match (n, (n + 3) % 4) {
            (0, _) if late => (step, 0),
            (0, _) => (2 * step, 0),
            (_, 0) if late => (start + 5 * step, start + step),
            (_, 1) if late => (start + 3 * step, start + 2 * step),
            (_, 2) if late => (start + 2 * step + 1, start + 2 * step + 1),
            (_, 3) if late => (start + 4 * step, start + 4 * step),
            (_, place) => (start + [6, 4, 3, 5][place as usize] * step, n * step),
        };
        let [shown, decoded] = [shown, decoded].map(|time| time / unit * unit);
        let decoded = Some(decoded).filter(|time| *time != shown);
        ([headers, &picture(0)].concat(), Some((shown, decoded)))
    }))
}

/// A step back in the times: `ffprobe`'s rule for the average is not known
/// (docs/design/compat-cli.md).
#[test]
fn h264_without_a_clock_averages_the_decoding_times_that_the_pinned_ffmpeg_rebuilds() {
    let unit = [reordered_sequence(1), picture_set(0, 0), picture(0)].concat();
    // Each picture is shown in the place of another, and states when it decodes.
    let shown = |place: &dyn Fn(u64) -> u64, late: u64| {
        let times = (0..60).map(|n| (3003 * (place(n) + late), Some(3003 * n)));
        stamped(times.map(|times| (unit.clone(), Some(times))))
    };
    let pair = |n: u64| if n % 2 == 0 { n - 1 } else { n + 1 };
    let all = |n: u64| if n == 0 || n == 59 { n } else { pair(n) };
    let groups = |n: u64| if n % 12 % 11 == 0 { n } else { pair(n) };
    let once = |n: u64| if n / 2 == 10 { n ^ 1 } else { n };
    let two = [reordered_sequence(2), picture_set(0, 0)];
    let twice = |n: u64| if (1..5).contains(&n) { pair(n) } else { n };
    for (name, bytes, expected) in [
        (
            "rebuilt-few",
            transport(&two, 0, &every(3003, 4)),
            "30000/1001,30000/1001,12012",
        ),
        (
            "rebuilt-late",
            shown(&all, 0),
            "30000/1001,30000/1001,180180",
        ),
        (
            "rebuilt-late-groups",
            shown(&groups, 0),
            "30000/1001,0/0,180180",
        ),
        (
            "rebuilt-late-once",
            shown(&once, 0),
            "30000/1001,0/0,180180",
        ),
        (
            "rebuilt-late-twice",
            shown(&twice, 0),
            "30000/1001,30000/1001,180180",
        ),
        (
            "rebuilt-early-groups",
            shown(&groups, 1),
            "30000/1001,30000/1001,180180",
        ),
        (
            "rebuilt-early-twice",
            shown(&twice, 2),
            "30000/1001,30000/1001,180180",
        ),
    ] {
        same(name, &bytes, expected);
    }
    for (name, bytes, expected) in [
        ("grouped", grouped(1500, 1, 400, false), "60/1,60/1,601500"),
        (
            "grouped-late-short",
            grouped(1500, 1, 279, true),
            "60/1,60/1,421500",
        ),
        (
            "grouped-ms",
            grouped(1500, 90, 400, false),
            "60/1,60/1,601530",
        ),
        (
            "grouped-late-end",
            grouped(1500, 1, 301, true),
            "60/1,60/1,451500",
        ),
        (
            "grouped-late",
            grouped(1500, 1, 331, true),
            "60/1,0/0,499500",
        ),
    ] {
        same(name, &bytes, expected);
    }
}

#[test]
fn h264_averages_after_a_step_back_that_differ_from_the_pinned_ffmpeg() {
    let mut swapped = every(3600, 40);
    swapped.swap(20, 21);
    let restarted = [every(900, 60), every(3600, 20)].concat();
    let clip = with_clock(None, &every(3600, 40));
    for (name, bytes, native, reference) in [
        (
            "out-of-order",
            with_clock(Some((1, 2000)), &swapped),
            "25/1,25/1,144000",
            "25/1,0/0,144000",
        ),
        (
            "restarted",
            with_clock(Some((1, 200_000)), &restarted),
            "100/1,100/1,69300",
            "100/1,0/0,69300",
        ),
        (
            "joined-no-clock",
            [&*clip, &*clip].concat(),
            "25/1,0/0,144000",
            "25/1,25/1,144000",
        ),
        (
            "grouped-late-rate",
            grouped(1800, 1, 280, true),
            "50/1,0/0,505800",
            "50/1,50/1,505800",
        ),
    ] {
        let expected = (native.to_owned(), reference.to_owned());
        assert_eq!(summaries(name, &bytes), expected, "{name}");
    }
}

#[test]
fn h264_rates_end_with_the_picture_past_five_million_bytes_as_the_pinned_ffmpeg_has_them() {
    // Of some 200,400 bytes each, so that the 25th picture is that one.
    let filler = [&[0, 0, 1, 0x0C][..], &[0xFF; 200_000], &[0x80]].concat();
    let heavy = |clocks: &[Clock], times: &[u64], order: &dyn Fn(usize) -> u32| {
        let sets = (0..).zip(clocks);
        let sets =
            sets.flat_map(|(id, clock)| [sequence(id, *clock), picture_set(id, id)].concat());
        let sets: Vec<u8> = sets.collect();
        packets(times.iter().enumerate().map(|(n, time)| {
            let unit = [&*sets, &*picture(order(n)), &*filler].concat();
            (unit, Some(*time))
        }))
    };
    // Rounded to a millisecond, with a picture lost before the `at`th.
    let lost = |at: u64| -> Vec<u64> {
        let shown = |n| if n < at { n } else { n + 1 };
        (0..40)
            .map(|n| (shown(n) * 1_001_000 + 12_000) / 24_000 * 90)
            .collect()
    };
    for (name, at, expected) in [
        ("heavy-lost-after", 25, "24000/1001,24000/1001,153873"),
        ("heavy-lost-in", 24, "24000/1001,0/0,153873"),
    ] {
        let bytes = heavy(&[Some((1, 2000))], &lost(at), &|_| 0);
        same(name, &bytes, expected);
    }
    let (c25, c30, fast) = (Some((1, 50)), Some((1, 60)), Some((1, 2000)));
    for (name, clock, at, expected) in [
        ("heavy-switch-after", c25, 25, "25/1 3600*25 3000*15"),
        ("heavy-switch-in", c25, 24, "30/1 3600*24 3000*16"),
        ("heavy-fast-then-slow", fast, 25, "25/1 N/A*25 3000*15"),
    ] {
        let bytes = heavy(&[clock, c30], &every(3600, 40), &|n| u32::from(n >= at));
        same_packets(name, &bytes, expected);
    }
}

#[test]
fn a_bit_rate_below_one_is_not_available_as_in_the_pinned_ffmpeg() {
    // One picture that lasts 2^30 seconds or more.
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-rate-no-bits-{}.ts", std::process::id()));
    std::fs::write(&path, with_clock(Some((i32::MAX as u32, 1)), &[0])).unwrap();
    let read =
        |program: &OsStr, options: &[&str]| output(program, options, "format=bit_rate", &path);
    let native = read(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"]);
    let reference = read(test_oracle::require().ffprobe().as_ref(), &[]);
    std::fs::remove_file(&path).unwrap();
    check("no-bits", native.trim(), reference.trim(), "N/A");
}

#[test]
fn an_h264_stream_beside_a_slow_one_keeps_its_average() {
    beside("beside-slow", 0, "1/10 30/1");
    // Its last picture does not count as two fields where another stream ends
    // the five seconds.
    beside("twice-beside-slow", 7, "1/10 30/1");
}

/// Requires the average of a stream of pictures with this `pic_struct` that
/// starts after three of another one's, which last ten seconds each.
fn beside(name: &str, structure: u32, expected: &str) {
    let mut mux = Mux::default();
    mux.pat(&[(1, 0x1000)]);
    mux.pmt(0x1000, 1, &[(0x1B, 0x101), (0x1B, 0x102)]);
    let unit = |clock, structure| {
        let start = [vec![0, 0, 0, 1, 0x09, 0xF0], sequence(0, clock)].concat();
        let message = timing_message(structure);
        [start, picture_set(0, 0), message, picture(0)].concat()
    };
    for (n, time) in (0..).zip(every(3600, 40)) {
        if n < 5 {
            let slow = unit(Some((5, 1)), 0);
            mux.pes(0x101, 0xE0, 90_000 + time, &slow, false);
        }
        if n > 2 {
            let other = unit(Some((1, 60)), structure);
            mux.pes(0x102, 0xE1, 90_000 + time, &other, false);
        }
    }
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-rate-{name}-{}.ts", std::process::id()));
    std::fs::write(&path, &mux.out).unwrap();
    let read = |program: &OsStr, options: &[&str]| {
        let text = output(program, options, "stream=avg_frame_rate", &path);
        text.lines().take(2).collect::<Vec<_>>().join(" ")
    };
    let native = read(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"]);
    let reference = read(test_oracle::require().ffprobe().as_ref(), &[]);
    std::fs::remove_file(&path).unwrap();
    check(name, &native, &reference, expected);
}

#[test]
fn the_input_summary_has_the_h264_rates_of_the_pinned_ffmpeg() {
    let pin = test_oracle::require();
    let slower = "settb=1/90000,setpts=N*3000+max(N-70\\,0)*600";
    let cases: &[(&str, &[&str], &str)] = &[
        (
            "milliseconds",
            &["-enc_time_base", "1:1000"],
            "23.98 fps, 23.98 tbr, 90k tbn, start 1.483000",
        ),
        (
            "tick-rate-100",
            &["-bsf:v", "h264_metadata=tick_rate=100"],
            "50 fps, 23.98 tbr, 90k tbn, start 1.483422",
        ),
        (
            "slower-after-70",
            &[
                "-vf",
                slower,
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1:90000",
            ],
            "150 tbr, 90k tbn, start 1.466667",
        ),
    ];
    for (name, options, expected) in cases {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ts-summary-{name}-{}.ts", std::process::id()));
        let source = "testsrc2=size=64x48:rate=24000/1001";
        let made = Command::new(pin.ffmpeg())
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", source])
            .args(["-frames:v", "96", "-c:v", "libx264"])
            .args(*options)
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success(), "{name}");
        let read = |program: &OsStr, options: &[&str]| {
            let out = Command::new(program)
                .args(options)
                .args(["-hide_banner", "-i"])
                .arg(&path)
                .env("COREAV_STRICT_SAFE", "1")
                .output()
                .unwrap();
            let text = String::from_utf8(out.stderr).unwrap();
            let line = text.lines().find(|line| line.contains("Video:")).unwrap();
            line.rsplit_once("], ").unwrap().1.to_owned()
        };
        let native = read(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffmpeg"]);
        let reference = read(pin.ffmpeg().as_ref(), &[]);
        std::fs::remove_file(&path).unwrap();
        check(name, &native, &reference, expected);
    }
}
