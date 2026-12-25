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

/// A sequence of 16x16 pictures, and its clock's `num_units_in_tick` and
/// `time_scale`.
fn sequence(id: u32, clock: Option<(u32, u32)>) -> Vec<u8> {
    let nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8).ue(&[id, 0, 2]);
    let nal = nal.ue(&[1]).u(0, 1).ue(&[0, 0]).u(0b110, 3);
    let Some((units, scale)) = clock else {
        return nal.u(0, 1).end();
    };
    // Usability information with the clock and picture structures.
    let nal = nal.u(0b10_0001, 6).u(units, 32).u(scale, 32);
    nal.u(0b1_0010, 5).end()
}

fn picture_set(id: u32, sequence: u32) -> Vec<u8> {
    let nal = Nal::new(0x68).ue(&[id, sequence]).u(0, 2);
    nal.ue(&[0, 0, 0]).u(0, 3).ue(&[0, 0, 0]).u(0, 3).end()
}

/// An IDR picture of one macroblock of raw samples (`I_PCM`).
fn picture(set: u32) -> Vec<u8> {
    let nal = Nal::new(0x65).ue(&[0, 7, set]).u(0, 4).ue(&[0]);
    let nal = nal.u(0, 2).se(0).ue(&[25]).align();
    (0..384).fold(nal, |nal, _| nal.u(100, 8)).end()
}

/// Each picture in a PES packet of its own, after `before` and shown `times`
/// ticks after the first second.
fn transport(before: &[Vec<u8>], set: u32, times: &[u64]) -> Vec<u8> {
    let mut mux = Mux::default();
    mux.pat(&[(1, 0x1000)]);
    mux.pmt(0x1000, 1, &[(0x1B, 0x101)]);
    for time in times {
        let mut unit = vec![0, 0, 0, 1, 0x09, 0xF0];
        unit.extend(before.concat());
        unit.extend(picture(set));
        mux.pes(0x101, 0xE0, 90_000 + time, &unit, false);
    }
    for _ in 0..40 {
        mux.packet(0x1FFF, false, &[0xFF; 184]);
    }
    mux.out
}

fn summary(program: &OsStr, options: &[&str], path: &Path) -> String {
    let entries = "stream=r_frame_rate,avg_frame_rate,duration_ts";
    let out = Command::new(program)
        .args(options)
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(path)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{path:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines().next().unwrap().to_owned()
}

/// Requires the entries of the pinned `ffprobe`, and that they are `expected`.
fn same(name: &str, bytes: &[u8], expected: &str) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ts-rate-{name}-{}.ts", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let native = summary(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"], &path);
    let reference = summary(test_oracle::require().ffprobe().as_ref(), &[], &path);
    std::fs::remove_file(&path).unwrap();
    assert_eq!((&*native, &*reference), (expected, expected), "{name}");
}

fn every(step: u64, pictures: u64) -> Vec<u64> {
    (0..pictures).map(|n| n * step).collect()
}

fn with_clock(clock: Option<(u32, u32)>, times: &[u64]) -> Vec<u8> {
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
    let cases: &[(&str, Option<(u32, u32)>, &[u64], &str)] = &[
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

#[test]
fn a_repeated_picture_and_an_unused_clock_leave_the_h264_rates_alone() {
    let clock = sequence(0, Some((1, 50)));
    // `pic_struct` 7: the frame is shown twice.
    let twice = Nal::new(0x06).u(1, 8).u(1, 8).u(7, 4).u(0, 2).align().end();
    let sets = [clock.clone(), picture_set(0, 0), twice];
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
