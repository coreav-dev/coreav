//! Encoded video and AAC in FLV, and `-re`, against the pinned FFmpeg: the
//! packets are those of its own FLV copy of the MP4 that the same encode
//! writes, and the metadata is that of its own encode to FLV.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const NONE: &str = "/nonexistent/no-whole-command-fallback";
const ENCODE: [&str; 8] = [
    "-c:v", "libx264", "-c:a", "aac", "-b:v", "200k", "-b:a", "128k",
];

struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn policy() -> Vec<&'static str> {
    include_str!("../../../scripts/oracle-audio-args.txt")
        .split_whitespace()
        .collect()
}

fn oracle(args: &[&str]) {
    let output = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn coreav(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y"])
        .args(args)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_FALLBACK", NONE)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The output of `command`, which is killed when it waits for a pipe.
fn in_time(command: &mut Command) -> Output {
    let mut child = command.spawn().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn native(args: &[&str]) {
    let output = coreav(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

/// A tag of an FLV file: its type, time and data.
type Tag = (u8, u32, Vec<u8>);

/// The file's flags and tags, whose sizes and previous-tag sizes must fit.
fn tags(path: &str) -> (u8, Vec<Tag>) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(bytes[..4], *b"FLV\x01");
    assert_eq!(bytes[5..13], [0, 0, 0, 9, 0, 0, 0, 0]);
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let (mut at, mut tags) = (13, Vec::new());
    while at < bytes.len() {
        let size = (word(at) & 0xff_ffff) as usize;
        let time = word(at + 4) >> 8 | u32::from(bytes[at + 7]) << 24;
        assert_eq!(bytes[at + 8..at + 11], [0; 3]);
        let end = at + 11 + size;
        assert_eq!(word(end) as usize, 11 + size);
        tags.push((bytes[at], time, bytes[at + 11..end].to_vec()));
        at = end + 4;
    }
    (bytes[4], tags)
}

/// The names and encoded values of `onMetaData`, in order.
fn metadata(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    assert_eq!(data[..14], *b"\x02\x00\x0aonMetaData\x08");
    let count = u32::from_be_bytes(data[14..18].try_into().unwrap());
    let size = |at: usize| usize::from(u16::from_be_bytes([data[at], data[at + 1]]));
    let (mut at, mut entries) = (18, Vec::new());
    while data[at..] != [0, 0, 9] {
        let name = String::from_utf8(data[at + 2..at + 2 + size(at)].to_vec()).unwrap();
        at += 2 + size(at);
        let end = match data[at] {
            0 => at + 9,
            1 => at + 2,
            2 => at + 3 + size(at + 1),
            other => panic!("AMF type {other}"),
        };
        entries.push((name, data[at..end].to_vec()));
        at = end;
    }
    assert_eq!(entries.len(), count as usize);
    entries
}

fn number(value: f64) -> Vec<u8> {
    [&[0][..], &value.to_be_bytes()].concat()
}

impl Files {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("flv-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }

    /// H.264 video and AAC audio of these seconds, with `extra` options.
    fn make(&self, name: &str, rate: &str, seconds: [&str; 2], extra: &[&str]) -> String {
        let video = format!("testsrc2=size=128x96:rate={rate}:duration={}", seconds[0]);
        let audio = format!(
            "sine=frequency=523:sample_rate=44100:duration={}",
            seconds[1]
        );
        let path = self.path(name);
        let mut args = Vec::new();
        for source in [&video, &audio] {
            args.extend(["-f", "lavfi"]);
            args.extend(policy());
            args.extend(["-i", source]);
        }
        args.extend(["-c:v", "libx264", "-threads:v", "1", "-pix_fmt", "yuv420p"]);
        args.extend(["-c:a", "aac"]);
        args.extend(extra);
        args.push(&path);
        oracle(&args);
        path
    }

    /// Checks the FLV that CoreAV writes of `source` with `options`.
    fn check(&self, source: &str, options: &[&str]) {
        let [flv, mp4, copy, direct] =
            ["out.flv", "out.mp4", "copy.flv", "direct.flv"].map(|name| self.path(name));
        let command = |output| [&["-i", source][..], options, &[output]].concat();
        native(&command(&flv));
        native(&command(&mp4));
        oracle(&["-i", &mp4, "-c", "copy", &copy]);
        oracle(&command(&direct));
        let ((flags, ours), (copy_flags, copied)) = (tags(&flv), tags(&copy));
        assert_eq!(flags, copy_flags, "{source} {options:?}");
        assert_eq!(ours.len(), copied.len(), "{source} {options:?}");
        assert!(ours[1..] == copied[1..], "{source} {options:?}");
        let mut entries = metadata(&ours[0].2);
        let mut expected = metadata(&tags(&direct).1[0].2);
        let size = number(std::fs::metadata(&flv).unwrap().len() as f64);
        assert_eq!(entries.pop().unwrap(), ("filesize".into(), size));
        assert_eq!(expected.pop().unwrap().0, "filesize");
        assert_eq!(
            entries.pop().unwrap(),
            ("encoder".into(), b"\x02\x00\x06CoreAV".to_vec())
        );
        assert_eq!(expected.pop().unwrap().0, "encoder");
        assert_eq!(entries, expected, "{source} {options:?}");
    }
}

#[test]
fn encoded_flv_matches_the_oracle() {
    let files = Files::new("encoded");
    let plain = files.make("plain.mp4", "25", ["1", "1"], &[]);
    files.check(
        &plain,
        &[&ENCODE[..], &["-f", "flv", "-s", "128x96"]].concat(),
    );
    files.check(&plain, &["-c:v", "libx264", "-c:a", "aac"]);
    files.check(
        &plain,
        &[
            "-c:v",
            "libx264",
            "-an",
            "-b:v",
            "1M",
            "-preset",
            "ultrafast",
        ],
    );
    files.check(
        &plain,
        &[
            "-c:v", "libx264", "-c:a", "aac", "-b:a", "512k", "-crf", "30",
        ],
    );

    let long_audio = files.make("long.mov", "30000/1001", ["0.5", "1.3"], &["-ac", "2"]);
    files.check(&long_audio, &ENCODE);
    let mut tagged = vec!["-ar", "8000", "-movflags", "use_metadata_tags"];
    for tag in [
        "title=A title",
        "zz=한국",
        "creation_time=2020-01-02T03:04:05Z",
        "artist=",
        "company_name=x",
        "genre=y",
        "date=2020",
        "album=z",
    ] {
        tagged.extend(["-metadata", tag]);
    }
    let tagged = files.make("tagged.mp4", "60", ["1.1", "0.4"], &tagged);
    files.check(&tagged, &["-c:v", "libx264", "-c:a", "aac"]);
}

/// `ffprobe` lists 60 frames a second for these even pictures, because their
/// decode times are uneven and the sound is late. FFmpeg encodes them at 30.
#[test]
fn an_encode_takes_the_clock_rate_where_ffprobe_lists_another() {
    let files = Files::new("listed");
    let clock = ["-video_track_timescale", "90000"];
    let even = files.make(
        "even.mp4",
        "30",
        ["8", "8"],
        &[&["-bf", "0"][..], &clock].concat(),
    );
    let late = files.path("late.mp4");
    let times =
        "setts=pts=N*3000:dts=N*3000-3000+if(lt(N\\,26)\\,mod(N*7\\,90)\\,mod(N*7919\\,2600))";
    let inputs = ["-i", &even, "-itsoffset", "1.4", "-i", &even];
    let maps = [
        "-map", "0:v", "-map", "1:a", "-c", "copy", "-t", "8", "-bsf:v", times,
    ];
    oracle(&[&inputs[..], &maps, &clock, &[&late]].concat());
    let listed = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffprobe", "-v", "error", "-select_streams", "v", "-of"])
        .args(["csv=p=0", "-show_entries", "stream=r_frame_rate", &late])
        .env("COREAV_FALLBACK", NONE)
        .output()
        .unwrap();
    assert_eq!(listed.stdout, b"60/1\n", "{listed:?}");
    files.check(&late, &["-c:v", "libx264", "-an", "-b:v", "200k"]);

    let [ours, theirs] = ["ours.mkv", "theirs.mkv"].map(|name| files.path(name));
    native(&["-i", &late, "-an", "-c:v", "ffv1", &ours]);
    oracle(&["-i", &late, "-an", "-c:v", "ffv1", &theirs]);
    let [ours, theirs] = [&ours, &theirs].map(|path| {
        let output = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries"])
            .args(["stream=r_frame_rate,avg_frame_rate", path])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    });
    assert_eq!(ours, theirs);
    assert!(!ours.is_empty());
}

#[test]
fn other_flv_and_realtime_commands_are_refused() {
    let files = Files::new("refused");
    let plain = files.make("plain.mp4", "25", ["1", "1"], &["-g", "5"]);
    let cut = files.path("cut.mp4");
    oracle(&["-ss", "0.51", "-i", &plain, "-c", "copy", &cut]);
    let own = files.path("own.mp4");
    let own_tag = ["-movflags", "use_metadata_tags", "-metadata", "stereo=x"];
    oracle(&[&["-i", &plain, "-c", "copy"][..], &own_tag, &[&own]].concat());
    let twice = files.path("twice.mp4");
    // FFmpeg writes this both as the movie's time and as a tag.
    let date = "Creation_Time=2021-01-02T03:04:05Z";
    let two = ["-movflags", "use_metadata_tags", "-metadata", date];
    oracle(&[&["-i", &plain, "-c", "copy"][..], &two, &[&twice]].concat());
    let late = files.path("late.mp4");
    let shift = [
        "-itsoffset",
        "0.2",
        "-i",
        &plain,
        "-map",
        "0:v",
        "-map",
        "1:a",
    ];
    oracle(&[&["-i", &plain][..], &shift, &["-c", "copy", &late]].concat());
    let matroska = files.path("in.mkv");
    oracle(&["-i", &plain, "-c", "copy", &matroska]);

    let cover = files.path("cover.mp4");
    let picture = ["-map", "0", "-map", "0:v", "-c", "copy", "-c:v:1", "png"];
    let attached = ["-frames:v:1", "1", "-disposition:v:1", "attached_pic"];
    oracle(&[&["-i", &plain][..], &picture, &attached, &[&cover]].concat());
    // A title that the probe leaves out.
    let titled = files.path("titled.mp4");
    let title = files.path("title.txt");
    let text = "t".repeat(1_100_000);
    std::fs::write(&title, format!(";FFMETADATA1\ntitle={text}\n")).unwrap();
    let with_title = ["-i", &title, "-map_metadata", "1", "-c", "copy"];
    oracle(&[&["-i", &plain][..], &with_title, &[&titled]].concat());
    std::fs::remove_file(&title).unwrap();

    let refused = |input: &[&str], options: &[&str], output: &str| {
        let output = files.path(output);
        std::fs::write(&output, b"kept").unwrap();
        let args = [input, options, &[&output]].concat();
        let Output { status, stderr, .. } = coreav(&args).output().unwrap();
        assert_eq!(status.code(), Some(4), "{args:?}: {stderr:?}");
        assert_eq!(std::fs::read(&output).unwrap(), b"kept", "{args:?}");
        std::fs::remove_file(&output).unwrap();
    };
    for source in [&cut, &own, &late, &matroska, &cover, &titled, &twice] {
        refused(&["-i", source], &ENCODE, "out.flv");
    }
    refused(&["-noautorotate", "-i", &plain], &ENCODE, "out.flv");
    for output in ["out.flv", "out.mp4", "out.mkv"] {
        refused(&["-re", "-i", &matroska], &ENCODE, output);
        let video = ["-c:v", "libx264", "-an"];
        refused(&["-re", "-i", &matroska], &video, output);
    }
    for options in [
        &["-c", "copy"][..],
        &["-c:v", "libx264", "-c:a", "copy"],
        &["-c:v", "libx264", "-c:a", "libmp3lame"],
        &["-c:v", "libx264", "-c:a", "aac", "-t", "0.5"],
        &["-c:v", "libx264", "-c:a", "aac", "-movflags", "+faststart"],
        &["-c:v", "libx264", "-an", "-fps_mode", "passthrough"],
        &["-vn", "-c:a", "aac"],
    ] {
        refused(&["-i", &plain], options, "out.flv");
    }
    for (options, output) in [
        (&["-c", "copy"][..], "out.mp4"),
        (&["-vn", "-c:a", "aac"], "out.m4a"),
        (&["-c:v", "libx264", "-an", "-t", "0.5"], "out.mp4"),
        (
            &["-c:v", "libx264", "-c:v", "copy", "-c:a", "aac"],
            "out.mp4",
        ),
    ] {
        refused(&["-re", "-i", &plain], options, output);
    }
    // Several inputs, several outputs, a list, and standard streams.
    let list = files.path("list.txt");
    std::fs::write(&list, "file plain.mp4\n").unwrap();
    let both = files.path("both.mp4");
    let encode = ["-c:v", "libx264", "-c:a", "aac"];
    let two = ["-i", &plain, "-i", &plain, "-map", "0:v", "-map", "1:a"];
    refused(&two, &encode, "out.flv");
    refused(&[&["-re"][..], &two].concat(), &encode, "out.mp4");
    refused(
        &["-re", "-i", &plain],
        &[&encode[..], &[&both], &encode].concat(),
        "out.mkv",
    );
    refused(
        &["-i", &plain],
        &[&encode[..], &[&both], &encode].concat(),
        "out.flv",
    );
    for output in ["out.flv", "out.mp4"] {
        let input = ["-re", "-f", "concat", "-safe", "0", "-i", &list];
        refused(&input, &encode, output);
    }
    for args in [
        [&["-i", &plain][..], &encode, &["-f", "flv", "-"]].concat(),
        [
            &["-re", "-i", &plain][..],
            &encode,
            &["-f", "matroska", "-"],
        ]
        .concat(),
        [&["-i", "-"][..], &encode, &["-f", "flv", &both]].concat(),
    ] {
        let mut command = coreav(&args);
        let input = std::fs::File::open(&plain).unwrap();
        let output = command.stdin(input).output().unwrap();
        assert_eq!(output.status.code(), Some(4), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    std::fs::remove_file(&list).unwrap();
    let mut left: Vec<_> = std::fs::read_dir(&files.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "cover.mp4",
            "cut.mp4",
            "in.mkv",
            "late.mp4",
            "own.mp4",
            "plain.mp4",
            "titled.mp4",
            "twice.mp4"
        ]
    );
}

/// A pipe is refused before it is opened, which waits for a writer, so that
/// the fallback can read it.
#[test]
fn a_named_pipe_is_left_to_the_fallback() {
    let files = Files::new("fifo");
    let pipe = files.path("in.fifo");
    let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success());
    let list = files.path("list.txt");
    std::fs::write(&list, "file in.fifo\n").unwrap();
    let encode = ["-c:v", "libx264", "-an"];
    let level = ["-c:v", "libx264", "-an", "-level", "3.0"];
    let profile = ["-c:v", "libx264", "-an", "-profile:v", "main"];
    let concat = ["-f", "concat", "-safe", "0"];
    for (input, path, options, output) in [
        (&[][..], &pipe, &encode[..], "out.flv"),
        (&["-re"], &pipe, &encode, "out.mp4"),
        (&[], &pipe, &encode, "out.mp4"),
        (&[], &pipe, &["-c", "copy"], "out.mp4"),
        (&concat, &list, &["-c", "copy"], "out.mp4"),
        (&concat, &pipe, &level, "out.mp4"),
        (&concat, &pipe, &profile, "out.mkv"),
        (&concat, &pipe, &["-c", "copy"], "out.m3u8"),
    ] {
        let output = files.path(output);
        let args = [input, &["-i", path], options, &[&output]].concat();
        let run = in_time(&mut coreav(&args));
        assert_eq!(run.status.code(), Some(4), "{args:?}: {run:?}");
        assert!(!Path::new(&output).exists(), "{args:?}");
    }
}

/// Every input other than an MP4 or MOV file reaches a working fallback, a named
/// pipe with nothing read from it.
#[test]
fn every_other_input_is_encoded_by_the_fallback() {
    let files = Files::new("unread");
    let plain = files.make("plain.mp4", "25", ["0.4", "0.4"], &[]);
    let mut inputs = Vec::new();
    for (name, options) in [
        ("in.flv", &[][..]),
        ("in.avi", &[]),
        ("in.wmv", &[]),
        ("in.gif", &[]),
        ("in.m3u8", &[]),
        ("in.y4m", &["-an"]),
        ("in.h264", &["-an", "-c", "copy"]),
        ("in.ts", &["-c", "copy"]),
        ("in.mkv", &["-c", "copy"]),
        ("in%03d.png", &["-an"]),
    ] {
        let input = files.path(name);
        oracle(&[&["-i", &plain][..], options, &[&input]].concat());
        inputs.push(input);
    }
    let whole = files.path("whole.mp4");
    let fragments = ["-movflags", "frag_keyframe+empty_moov"];
    oracle(&[&["-i", &plain, "-c", "copy"][..], &fragments, &[&whole]].concat());
    let pipe = files.path("in.fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    inputs.push(pipe.clone());

    for input in &inputs {
        for (options, name) in [
            (&[][..], "out.flv"),
            (&["-re"], "out.flv"),
            (&["-re"], "out.mp4"),
            (&["-re"], "out.mkv"),
            (&[], "out.m3u8"),
            (&["-level", "3"], "level.mp4"),
            (
                &["-profile:v", "main", "-pix_fmt", "yuv420p"],
                "profile.mkv",
            ),
        ] {
            let output = files.path(name);
            let input = ["-i", input];
            let args = if options.contains(&"-re") {
                [options, &input, &ENCODE, &[&output]].concat()
            } else {
                [&input, &ENCODE[..], options, &[&output]].concat()
            };
            let writer = (input[1] == pipe).then(|| {
                let copy = ["-c", "exec cat \"$0\" > \"$1\"", &whole, &pipe];
                Command::new("sh").args(copy).spawn().unwrap()
            });
            let fallback = test_oracle::require().ffmpeg();
            let run = in_time(coreav(&args).env("COREAV_FALLBACK", fallback));
            if let Some(mut writer) = writer {
                let _ = writer.kill();
                writer.wait().unwrap();
            }
            let messages = String::from_utf8_lossy(&run.stderr);
            assert!(run.status.success(), "{args:?}: {messages}");
            let native =
                input[1].ends_with("mkv") && !options.contains(&"-re") && !name.ends_with("flv");
            assert_eq!(
                !native,
                messages.contains("instead (not native: "),
                "{args:?}"
            );
            oracle(&["-i", &output, "-f", "null", "-"]);
            std::fs::remove_file(&output).unwrap();
        }
    }
}

/// The wait ends when the last packet of the stream that ends first is due,
/// less the half second that is read at once: not at the end of its frame,
/// and not with the longer stream.
#[test]
fn realtime_input_waits_for_the_last_packet_of_the_shorter_stream() {
    let files = Files::new("held");
    let plain = files.make("plain.mp4", "25", ["1.2", "3"], &["-bf", "0"]);
    let held = files.path("held.mp4");
    let last = "setts=duration=if(eq(N\\,29)\\,38400\\,DURATION)";
    let copy = ["-map", "0:v", "-c", "copy", "-bsf:v", last];
    let clock = ["-video_track_timescale", "12800", &held];
    oracle(&[&["-i", &plain][..], &copy, &clock].concat());
    let output = files.path("out.mp4");
    // The last frame is due at 1.16 s in both.
    let due = Duration::from_millis(660);
    for (source, audio) in [(&held, &["-an"][..]), (&plain, &["-c:a", "aac"])] {
        let args = ["-re", "-i", source, "-c:v", "libx264"];
        let args = [&args[..], audio, &[&output]].concat();
        // A busy machine may need longer once, but not every time.
        let quick = (0..5).any(|_| {
            let start = Instant::now();
            native(&args);
            let took = start.elapsed();
            assert!(took >= due, "{args:?}: {took:?}");
            took < due + Duration::from_millis(400)
        });
        assert!(quick, "{args:?}");
    }
}

#[test]
fn realtime_input_takes_its_time_and_leaves_nothing_when_stopped() {
    let files = Files::new("realtime");
    let source = files.make("in.mp4", "25", ["4", "4"], &["-bf", "0"]);
    for extension in ["flv", "mp4", "mkv"] {
        let fast = files.path(&format!("fast.{extension}"));
        native(&[&["-i", &source][..], &ENCODE, &[&fast]].concat());

        let dir = files.0.join(extension);
        std::fs::create_dir(&dir).unwrap();
        let output = dir.join(format!("out.{extension}"));
        let args = ["-re", "-i", &source];
        let args = [&args[..], &ENCODE, &[output.to_str().unwrap()]].concat();
        // The last frame is due at 3.96 s, and half a second is read at once.
        let due = Duration::from_millis(3_460);
        let start = Instant::now();
        native(&args);
        assert!(start.elapsed() >= due, "{extension}: {:?}", start.elapsed());
        let paced = std::fs::read(&output).unwrap();
        assert_eq!(
            paced.len(),
            std::fs::read(&fast).unwrap().len(),
            "{extension}"
        );

        std::fs::write(&output, b"kept").unwrap();
        let mut child = coreav(&args).spawn().unwrap();
        // Its files have no name while it waits.
        let quiet = Instant::now();
        let mut names = 0;
        while quiet.elapsed() < Duration::from_millis(2_500) {
            names = std::fs::read_dir(&dir).unwrap().count();
            std::thread::sleep(Duration::from_millis(20));
        }
        let running = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(running && names == 1, "{extension}: {names}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "{extension}");
        assert_eq!(std::fs::read(&output).unwrap(), b"kept", "{extension}");
    }
}
