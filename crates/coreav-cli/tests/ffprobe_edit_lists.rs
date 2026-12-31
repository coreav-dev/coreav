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

    /// The same pictures in MPEG-4 Part 2, a key frame every 10, each stored
    /// before two pictures that are shown before it.
    fn mpeg4(&self) -> Vec<u8> {
        self.make(
            "mpeg4.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=25:d=2",
                "-c:v",
                "mpeg4",
                "-threads:v",
                "1",
                "-bf",
                "2",
                "-g",
                "10",
                "-video_track_timescale",
                "12800",
            ],
        )
    }

    /// Pictures whose colours only the parameter sets state.
    fn coloured(&self) -> Vec<u8> {
        let params = "colorprim=bt709:transfer=bt709:colormatrix=bt709";
        self.make(
            "coloured.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=25:d=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                params,
                "-movflags",
                "-write_colr",
            ],
        )
    }

    /// The same pictures in H.265, reordered.
    fn h265(&self) -> Vec<u8> {
        self.make(
            "h265.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x64:r=25:d=2",
                "-c:v",
                "libx265",
                "-pix_fmt",
                "yuv420p",
                "-tag:v",
                "hvc1",
                "-x265-params",
                "log-level=none:pools=none:frame-threads=1:keyint=10:bframes=2",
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
        ("from the start", vec![(ms(500), 0, UNIT)]),
        (
            "empty, then from the start",
            vec![empty(300), (ms(500), 0, 2 * UNIT)],
        ),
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
        ("opus", fixtures.sound("opus.mp4", "libopus"), 48, 48_000),
        ("h265", fixtures.h265(), 1, 12_800),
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

/// `bytes` with the word `at` bytes after the kind of its first `kind` box
/// replaced.
fn with_word(mut bytes: Vec<u8>, kind: &[u8; 4], at: usize, value: u32) -> Vec<u8> {
    let at = bytes.windows(4).position(|w| w == kind).unwrap() + at;
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
    bytes
}

#[test]
fn an_edit_list_lasts_no_longer_than_the_samples_or_the_media_header() {
    let fixtures = Fixtures::new("header");
    let edits = [(9000, 0, UNIT), (400, 0, UNIT)];
    let file = edited(&fixtures.h264(10, 0), &edits, &[]);
    for (stated, duration) in [(100_000, 25_600), (10_000, 10_000)] {
        let bytes = with_word(file.clone(), b"mdhd", 20, stated);
        let path = fixtures.write("header.mp4", &bytes);
        let text = same("header", both(&SUMMARY, Some(&path), &[]));
        let report: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["streams"][0]["duration_ts"], duration);
    }
}

#[test]
fn edits_are_measured_in_seconds_where_the_movie_timescale_is_past_i32() {
    let fixtures = Fixtures::new("timescale");
    let file = fixtures.h264(10, 0);
    for (timescale, edits) in [
        (1 << 31, vec![(1 << 30, 0, UNIT), (1 << 30, 5120, UNIT)]),
        (1 << 31, vec![(1, 5120, UNIT)]),
        (u32::MAX, vec![(1 << 30, 5120, 0)]),
        ((1 << 31) - 1, vec![(1 << 30, 5120, 0)]),
    ] {
        let label = format!("{timescale}, {edits:?}");
        let bytes = movie_first(&edited(&file, &edits, &[]));
        let bytes = with_word(bytes, b"mvhd", 16, timescale);
        let path = fixtures.write("timescale.mp4", &bytes);
        same(&label, both(&SUMMARY, Some(&path), &[]));
        same(&label, both(&SUMMARY, None, &bytes));
        same(&label, both(&["-show_packets"], Some(&path), &[]));
    }
    // More packets than samples: the last one lasts until the edits end.
    let slow = table(*b"stts", 0, 2, &[50, 1024]);
    let edits = [(1, 0, UNIT), (1, 0, UNIT), (1, 40_960, UNIT)];
    let bytes = edited(&file, &edits, &[slow]);
    let bytes = with_word(bytes, b"mdhd", 20, 50 * 1024);
    let bytes = with_word(bytes, b"mvhd", 16, 1 << 31);
    let path = fixtures.write("slow.mp4", &bytes);
    same("slow", both(&["-show_packets"], Some(&path), &[]));
}

#[test]
fn a_damaged_sample_size_leaves_the_answer_to_the_other_tables() {
    let fixtures = Fixtures::new("damaged");
    // Longer than what every probe reads.
    let video = fixtures.make(
        "video.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=25:d=12",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-x264-params",
            "keyint=10:scenecut=0:b-adapt=0:b-pyramid=0:bframes=2:open-gop=0",
            "-video_track_timescale",
            "12800",
        ],
    );
    let sine = "sine=f=440:r=48000:d=8";
    let coded = |name, codec| fixtures.make(name, &["-f", "lavfi", "-i", sine, "-c:a", codec]);
    let (aac, opus) = (coded("aac.mp4", "aac"), coded("opus.mp4", "libopus"));
    let damaged = |file: &[u8], sample: usize, edits: &[Edit], size: u32| {
        let bytes = movie_first(&edited(file, edits, &[]));
        let bytes = with_word(bytes, b"stsz", 16 + 4 * sample, size);
        (fixtures.write("damaged.mp4", &bytes), bytes)
    };
    let late = (4800, 360_000, UNIT);
    // Only `has_b_frames` reads the video's later samples, and only
    // `initial_padding` the sound's samples before the edit, which stays what
    // the stream itself states.
    for (name, file, sample, edits, entries, stated) in [
        (
            "video",
            &video,
            230,
            vec![(367, 1600, UNIT), (277, 14_700, UNIT)],
            "stream=codec_name,has_b_frames,start_time,duration:format=duration",
            ("has_b_frames", 16),
        ),
        (
            "two edits",
            &aac,
            200,
            vec![late, (19_200, 0, UNIT)],
            "stream=codec_name,start_time,duration:format=duration",
            ("initial_padding", 0),
        ),
        (
            "another speed",
            &opus,
            200,
            vec![(4800, 360_000, 2 * UNIT)],
            "stream=codec_name,start_time,duration:format=duration",
            ("initial_padding", 312),
        ),
    ] {
        // Past the largest packet read, and past the end of the file. FFmpeg
        // keeps the edit list for both.
        for size in [1 << 29, 1 << 24] {
            let name = format!("{name}, {size} bytes");
            let (path, bytes) = damaged(file, sample, &edits, size);
            same(&name, both(&["-show_entries", entries], Some(&path), &[]));
            let (key, value) = stated;
            for (path, piped) in [(Some(path.as_path()), &[][..]), (None, &bytes[..])] {
                let (native, _) = both(&SUMMARY, path, piped);
                assert!(native.status.success(), "{name}: {native:?}");
                let text = String::from_utf8(native.stdout).unwrap();
                assert!(text.contains(&format!("\"{key}\": {value},")), "{text}");
            }
        }
    }
    // The packets of one edit at normal speed are read in any case.
    let (path, _) = damaged(&aac, 200, &[late], 1 << 29);
    let (native, _) = both(&SUMMARY, Some(&path), &[]);
    assert_eq!(native.status.code(), Some(1), "{native:?}");
}

#[test]
fn edits_of_more_pictures_than_a_listing_holds_reorder_as_the_pinned_ffmpeg_says() {
    let fixtures = Fixtures::new("many");
    let file = fixtures.h264(10, 2);
    let word = |kind: &[u8; 4], at: usize| {
        let at = file.windows(4).position(|w| w == kind).unwrap() + at;
        u32::from_be_bytes(file[at..at + 4].try_into().unwrap())
    };
    // The fifty pictures, then a million of one byte each.
    let (pictures, more) = (50, 1_000_000);
    let sizes: Vec<u32> = [0, pictures + more]
        .into_iter()
        .chain((0..pictures as usize).map(|at| word(b"stsz", 16 + 4 * at)))
        .chain((0..more).map(|_| 1))
        .collect();
    let mut offsets: Vec<u32> = (0..word(b"ctts", 8) as usize * 2)
        .map(|at| word(b"ctts", 12 + 4 * at))
        .collect();
    offsets.extend([more, 512]);
    let mut sized = table(*b"stsz", 0, 1, &sizes);
    // The count of samples follows their constant size, here none.
    sized.drain(12..16);
    let length = u32::try_from(sized.len()).unwrap();
    sized[..4].copy_from_slice(&length.to_be_bytes());
    let tables = [
        sized,
        table(*b"stts", 0, 2, &[pictures + more, 512]),
        table(*b"ctts", 0, 2, &offsets),
        table(*b"stsc", 0, 3, &[1, pictures + more, 1]),
    ];
    let edits = [(800, 0, UNIT), (800, 14_848, UNIT)];
    let mut bytes = edited(&file, &edits, &tables);
    bytes.extend_from_slice(&(more + 8).to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes.resize(bytes.len() + more as usize, 0);
    let path = fixtures.write("many.mp4", &bytes);
    let options = ["-show_entries", "stream=has_b_frames"];
    let text = same("many", both(&options, Some(&path), &[]));
    assert!(text.contains("has_b_frames=16"), "{text}");
}

/// The first pictures are near a grid of 30 a second and the later ones near
/// none, so the rate depends on how many come before the sound or before a
/// second video.
#[test]
fn the_frame_rate_counts_the_pictures_before_a_late_sound() {
    let files = Fixtures::new("late-sound");
    files.make(
        "even.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=30:d=8",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
            "-video_track_timescale",
            "90000",
        ],
    );
    let even = files.0.join("even.mp4");
    let even = even.to_str().unwrap();
    let times = "setts=ts='N*3000+if(lt(N,26),mod(N*7,90),mod(N*7919,2600))'";
    let clock = ["-video_track_timescale", "90000"];
    let uneven = [&["-i", even, "-c", "copy", "-bsf:v", times][..], &clock].concat();
    files.make("uneven.mp4", &uneven);
    let uneven = files.0.join("uneven.mp4");
    let uneven = uneven.to_str().unwrap();
    let (mut rates, mut seconds) = (Vec::new(), Vec::new());
    for (codec, starts) in [
        ("aac", &["0", "0.3", "0.8", "1.4", "3", "6"][..]),
        ("libmp3lame", &["1.4"]),
        ("ac3", &["1.4"]),
        ("libopus", &["1.4"]),
    ] {
        for start in starts {
            let tone = "sine=sample_rate=48000:duration=8";
            let first = ["-i", uneven, "-f", "lavfi", "-i", tone];
            let late = ["-itsoffset", start, "-f", "lavfi", "-i", tone];
            for maps in [
                &["-map", "0", "-map", "2"][..],
                &["-map", "0", "-map", "1", "-map", "2"],
            ] {
                let name = format!("{codec}-{start}-{}.mp4", maps.len());
                let coded = ["-c:v", "copy", "-c:a", codec, "-t", "8"];
                files.make(&name, &[&first[..], &late, maps, &coded, &clock].concat());
                let shown = [
                    "-select_streams",
                    "v",
                    "-show_entries",
                    "stream=r_frame_rate",
                ];
                let (native, reference) = both(&shown, Some(&files.0.join(&name)), &[]);
                assert!(native.status.success(), "{name}: {native:?}");
                assert_eq!(native.stdout, reference.stdout, "{name}");
                rates.push(native.stdout);
            }
        }
    }
    for start in ["0", "0.8", "1.4", "3"] {
        let name = format!("video-{start}.mp4");
        let second = ["-i", uneven, "-itsoffset", start, "-i", even];
        let maps = ["-map", "0", "-map", "1", "-c", "copy", "-t", "8"];
        files.make(&name, &[&second[..], &maps, &clock].concat());
        let shown = ["-show_entries", "stream=r_frame_rate"];
        let (native, reference) = both(&shown, Some(&files.0.join(&name)), &[]);
        assert!(native.status.success(), "{name}: {native:?}");
        assert_eq!(native.stdout, reference.stdout, "{name}");
        seconds.push(native.stdout);
    }
    // Pictures that start badly on a grid leave it for good, though the later
    // ones are on it.
    for (count, spread, rate) in [(8, 1500, "30/1"), (12, 2200, "60/1")] {
        let times = format!("setts=ts='N*3000+if(lt(N,{count}),mod(N*7919,{spread}))'");
        let name = format!("opening-{count}.mp4");
        let copy = ["-i", even, "-c", "copy", "-bsf:v", &times];
        files.make(&name, &[&copy[..], &clock].concat());
        let shown = ["-show_entries", "stream=r_frame_rate", "-of", "csv=p=0"];
        let (native, reference) = both(&shown, Some(&files.0.join(&name)), &[]);
        assert_eq!(native.stdout, reference.stdout, "{name}");
        assert_eq!(native.stdout, format!("{rate}\n").as_bytes(), "{name}");
    }
    for rates in [&mut rates, &mut seconds] {
        rates.sort();
        rates.dedup();
        assert!(rates.len() > 1, "{rates:?}");
    }

    // A picture too large to read, which only the rate reaches, ends the
    // estimate and fails nothing.
    let late = files.0.join("aac-6-4.mp4");
    let mut bytes = std::fs::read(&late).unwrap();
    let sizes = bytes.windows(4).position(|w| w == b"stsz").unwrap() + 16;
    bytes[sizes + 4 * 120..][..4].copy_from_slice(&(200_u32 << 20).to_be_bytes());
    let large = files.0.join("large.mp4");
    std::fs::write(&large, bytes).unwrap();
    let shown = [
        "-select_streams",
        "v",
        "-show_entries",
        "stream=r_frame_rate",
    ];
    let (whole, _) = both(&shown, Some(&late), &[]);
    let (cut, _) = both(&shown, Some(&large), &[]);
    assert!(cut.status.success(), "{cut:?}");
    assert_eq!(cut.stdout, whole.stdout);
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
        ("h264 with stated colours", fixtures.coloured(), 1),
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
            same(name, both(&SUMMARY, None, &movie_first(&bytes)));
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
        vec![(400, 5120, UNIT), (400, 64_000, UNIT)],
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
fn a_pipe_is_answered_as_the_file_is_where_the_effect_of_an_edit_is_not_known() {
    let fixtures = Fixtures::new("unknown");
    let (video, sound) = (fixtures.h264(10, 2), fixtures.sound("aac.mp4", "aac"));
    for (name, file, edits) in [
        ("past the end", &video, vec![(400, 64_000, UNIT)]),
        ("sound past the end", &sound, vec![(19_200, 240_000, UNIT)]),
        ("no length", &video, vec![(0, 10_240, UNIT)]),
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
        let bytes = movie_first(&edited(file, &edits, &[]));
        let path = fixtures.write("file.mp4", &bytes);
        let entries = ["-of", "json", "-show_streams"];
        let (piped, _) = both(&entries, None, &bytes);
        let (stored, _) = both(&entries, Some(&path), &[]);
        assert!(piped.status.success(), "{name}: {piped:?}");
        assert!(stored.status.success(), "{name}: {stored:?}");
        assert_eq!(
            String::from_utf8_lossy(&piped.stdout),
            String::from_utf8_lossy(&stored.stdout),
            "{name}"
        );
    }
}

#[test]
fn a_file_redirected_to_standard_input_is_answered_whatever_its_edit_list() {
    let fixtures = Fixtures::new("redirected");
    for (name, file, edits) in [
        ("h264", fixtures.h264(10, 2), (300, -1, UNIT)),
        ("aac", fixtures.sound("aac.mp4", "aac"), (14_400, -1, UNIT)),
    ] {
        let path = fixtures.write("redirected.mp4", &edited(&file, &[edits], &[]));
        let run = |command: &mut Command| {
            command
                .args(["-v", "error"])
                .args(SUMMARY)
                .args(["-i", "-"])
                .stdin(std::fs::File::open(&path).unwrap())
                .output()
                .unwrap()
        };
        let native = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
            .arg("ffprobe")
            .env("COREAV_STRICT_SAFE", "1"));
        let reference = run(&mut Command::new(test_oracle::require().ffprobe()));
        same(name, (native, reference));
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
        let entries = ["-show_entries", "packet=pts,dts,duration,pos,flags"];
        same(name, both(&entries, Some(&path), &[]));
    }
    // An edit that shows no picture is listed too; its times are not known.
    let edits = [(280, 21_504, UNIT), (21, 6224, UNIT)];
    let path = fixtures.write("none.mp4", &edited(&fixtures.h264(1, 0), &edits, &[]));
    let entries = ["-show_entries", "packet=pos,flags"];
    same("shows none", both(&entries, Some(&path), &[]));
}

#[test]
fn packets_of_an_edit_list_last_as_long_as_the_pinned_ffmpeg_says() {
    let fixtures = Fixtures::new("durations");
    let video = fixtures.h264(10, 0);
    let sound = fixtures.sound("aac.mp4", "aac");
    // Fifty pictures of 256, 512, 768 and 1,024 ticks in turn.
    let steps: Vec<u32> = (0..50).flat_map(|at| [1, 256 * (1 + at % 4)]).collect();
    let varied = edited(&video, &[], &[table(*b"stts", 0, 2, &steps)]);
    for (name, file, edits) in [
        ("cut in a packet", &sound, vec![(25_920, 31_680, 2 * UNIT)]),
        (
            "two empty, then cut in a packet",
            &sound,
            vec![(39_840, -1, UNIT), (7680, -1, UNIT), (15_120, 71_040, UNIT)],
        ),
        (
            "to the short last sample",
            &sound,
            vec![(72_960, 84_480, 0)],
        ),
        (
            "more packets than samples",
            &sound,
            vec![(27_168, 0, UNIT), (21_696, 51_840, UNIT)],
        ),
        (
            "more pictures than samples",
            &video,
            vec![(1695, 436, UNIT), (1352, 22_528, UNIT)],
        ),
        (
            "samples of several durations",
            &varied,
            vec![(600, 16_384, 2 * UNIT)],
        ),
        (
            "back over samples of several durations",
            &varied,
            vec![(400, 20_480, UNIT), (900, 4096, UNIT)],
        ),
        (
            "frames of one length",
            &fixtures.sound("mp3.mp4", "libmp3lame"),
            vec![(49_920, 57_600, UNIT), (65_808, 9400, UNIT)],
        ),
    ] {
        let path = fixtures.write("durations.mp4", &edited(file, &edits, &[]));
        same(name, both(&["-show_packets"], Some(&path), &[]));
    }
}

const COUNT: [&str; 5] = [
    "-count_packets",
    "-show_entries",
    "stream=nb_read_packets",
    "-of",
    "csv=p=0",
];

#[test]
fn an_edit_is_listed_to_the_key_frame_shown_after_its_last_picture() {
    let fixtures = Fixtures::new("listing-ends");
    let video = fixtures.mpeg4();
    let mut counts = Vec::new();
    // The first edit ends around the pictures stored after a key frame and
    // shown before it.
    for shown in 10..=16 {
        let edits = [(shown * 40, 0, UNIT), (400, 12_800, UNIT)];
        let path = fixtures.write("ends.mp4", &edited(&video, &edits, &[]));
        same(
            &format!("{shown} pictures"),
            both(&["-show_packets"], Some(&path), &[]),
        );
        counts.push(same(
            &format!("the count for {shown} pictures"),
            both(&COUNT, Some(&path), &[]),
        ));
    }
    counts.dedup();
    assert!(counts.len() > 1, "every list ends at the same key frame");
    // The first edit shows no more than the key frame that it begins with.
    let edits = [(40, 5120, UNIT), (400, 12_800, UNIT)];
    let path = fixtures.write("one.mp4", &edited(&fixtures.h264(10, 0), &edits, &[]));
    same("one picture", both(&["-show_packets"], Some(&path), &[]));
    // The last picture the first edit shows is a key frame that does not last
    // to its end: the pictures after it are shown once the edit is over.
    let offsets = table(*b"ctts", 0, 2, &[21, 1024, 29, 6656]);
    let edits = [(520, 9728, UNIT), (400, 0, UNIT)];
    let video = edited(&fixtures.h264(10, 2), &edits, &[offsets]);
    let path = fixtures.write("gap.mp4", &video);
    same("a gap", both(&["-show_packets"], Some(&path), &[]));
    // The packets that sound shows are the ones that overlap its first edit.
    let sound = fixtures.sound("aac.mp4", "aac");
    let edits = [(504, 75_942, UNIT), (18_629, 39_381, UNIT)];
    let path = fixtures.write("sound.mp4", &edited(&sound, &edits, &[]));
    same("sound", both(&COUNT, Some(&path), &[]));
}

/// Numbers that look random and are the same in every run.
struct Draw(u64);

impl Draw {
    fn below(&mut self, end: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from(self.0 >> 33).unwrap() % end
    }
}

#[test]
fn drawn_edit_lists_that_show_media_are_described_as_the_pinned_ffmpeg_describes_them() {
    let fixtures = Fixtures::new("drawn");
    let mut draw = Draw(656);
    for (name, file, ticks, frame) in [
        ("reordered", fixtures.h264(10, 2), 1, 512),
        ("plain", fixtures.h264(12, 0), 1, 512),
        ("h265", fixtures.h265(), 1, 512),
        ("aac", fixtures.sound("aac.mp4", "aac"), 48, 1920),
        ("opus", fixtures.sound("opus.mp4", "libopus"), 48, 1920),
        ("pcm", fixtures.sound("pcm.mov", "pcm_s16le"), 48, 1920),
    ] {
        for _ in 0..10 {
            let mut edits: Vec<Edit> = (0..1 + draw.below(4))
                .map(|_| {
                    let length = (120 + draw.below(1200)) * ticks;
                    let start = match draw.below(6) {
                        0 => -1,
                        _ => i32::try_from(draw.below(46)).unwrap() * frame,
                    };
                    (
                        length,
                        start,
                        [UNIT, UNIT, 0, 2 * UNIT][draw.below(4) as usize],
                    )
                })
                .collect();
            edits.push((400 * ticks, 10 * frame, UNIT));
            let bytes = movie_first(&edited(&file, &edits, &[]));
            let path = fixtures.write("drawn.mp4", &bytes);
            let label = format!("{name}, {edits:?}");
            same(&label, both(&SUMMARY, Some(&path), &[]));
            same(&label, both(&SUMMARY, None, &bytes));
        }
    }
}
