//! What `ffprobe` states of MP4 tracks with unusual edit lists agrees with
//! the pinned FFmpeg.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[allow(dead_code)]
mod edited_mp4;
#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use edited_mp4::{Edit, UNIT, edited, movie_first, table};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The refusal of a command that would go to the fallback.
const REFUSED: i32 = 4;

struct Fixtures(PathBuf);

impl Fixtures {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("edit-lists-{name}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn make(&self, name: &str, options: &[&str]) -> Vec<u8> {
        let path = self.0.join(name);
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(options)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        std::fs::read(path).unwrap()
    }

    /// Two seconds of 25 frames, 512 ticks each, a key frame every `keyint`.
    fn h264(&self, keyint: u32, bframes: u32) -> Vec<u8> {
        let params = format!(
            "keyint={keyint}:scenecut=0:b-adapt=0:b-pyramid=0:bframes={bframes}:open-gop=0"
        );
        self.make(
            &format!("h264-{keyint}-{bframes}.mp4"),
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=25:d=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-threads:v",
                "1",
                "-x264-params",
                &params,
                "-video_track_timescale",
                "12800",
            ],
        )
    }

    /// Two seconds of 48 kHz sound.
    fn sound(&self, name: &str, codec: &str) -> Vec<u8> {
        let source = "sine=f=440:r=48000:d=2";
        self.make(name, &["-f", "lavfi", "-i", source, "-c:a", codec])
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A command's arguments, its input as a path or on a pipe, by each tool.
fn both(options: &[&str], path: Option<&Path>, piped: &[u8]) -> (Output, Output) {
    let mut native = Command::new(env!("CARGO_BIN_EXE_coreav"));
    native.arg("ffprobe").env("COREAV_STRICT_SAFE", "1");
    let mut reference = Command::new(test_oracle::require().ffprobe());
    reference.arg("-hide_banner");
    let run = |mut command: Command| {
        command.args(["-v", "error"]).args(options);
        match path {
            Some(path) => command.arg(path),
            None => command.args(["-i", "pipe:0"]),
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A probe may stop reading before the end.
        let _ = child.stdin.take().unwrap().write_all(piped);
        child.wait_with_output().unwrap()
    };
    (run(native), run(reference))
}

fn same(label: &str, (native, reference): (Output, Output)) -> String {
    assert!(reference.status.success(), "{label}: {reference:?}");
    assert!(native.status.success(), "{label}: {native:?}");
    let text = String::from_utf8(native.stdout).unwrap();
    assert_eq!(text, String::from_utf8_lossy(&reference.stdout), "{label}");
    text
}

const SUMMARY: [&str; 4] = ["-of", "json", "-show_streams", "-show_format"];

/// Movie ticks are milliseconds for video and samples for sound; `ticks` is
/// how many a millisecond, `frame` a fortieth of a second of media.
fn layouts(ticks: u32, second: i32) -> Vec<(&'static str, Vec<Edit>)> {
    let ms = |n: u32| n * ticks;
    let at = |hundredths: i32| second / 100 * hundredths;
    let empty = |n| (ms(n), -1, UNIT);
    vec![
        ("double speed", vec![(ms(500), at(80), 2 * UNIT)]),
        ("half speed", vec![(ms(500), at(80), UNIT / 2)]),
        ("dwell", vec![(ms(500), at(80), 0)]),
        (
            "dwell, then media",
            vec![(ms(500), at(80), 0), (ms(600), at(80), UNIT)],
        ),
        (
            "backwards",
            vec![(ms(400), at(120), UNIT), (ms(400), at(40), UNIT)],
        ),
        (
            "overlap",
            vec![(ms(800), at(40), UNIT), (ms(800), at(80), UNIT)],
        ),
        ("repeat", vec![(ms(400), at(40), UNIT); 3]),
        ("longer than the media", vec![(ms(800), at(40), UNIT); 5]),
        (
            "empty, then two",
            vec![
                empty(300),
                (ms(400), at(120), UNIT),
                (ms(400), at(40), UNIT),
            ],
        ),
        (
            "two empty, then one",
            vec![empty(300), empty(200), (ms(400), at(40), UNIT)],
        ),
        (
            "empty between",
            vec![
                (ms(400), at(40), UNIT),
                empty(300),
                (ms(400), at(120), UNIT),
            ],
        ),
        ("empty after", vec![(ms(400), at(40), UNIT), empty(300)]),
        (
            "rounded one by one",
            vec![
                (ms(337), at(40), UNIT),
                (ms(337), at(80), UNIT),
                (ms(337), at(120), UNIT),
            ],
        ),
    ]
}

#[test]
fn streams_with_unusual_edit_lists_are_described_as_the_pinned_ffmpeg_describes_them() {
    let fixtures = Fixtures::new("streams");
    for (name, file, ticks, second) in [
        ("plain", fixtures.h264(10, 0), 1, 12_800),
        ("key frames only", fixtures.h264(1, 0), 1, 12_800),
        ("reordered", fixtures.h264(10, 2), 1, 12_800),
        ("aac", fixtures.sound("aac.mp4", "aac"), 48, 48_000),
        ("pcm", fixtures.sound("pcm.mov", "pcm_s16le"), 48, 48_000),
    ] {
        for (layout, edits) in layouts(ticks, second) {
            let bytes = edited(&file, &edits, &[]);
            let label = format!("{name}, {layout}");
            let path = fixtures.write("one.mp4", &bytes);
            same(&label, both(&SUMMARY, Some(&path), &[]));
            same(&label, both(&SUMMARY, None, &movie_first(&bytes)));
        }
    }
}

#[test]
fn an_edit_list_lasts_no_longer_than_the_samples_whatever_the_media_header_says() {
    let fixtures = Fixtures::new("header");
    let edits = [(9000, 0, UNIT), (400, 0, UNIT)];
    let mut bytes = edited(&fixtures.h264(10, 0), &edits, &[]);
    let duration = bytes.windows(4).position(|w| w == b"mdhd").unwrap() + 20;
    bytes[duration..duration + 4].copy_from_slice(&100_000u32.to_be_bytes());
    let path = fixtures.write("header.mp4", &bytes);
    let text = same("header", both(&SUMMARY, Some(&path), &[]));
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["streams"][0]["duration_ts"], 25_600);
}

#[test]
fn a_zero_length_edit_list_has_no_format_duration() {
    let fixtures = Fixtures::new("zero");
    let bytes = edited(&fixtures.h264(10, 0), &[(0, 10_240, UNIT)], &[]);
    let path = fixtures.write("zero.mp4", &bytes);
    let text = same("zero", both(&SUMMARY, Some(&path), &[]));
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["streams"][0]["duration"], "0.000000");
    assert!(report["format"].get("duration").is_none());
}

#[test]
fn an_edit_list_that_presents_nothing_leaves_the_stream_undecoded() {
    let fixtures = Fixtures::new("empty");
    for (name, file, ticks) in [
        ("h264", fixtures.h264(10, 2), 1),
        ("aac", fixtures.sound("aac.mp4", "aac"), 48),
    ] {
        for edits in [
            &[(300 * ticks, -1, UNIT)][..],
            &[(300 * ticks, -1, UNIT); 2],
        ] {
            let bytes = edited(&file, edits, &[]);
            let path = fixtures.write("empty.mp4", &bytes);
            let text = same(name, both(&SUMMARY, Some(&path), &[]));
            let report: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(report["streams"][0].get("profile").is_none(), "{name}");
            let (native, _) = both(&SUMMARY, None, &movie_first(&bytes));
            assert_eq!(native.status.code(), Some(REFUSED), "{name}");
        }
    }
}

#[test]
fn the_reordering_depth_follows_the_packets_an_edit_list_repeats() {
    let fixtures = Fixtures::new("depth");
    let file = fixtures.h264(10, 2);
    let entry = ["-of", "csv=p=0", "-show_entries", "stream=has_b_frames"];
    let mut depths = Vec::new();
    for edits in [
        vec![(80, 512, UNIT), (1920, 1536, UNIT)],
        vec![(120, 512, UNIT), (1880, 2048, UNIT)],
        vec![(1500, 5120, UNIT), (400, 0, UNIT)],
        vec![(1800, 5120, UNIT), (400, 5120, UNIT)],
        vec![(9000, 5120, UNIT), (400, 0, UNIT)],
        vec![(300, -1, UNIT), (400, 5120, UNIT), (400, 15_360, 0)],
        vec![(400, -1300, UNIT), (400, 5120, UNIT)],
    ] {
        let bytes = edited(&file, &edits, &[]);
        let path = fixtures.write("depth.mp4", &bytes);
        let label = format!("{edits:?}");
        let text = same(&label, both(&entry, Some(&path), &[]));
        depths.push(text.trim().parse::<u32>().unwrap());
        if edits.iter().all(|(_, start, _)| *start >= -1) {
            same(&label, both(&SUMMARY, None, &movie_first(&bytes)));
        }
    }
    // A key frame every other picture leaves no place for the reordering
    // that the parameter sets allow.
    let bytes = edited(
        &fixtures.h264(2, 2),
        &[(9000, 0, UNIT), (400, 0, UNIT)],
        &[],
    );
    let path = fixtures.write("allowed.mp4", &bytes);
    assert_eq!(same("allowed", both(&entry, Some(&path), &[])), "1\n");
    depths.sort_unstable();
    depths.dedup();
    assert!(depths.len() > 3, "{depths:?}");
    assert_eq!((depths[0], *depths.last().unwrap()), (1, 16));
}

#[test]
fn a_pipe_refuses_edits_whose_effect_is_not_known() {
    let fixtures = Fixtures::new("refused");
    let (video, sound) = (fixtures.h264(10, 2), fixtures.sound("aac.mp4", "aac"));
    for (name, file, edits) in [
        ("past the end", &video, vec![(400, 64_000, UNIT)]),
        ("sound past the end", &sound, vec![(19_200, 240_000, UNIT)]),
        ("no length", &video, vec![(0, 10_240, UNIT)]),
        (
            "sound of no length",
            &sound,
            vec![(0, 0, UNIT), (26_880, 5760, UNIT)],
        ),
        ("nothing shown", &video, vec![(40, 0, UNIT)]),
        (
            "one of no length",
            &video,
            vec![(400, 5120, UNIT), (0, 10_240, UNIT)],
        ),
        (
            "one past the end",
            &video,
            vec![(400, 5120, UNIT), (400, 64_000, UNIT)],
        ),
        (
            "before the start",
            &sound,
            vec![(7056, -24_164, UNIT), (26_880, 36_480, UNIT)],
        ),
    ] {
        let bytes = edited(file, &edits, &[]);
        let (native, _) = both(&SUMMARY, None, &movie_first(&bytes));
        assert_eq!(native.status.code(), Some(REFUSED), "{name}");
        let path = fixtures.write("file.mp4", &bytes);
        let (native, _) = both(&SUMMARY, Some(&path), &[]);
        assert!(native.status.success(), "{name}");
    }
}

#[test]
fn packets_of_later_edits_are_timed_from_the_first_picture_each_one_shows() {
    let fixtures = Fixtures::new("packets");
    let video = fixtures.h264(10, 2);
    let sound = fixtures.sound("aac.mp4", "aac");
    // The second key frame is shown four pictures late.
    let offsets: Vec<u32> = (0..50)
        .flat_map(|picture| [1, if picture == 10 { 4 * 512 } else { 0 }])
        .collect();
    let late = edited(
        &fixtures.h264(10, 0),
        &[],
        &[table(*b"ctts", 0, 2, &offsets)],
    );
    for (name, file, edits) in [
        (
            "late key frame",
            &late,
            vec![(200, 6144, UNIT), (200, 10_240, UNIT)],
        ),
        (
            "back to a late key frame",
            &late,
            vec![(200, 10_240, UNIT), (200, 6144, UNIT)],
        ),
        (
            "narrow",
            &video,
            vec![(760, 3072, UNIT), (80, 12_800, UNIT)],
        ),
        (
            "one picture",
            &video,
            vec![(760, 3072, UNIT), (40, 13_824, UNIT)],
        ),
        (
            "dwell",
            &video,
            vec![(400, 5120, 0), (400, 15_360, 2 * UNIT)],
        ),
        (
            "sound at a rate",
            &sound,
            vec![(19_200, 0, 2 * UNIT), (19_200, 57_600, 0)],
        ),
    ] {
        let path = fixtures.write("packets.mp4", &edited(file, &edits, &[]));
        let entries = ["-show_entries", "packet=pts,dts,pos,flags"];
        same(name, both(&entries, Some(&path), &[]));
    }
    // An edit that shows no picture is listed too; its times are not known.
    let edits = [(280, 21_504, UNIT), (21, 6224, UNIT)];
    let path = fixtures.write("none.mp4", &edited(&fixtures.h264(1, 0), &edits, &[]));
    let entries = ["-show_entries", "packet=pos,flags"];
    same("shows none", both(&entries, Some(&path), &[]));
}
