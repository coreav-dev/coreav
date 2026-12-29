//! Raw `rgb24` frames from a pipe or a file, and numbered PNG files, encoded
//! with libx264 as the pinned FFmpeg encodes them.
#![cfg(all(feature = "transcode", any(target_os = "linux", target_os = "macos")))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

#[allow(dead_code)]
mod encoded_mp4;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::time::{Duration, Instant};

use coreav_cli::ffmpeg::Stop;
use encoded_mp4::{Fixture, ffmpeg, policy, probe, success};

const LIMIT: Duration = Duration::from_secs(60);
const RGB: [&str; 4] = ["-f", "rawvideo", "-pix_fmt", "rgb24"];
const ENCODE: [&str; 4] = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
const FRAME: usize = 64 * 48 * 3;

/// `count` frames of 64x48 pixels.
fn frames(dir: &Path, count: usize) -> Vec<u8> {
    let filter = "testsrc2=size=64x48:rate=10";
    let count = count.to_string();
    let source = ["-f", "lavfi", "-i", filter, "-frames:v", &count];
    ffmpeg(&[&source, &RGB[..], &["frames.rgb"]].concat(), dir);
    std::fs::read(dir.join("frames.rgb")).unwrap()
}

/// CoreAV with the pinned FFmpeg's libx264 as its encoder and `fallback` as
/// the program for what it does not run itself.
fn native(dir: &Path, args: &[&str], input: &[u8], fallback: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y"])
        .args(args)
        .current_dir(dir)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", fallback)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    bounded::output(&mut command, Some(input.to_vec()), LIMIT).unwrap()
}

fn reference(dir: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command.args(["-v", "error", "-y"]).args(args);
    command.current_dir(dir);
    bounded::output(&mut command, Some(input.to_vec()), LIMIT).unwrap()
}

/// Everything the pinned ffprobe reads from an output but its encoder's name
/// and the sizes, which the converted samples change.
fn fields(dir: &Path, output: &str) -> String {
    let entries = "stream=codec_name,profile,level,pix_fmt,width,height,coded_width,\
        coded_height,has_b_frames,sample_aspect_ratio,display_aspect_ratio,color_range,\
        color_space,color_transfer,color_primaries,chroma_location,field_order,r_frame_rate,\
        avg_frame_rate,time_base,start_pts,duration_ts,duration,nb_frames:\
        stream_tags=language,handler_name:stream_disposition:\
        format=nb_streams,format_name,start_time,duration:format_tags:\
        packet=pts,dts,duration,flags";
    let entries = entries.replace(' ', "");
    probe(dir, &["-show_entries", &entries, "-of", "flat", output])
}

/// The list of key frames, the edit list, the movie's clock and length and
/// the track's length, which ffprobe shows rounded or takes from the pictures instead.
fn boxes(dir: &Path, output: &str) -> [Option<Vec<u8>>; 4] {
    let bytes = std::fs::read(dir.join(output)).unwrap();
    let kinds = [
        (b"stss", 0, 0),
        (b"elst", 0, 0),
        (b"mvhd", 12, 8),
        (b"tkhd", 20, 4),
    ];
    kinds.map(|(kind, skipped, length)| {
        let at = bytes.windows(4).rposition(|w| w == kind)?;
        let size = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap());
        let end = at - 4 + usize::try_from(size).unwrap();
        let end = if length == 0 {
            end
        } else {
            at + 4 + skipped + length
        };
        Some(bytes[at + 4 + skipped..end].to_vec())
    })
}

fn samples(dir: &Path, output: &str) -> Vec<u8> {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command.args(["-v", "error"]).args(policy());
    command.args(["-i", output, "-f", "rawvideo", "-"]);
    success(command.current_dir(dir).output().unwrap())
}

#[test]
fn raw_rgb_encodes_match_the_pinned_ffmpeg() {
    let fixture = Fixture::new("raw-video-match");
    let dir = &fixture.0;
    let input = frames(dir, 12);
    let size = ["-s", "64x48"];
    for (rate, count) in [
        (&["-r", "10"][..], 12),
        (&["-r", "10"], 1),
        (&["-framerate", "24", "-r", "10"], 12),
        (&["-framerate", "30"], 12),
        (&["-framerate", "30"], 2),
        (&["-framerate", "30"], 4),
        (&["-framerate", "30"], 7),
        (&["-r", "30000/1001"], 12),
        (&["-r", "29.97"], 3),
        (&["-r", "1/2"], 2),
        (&["-r", "90000"], 12),
        (&[], 12),
    ] {
        // Lossless, so the decoded samples are the converted ones.
        for options in [&["-crf", "0"][..], &["-preset", "fast", "-g", "5"]] {
            let args = [&RGB[..], rate, &size, &["-i", "pipe:0"], &ENCODE, options].concat();
            let input = &input[..count * FRAME];
            let none = dir.join("no-fallback");
            let mine = native(dir, &[&args[..], &["mine.mp4"]].concat(), input, &none);
            assert!(mine.status.success(), "{args:?}: {mine:?}");
            success(reference(
                dir,
                &[&args[..], &["ffmpeg.mp4"]].concat(),
                input,
            ));
            assert_eq!(
                fields(dir, "mine.mp4"),
                fields(dir, "ffmpeg.mp4"),
                "{args:?}"
            );
            assert_eq!(boxes(dir, "mine.mp4"), boxes(dir, "ffmpeg.mp4"), "{args:?}");
            if options[1] == "0" {
                let (a, b) = (samples(dir, "mine.mp4"), samples(dir, "ffmpeg.mp4"));
                assert_eq!((a.len(), b.len()), (count * FRAME / 2, count * FRAME / 2));
                assert!(a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 1));
            }
        }
    }
}

/// Unlike frames, which libx264 encodes without reordering the first ones.
#[test]
fn the_edit_of_raw_noise_is_as_long_as_the_pinned_ffmpegs() {
    let fixture = Fixture::new("raw-video-noise");
    let dir = &fixture.0;
    let mut state = 1_u32;
    let noise = std::iter::repeat_with(|| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        state.to_be_bytes()[0]
    });
    let input: Vec<u8> = noise.take(4 * FRAME).collect();
    let size = ["-r", "30", "-s", "64x48", "-i", "-"];
    let args = [&RGB[..], &size, &ENCODE].concat();
    let none = dir.join("no-fallback");
    let run = native(dir, &[&args[..], &["mine.mp4"]].concat(), &input, &none);
    assert!(run.status.success(), "{run:?}");
    success(reference(
        dir,
        &[&args[..], &["ffmpeg.mp4"]].concat(),
        &input,
    ));
    assert_eq!(fields(dir, "mine.mp4"), fields(dir, "ffmpeg.mp4"));
    assert_eq!(boxes(dir, "mine.mp4"), boxes(dir, "ffmpeg.mp4"));
}

#[test]
fn a_file_and_every_name_of_the_pipe_give_the_same_bytes() {
    let fixture = Fixture::new("raw-video-names");
    let dir = &fixture.0;
    let input = frames(dir, 5);
    let none = dir.join("no-fallback");
    let mut outputs = Vec::new();
    for (name, size) in [
        ("frames.rgb", "-s"),
        ("-", "-video_size"),
        ("pipe:", "-s"),
        ("pipe:0", "-s"),
    ] {
        let before = [&RGB[..], &["-r", "10", size, "64x48", "-i", name]].concat();
        let args = [&before[..], &ENCODE, &["-threads", "1", "out.mp4"]].concat();
        let run = native(dir, &args, &input, &none);
        assert!(run.status.success(), "{name}: {run:?}");
        outputs.push(std::fs::read(dir.join("out.mp4")).unwrap());
    }
    assert!(outputs.iter().all(|output| *output == outputs[0]));
}

#[test]
fn a_cut_last_frame_is_left_out_with_a_warning() {
    let fixture = Fixture::new("raw-video-cut");
    let dir = &fixture.0;
    let input = &frames(dir, 3)[..2 * FRAME + 1_000];
    let args = [&RGB[..], &["-r", "10", "-s", "64x48", "-i", "-"], &ENCODE].concat();
    let none = dir.join("no-fallback");
    let run = native(dir, &[&args[..], &["mine.mp4"]].concat(), input, &none);
    assert!(run.status.success(), "{run:?}");
    let warning = String::from_utf8(run.stderr).unwrap();
    assert!(warning.contains("the last 1000 bytes"), "{warning}");
    success(reference(
        dir,
        &[&args[..], &["ffmpeg.mp4"]].concat(),
        input,
    ));
    assert_eq!(fields(dir, "mine.mp4"), fields(dir, "ffmpeg.mp4"));
}

/// The fallback gets the whole pipe, also what was read to see that it holds
/// no frame.
#[test]
fn what_is_not_native_gives_the_pinned_ffmpegs_file_and_status() {
    let fixture = Fixture::new("raw-video-fallback");
    let dir = &fixture.0;
    let input = frames(dir, 4);
    let size = &["-r", "10", "-s", "64x48", "-i", "-"][..];
    let plain = [&RGB[..], size, &ENCODE].concat();
    let bgr = ["-f", "rawvideo", "-pix_fmt", "bgr24"];
    let odd = ["-r", "10", "-s", "63x47", "-i", "-"];
    let cases: [(Vec<&str>, usize, &str); 11] = [
        (plain.clone(), 5_000, "short.mp4"),
        (plain.clone(), 0, "empty.mp4"),
        (plain.clone(), input.len(), "other.h264"),
        ([&RGB[..], &odd, &ENCODE].concat(), input.len(), "odd.mp4"),
        ([&bgr[..], size, &ENCODE].concat(), input.len(), "bgr.mp4"),
        (
            [&plain[..], &["-f", "null"]].concat(),
            input.len(),
            "null.mp4",
        ),
        (
            [&RGB[..], size, &["-c:v", "libx264"]].concat(),
            input.len(),
            "444.mp4",
        ),
        (
            [&plain[..], &["-vf", "scale=32:24"]].concat(),
            input.len(),
            "filter.mp4",
        ),
        (
            [&plain[..], &["-frames:v", "2"]].concat(),
            input.len(),
            "limit.mp4",
        ),
        (
            [&plain[..], &["-ss", "0.1"]].concat(),
            input.len(),
            "seek.mp4",
        ),
        (
            [&plain[..], &["-map", "0:v"]].concat(),
            input.len(),
            "map.mp4",
        ),
    ];
    for (args, bytes, name) in cases {
        let args = [&args[..], &["-threads", "1", name]].concat();
        let input = &input[..bytes];
        let refused = native(dir, &args, input, &dir.join("no-fallback"));
        assert!(!refused.status.success(), "{args:?}");
        assert!(!dir.join(name).exists(), "{args:?}");
        let theirs = reference(dir, &args, input);
        let expected = std::fs::read(dir.join(name)).ok();
        let _ = std::fs::remove_file(dir.join(name));
        let run = native(dir, &args, input, test_oracle::require().ffmpeg());
        assert_eq!(run.status.code(), theirs.status.code(), "{args:?}: {run:?}");
        assert!(
            std::fs::read(dir.join(name)).ok() == expected,
            "{args:?}: {run:?}"
        );
    }
}

/// The exit status of a command that ends by itself.
fn ended(child: &mut Child) -> Option<i32> {
    let end = Instant::now() + LIMIT;
    loop {
        match child.try_wait().unwrap() {
            Some(status) => return status.code(),
            None if Instant::now() > end => {
                child.kill().unwrap();
                child.wait().unwrap();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// CoreAV encoding a pipe that gets `input` and stays open.
fn live(dir: &Path, input: &[u8], encoder: &Path) -> (Child, ChildStdin) {
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let mut child = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y"])
        .args([&RGB[..], &size, &ENCODE, &["out.mp4"]].concat())
        .current_dir(dir)
        .env("COREAV_FFMPEG", encoder)
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", dir.join("no-fallback"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    bounded::feed(&mut pipe, input).unwrap();
    (child, pipe)
}

fn signal(child: &Child, name: &str) {
    let process = child.id().to_string();
    let sent = Command::new("kill").args([name, &process]).status();
    assert!(sent.unwrap().success());
}

/// What a command left beside its output.
fn temporaries(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.starts_with('.')).collect()
}

fn until(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "subprocess target of a_signal_ends_only_the_command_it_came_in"]
fn two_commands_in_one_process() {
    let run = |input: &str| {
        let size = ["-s", "640x480", "-i", input];
        let args = [&["-y"], &RGB[..], &size, &ENCODE, &["out.mp4"]].concat();
        let args: Vec<_> = args.iter().map(ToString::to_string).collect();
        coreav_cli::ffmpeg::run(&args, coreav_cli::strict_safe::StrictSafe::new(false))
    };
    assert!(matches!(run("-"), Err(Stop::Interrupted)));
    assert!(matches!(run("short.rgb"), Err(Stop::Refused(_))));
    std::fs::write("both-ran", "").unwrap();
    std::thread::sleep(LIMIT);
}

/// The second command reads its own input to the end, and a signal after both
/// has its default effect.
#[test]
fn a_signal_ends_only_the_command_it_came_in() {
    let fixture = Fixture::new("raw-video-two-commands");
    let dir = &fixture.0;
    std::fs::write(dir.join("short.rgb"), "less than a frame").unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "two_commands_in_one_process"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    // More than a pipe holds, so the command has begun to read.
    pipe.write_all(&[0; 400_000]).unwrap();
    signal(&child, "-INT");
    until(|| dir.join("both-ran").exists());
    // Later than the time in which it would belong to the first.
    std::thread::sleep(Duration::from_millis(600));
    signal(&child, "-INT");
    assert_eq!(ended(&mut child), None);
    assert_eq!(child.wait().unwrap().signal(), Some(2));
}

/// The pinned FFmpeg writes the same file, but only once the writer goes on.
#[test]
fn a_signal_ends_a_stalled_pipe_with_a_whole_file() {
    let fixture = Fixture::new("raw-video-signal");
    let dir = &fixture.0;
    let input = frames(dir, 4);
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let args = [&RGB[..], &size, &ENCODE, &["ffmpeg.mp4"]].concat();
    success(reference(dir, &args, &input[..3 * FRAME]));
    // `timeout` of GNU coreutils sends its signal twice.
    for signals in [&["-INT"][..], &["-TERM"], &["-TERM", "-TERM"]] {
        let cut = &input[..3 * FRAME + 100];
        let (mut child, pipe) = live(dir, cut, test_oracle::require().ffmpeg());
        // Reading has begun, and what the pipe holds is read before it ends.
        until(|| !temporaries(dir).is_empty());
        std::thread::sleep(Duration::from_millis(500));
        signals.iter().for_each(|name| signal(&child, name));
        assert_eq!(ended(&mut child), Some(255), "{signals:?}");
        drop(pipe);
        assert_eq!(fields(dir, "out.mp4"), fields(dir, "ffmpeg.mp4"));
        assert_eq!(boxes(dir, "out.mp4"), boxes(dir, "ffmpeg.mp4"));
        assert_eq!(temporaries(dir), [""; 0]);
        std::fs::remove_file(dir.join("out.mp4")).unwrap();
    }
}

fn script(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_later_signal_ends_the_command_at_once_and_deletes_nothing() {
    let fixture = Fixture::new("raw-video-two-signals");
    let dir = &fixture.0;
    let encoder = script(dir, "encoder", "cat > /dev/null; sleep 100");
    let input = vec![0; 2 * FRAME];
    std::fs::write(dir.join("out.mp4"), "kept").unwrap();
    let (mut child, _pipe) = live(dir, &input, &encoder);
    until(|| !temporaries(dir).is_empty());
    let unrelated = dir.join(format!(".notes.coreav-{}.backup", child.id()));
    std::fs::write(&unrelated, "unrelated").unwrap();
    signal(&child, "-INT");
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none());
    let sent = Instant::now();
    signal(&child, "-INT");
    assert_eq!(ended(&mut child), None);
    assert!(sent.elapsed() < Duration::from_secs(10));
    assert_eq!(child.wait().unwrap().signal(), Some(2));
    assert_eq!(std::fs::read(unrelated).unwrap(), b"unrelated");
    assert_eq!(std::fs::read(dir.join("out.mp4")).unwrap(), b"kept");
}

#[test]
fn an_encoder_that_fails_is_reported_while_the_pipe_stalls() {
    let fixture = Fixture::new("raw-video-stalled-failure");
    let dir = &fixture.0;
    let encoder = script(dir, "encoder", "exit 1");
    let (mut child, pipe) = live(dir, &[0; FRAME], &encoder);
    assert_eq!(ended(&mut child), Some(1));
    drop(pipe);
    assert_eq!(temporaries(dir), [""; 0]);
}

/// The encoder fails once it has every frame that was written, so none may
/// wait for the next one.
#[test]
fn frames_of_a_stalled_pipe_reach_the_encoder() {
    let fixture = Fixture::new("raw-video-stalled-frames");
    let dir = &fixture.0;
    for count in [2, 3] {
        let bytes = count * FRAME / 2;
        let encoder = script(dir, "encoder", &format!("head -c {bytes} >&2; exit 1"));
        let (mut child, pipe) = live(dir, &vec![0; count * FRAME], &encoder);
        assert_eq!(ended(&mut child), Some(1), "{count} frames");
        drop(pipe);
        assert_eq!(temporaries(dir), [""; 0]);
    }
}

/// The writer of the pipe is still running, so only a command that reads
/// nothing before it is refused ends. FFmpeg opens the encoder after reading
/// more than one frame, so only the end of the pipe shows its answer to some.
#[test]
fn a_refused_command_does_not_wait_for_the_pipe() {
    let fixture = Fixture::new("raw-video-open-pipe");
    let dir = &fixture.0;
    let input = frames(dir, 1);
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let encode = [&ENCODE[..], &["-threads", "1"]].concat();
    let late = [&encode[..], &["-max_muxing_queue_size", "4294967295"]].concat();
    for (options, output, waits, status) in [
        (vec!["-vn", "-f", "s16le"], "-", false, 234),
        (vec!["-f", "f32le"], "-", false, 234),
        ([&encode[..], &["-f", "null"]].concat(), "-", true, 0),
        (late, "out.mp4", false, 234),
        (
            [&encode[..], &["-profile:v", "high", "-crf", "0"]].concat(),
            "out.mp4",
            true,
            234,
        ),
        (
            [&encode[..], &["-profile:v", "main", "-crf", "0.9"]].concat(),
            "out.mp4",
            true,
            234,
        ),
    ] {
        let mut statuses = Vec::new();
        for fallback in [None, Some(test_oracle::require().ffmpeg())] {
            let mut child = Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["ffmpeg", "-y", "-v", "error"])
                .args([&RGB[..], &size, &options, &[output]].concat())
                .current_dir(dir)
                .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
                .env("COREAV_X264", dir.join("no-x264-program"))
                .env(
                    "COREAV_FALLBACK",
                    fallback.unwrap_or(&dir.join("no-fallback")),
                )
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .env_remove("COREAV_STRICT_SAFE")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut pipe = child.stdin.take();
            bounded::feed(pipe.as_mut().unwrap(), &input).unwrap();
            if waits && fallback.is_some() {
                pipe = None;
            }
            statuses.push(ended(&mut child));
            drop(pipe);
            // FFmpeg can leave an empty file.
            assert!(fallback.is_some() || !dir.join("out.mp4").exists());
            let _ = std::fs::remove_file(dir.join("out.mp4"));
        }
        assert_eq!(statuses, [Some(4), Some(status)], "{options:?}");
    }
}

/// FFmpeg writes other random identifiers into every Matroska file.
#[test]
fn matroska_output_is_left_to_the_fallback() {
    let fixture = Fixture::new("raw-video-matroska");
    let dir = &fixture.0;
    let input = frames(dir, 4);
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let args = [&RGB[..], &size, &ENCODE, &["out.mkv"]].concat();
    let refused = native(dir, &args, &input, &dir.join("no-fallback"));
    assert_eq!(refused.status.code(), Some(4), "{refused:?}");
    let run = native(dir, &args, &input, test_oracle::require().ffmpeg());
    assert!(run.status.success(), "{run:?}");
    let fields = fields(dir, "out.mkv");
    assert!(
        fields.contains(r#"format.format_name="matroska,webm""#),
        "{fields}"
    );
}

/// libx264 lists its options in the first picture.
#[test]
fn a_bit_rate_and_a_preset_reach_the_encoder() {
    let fixture = Fixture::new("raw-video-options");
    let dir = &fixture.0;
    let input = frames(dir, 4);
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let options = ["-b:v", "300k", "-preset", "fast", "-threads", "1"];
    let args = [&RGB[..], &size, &ENCODE, &options].concat();
    let listed = |file: &str| {
        let bytes = std::fs::read(dir.join(file)).unwrap();
        let start = bytes.windows(9).position(|w| w == b"options: ").unwrap();
        let text = bytes[start..].split(|b| *b == 0).next().unwrap();
        String::from_utf8(text.to_vec()).unwrap()
    };
    let none = dir.join("no-fallback");
    let run = native(dir, &[&args[..], &["mine.mp4"]].concat(), &input, &none);
    assert!(run.status.success(), "{run:?}");
    success(reference(
        dir,
        &[&args[..], &["ffmpeg.mp4"]].concat(),
        &input,
    ));
    assert!(listed("mine.mp4").contains("rc=abr mbtree=1 bitrate=300 "));
    assert_eq!(listed("mine.mp4"), listed("ffmpeg.mp4"));
}

/// Nothing is left in the pipe for FFmpeg once frames were encoded.
#[test]
fn an_encoder_that_fails_after_reading_a_pipe_starts_no_fallback() {
    let fixture = Fixture::new("raw-video-failure");
    let dir = &fixture.0;
    let input = frames(dir, 4);
    let encoder = script(dir, "encoder", "cat > /dev/null; exit 1");
    let fallback = script(dir, "ffmpeg", "echo ran > fallback-ran");
    // With `-g`, a failed encode of a file is run again by the fallback.
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let args = [&RGB[..], &size, &ENCODE, &["-g", "5"]].concat();
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y"])
        .args(args)
        .arg("out.mp4")
        .current_dir(dir)
        .env("COREAV_FFMPEG", encoder)
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", fallback)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    let run = bounded::output(&mut command, Some(input), LIMIT).unwrap();
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(!dir.join("fallback-ran").exists() && !dir.join("out.mp4").exists());
}

/// Rows of far colours, which show the weights of the chroma filter.
const STRIPES: &str = "geq=r=255*mod(floor((Y+N)/2)\\,2):g=r(X\\,Y):b=255-r(X\\,Y)";

/// `count` numbered PNG files of STRIPES in `size` with square pixels.
fn stripes(dir: &Path, size: &str, pattern: &str) {
    let filter = format!("scale={size},setsar=1,format=gbrp,{STRIPES},format=rgb24");
    png_files(dir, &["-vf", &filter], 4, 1, pattern);
}

/// `count` numbered PNG files of 64x48 pixels from the pinned FFmpeg, named
/// by `pattern` from `start` on.
fn png_files(dir: &Path, options: &[&str], count: usize, start: usize, pattern: &str) {
    let source = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=10",
        "-frames:v",
    ];
    let (count, start) = (count.to_string(), start.to_string());
    let numbers = [&count[..], "-start_number", &start];
    ffmpeg(&[&source, &numbers[..], options, &[pattern]].concat(), dir);
}

/// Encodes with both programs and compares everything but the encoder's name.
fn same(dir: &Path, args: &[&str]) {
    let none = dir.join("no-fallback");
    let run = native(dir, &[args, &["mine.mp4"]].concat(), &[], &none);
    assert!(run.status.success(), "{args:?}: {run:?}");
    success(reference(dir, &[args, &["ffmpeg.mp4"]].concat(), &[]));
    assert_eq!(
        fields(dir, "mine.mp4"),
        fields(dir, "ffmpeg.mp4"),
        "{args:?}"
    );
    assert_eq!(boxes(dir, "mine.mp4"), boxes(dir, "ffmpeg.mp4"), "{args:?}");
    // Lossless, so the decoded samples are the converted ones.
    if args.ends_with(&["-crf", "0"]) {
        let (a, b) = (samples(dir, "mine.mp4"), samples(dir, "ffmpeg.mp4"));
        assert_eq!(a.len(), b.len(), "{args:?}");
        assert!(
            a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 1),
            "{args:?}"
        );
    }
}

#[test]
fn numbered_png_files_match_the_pinned_ffmpeg() {
    let fixture = Fixture::new("png-files-match");
    let dir = &fixture.0;
    png_files(dir, &["-pix_fmt", "rgb24"], 7, 1, "rgb-%02d.png");
    png_files(dir, &["-pix_fmt", "rgba"], 7, 0, "rgba-%d.png");
    png_files(
        dir,
        &["-vf", "setsar=0", "-pix_fmt", "rgb24"],
        3,
        1,
        "plain-%03d.png",
    );
    for args in [
        &[
            "-framerate",
            "10",
            "-i",
            "rgb-%02d.png",
            "-pix_fmt",
            "yuv420p",
        ][..],
        &["-framerate", "30000/1001", "-i", "rgb-%02d.png"],
        &["-framerate", "24", "-r", "10", "-i", "rgb-%02d.png"],
        &["-f", "image2", "-i", "rgba-%d.png"],
        &["-framerate", "1/2", "-i", "plain-%03d.png"],
    ] {
        for options in [&["-crf", "0"][..], &["-preset", "fast", "-g", "5"]] {
            same(dir, &[args, &ENCODE, options].concat());
        }
    }
    let shapes = |input| {
        same(dir, &[&["-i", input], &ENCODE[..]].concat());
        fields(dir, "mine.mp4").contains(r#"sample_aspect_ratio="1:1""#)
    };
    assert!(shapes("rgb-%02d.png") && !shapes("plain-%03d.png"));
    for size in ["2:12", "64:12", "2:48"] {
        stripes(dir, size, "small-%d.png");
        same(
            dir,
            &[&["-i", "small-%d.png"], &ENCODE[..], &["-crf", "0"]].concat(),
        );
    }
}

/// A file whose own name holds a number's pattern is read as what it is.
#[test]
fn a_video_named_like_png_files_stays_native() {
    let fixture = Fixture::new("png-files-literal");
    let dir = &fixture.0;
    png_files(dir, &[], 7, 0, "a-%d.png");
    let made = [&["-i", "a-%d.png"], &ENCODE[..], &["plain.mp4"]].concat();
    success(reference(dir, &made, &[]));
    std::fs::copy(dir.join("plain.mp4"), dir.join("a-%d.png")).unwrap();
    for options in [&["-c", "copy"][..], &ENCODE] {
        let [named, plain] = ["a-%d.png", "plain.mp4"].map(|input| {
            let args = [&["-i", input], options, &["out.mp4"]].concat();
            let run = native(dir, &args, &[], &dir.join("no-fallback"));
            assert!(run.status.success(), "{args:?}: {run:?}");
            std::fs::read(dir.join("out.mp4")).unwrap()
        });
        assert!(named == plain, "{options:?}");
    }
}

/// The first of five numbers that has a file starts the video, and the first
/// number without one ends it.
#[test]
fn png_files_are_numbered_as_in_the_pinned_ffmpeg() {
    let fixture = Fixture::new("png-files-numbers");
    let dir = &fixture.0;
    png_files(dir, &[], 9, 4, "a-%d.png");
    png_files(dir, &[], 4, 98, "b-%02d.png");
    std::fs::remove_file(dir.join("a-10.png")).unwrap();
    let frames = |options: &[&str], input| {
        same(dir, &[options, &["-i", input], &ENCODE].concat());
        samples(dir, "mine.mp4").len() / (FRAME / 2)
    };
    assert_eq!(frames(&[], "a-%d.png"), 6);
    assert_eq!(frames(&["-start_number", "6"], "a-%d.png"), 4);
    assert_eq!(frames(&["-start_number", "10"], "a-%d.png"), 2);
    assert_eq!(frames(&["-start_number", "95"], "b-%02d.png"), 4);
}

/// Also when only a later file shows that the command is not native. What was
/// at the output is kept until the fallback runs.
#[test]
fn png_files_that_are_not_native_give_the_pinned_ffmpegs_file() {
    let fixture = Fixture::new("png-files-fallback");
    let dir = &fixture.0;
    let write = |name: &str, options: &[&str]| png_files(dir, options, 3, 1, name);
    write("late-%d.png", &["-start_number", "5"]);
    write("gray-%d.png", &["-pix_fmt", "gray"]);
    write("deep-%d.png", &["-pix_fmt", "rgb48be"]);
    write("shape-%d.png", &["-vf", "setsar=4/3"]);
    write(
        "colour-%d.png",
        &["-vf", "format=rgb24,setparams=color_trc=bt709"],
    );
    stripes(dir, "64:10", "low-%d.png");
    write("plain-%d.png", &[]);
    for (name, options) in [
        ("size-%d.png", &["-s", "32x24"][..]),
        ("depth-%d.png", &["-pix_fmt", "gray"]),
    ] {
        write(name, options);
        for number in [1, 2] {
            let to = name.replace("%d", &number.to_string());
            std::fs::copy(dir.join(format!("plain-{number}.png")), dir.join(to)).unwrap();
        }
    }
    write("cut-%d.png", &[]);
    let whole = std::fs::read(dir.join("cut-3.png")).unwrap();
    std::fs::write(dir.join("cut-3.png"), &whole[..whole.len() / 2]).unwrap();
    std::fs::copy(dir.join("plain-1.png"), dir.join("named-%d.png")).unwrap();
    write("named-%d.png", &[]);
    for (input, options) in [
        ("late-%d.png", &ENCODE[..]),
        ("gray-%d.png", &ENCODE),
        ("deep-%d.png", &ENCODE),
        ("shape-%d.png", &ENCODE),
        ("colour-%d.png", &ENCODE),
        ("low-%d.png", &ENCODE),
        ("size-%d.png", &ENCODE),
        ("depth-%d.png", &ENCODE),
        ("cut-%d.png", &ENCODE),
        ("named-%d.png", &ENCODE),
        ("none-%d.png", &ENCODE),
        ("plain-%d.png", &["-c:v", "libx264"]),
        ("plain-%d.png", &["-pix_fmt", "yuv420p", "-r", "20"]),
    ] {
        let args = [&["-i", input], options, &["-threads", "1", "out.mp4"]].concat();
        std::fs::write(dir.join("out.mp4"), "kept").unwrap();
        let refused = native(dir, &args, &[], &dir.join("no-fallback"));
        assert_eq!(refused.status.code(), Some(4), "{args:?}: {refused:?}");
        assert_eq!(
            std::fs::read(dir.join("out.mp4")).unwrap(),
            b"kept",
            "{args:?}"
        );
        let theirs = reference(dir, &args, &[]);
        let expected = std::fs::read(dir.join("out.mp4")).unwrap();
        std::fs::write(dir.join("out.mp4"), "kept").unwrap();
        let run = native(dir, &args, &[], test_oracle::require().ffmpeg());
        assert_eq!(run.status.code(), theirs.status.code(), "{args:?}: {run:?}");
        assert!(
            std::fs::read(dir.join("out.mp4")).unwrap() == expected,
            "{args:?}"
        );
    }
}

/// Encodes 100 numbered PNG files of one picture. The encoder reads nothing
/// for a second, so only the first of them are read when this returns.
fn slow_encode(dir: &Path) -> Child {
    png_files(dir, &["-pix_fmt", "rgb24"], 1, 1, "a-%d.png");
    link(dir, 2..=100);
    let program = test_oracle::require().ffmpeg().display().to_string();
    let encoder = script(dir, "encoder", &format!("sleep 1; exec '{program}' \"$@\""));
    let child = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i", "a-%d.png"])
        .args(ENCODE)
        .arg("out.mp4")
        .current_dir(dir)
        .env("COREAV_FFMPEG", encoder)
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", dir.join("no-fallback"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    until(|| !temporaries(dir).is_empty());
    std::thread::sleep(Duration::from_millis(300));
    child
}

fn link(dir: &Path, numbers: std::ops::RangeInclusive<usize>) {
    for number in numbers {
        std::fs::hard_link(dir.join("a-1.png"), dir.join(format!("a-{number}.png"))).unwrap();
    }
}

#[test]
fn a_signal_ends_png_files_with_a_whole_file() {
    let fixture = Fixture::new("png-files-signal");
    let dir = &fixture.0;
    let mut child = slow_encode(dir);
    signal(&child, "-INT");
    assert_eq!(ended(&mut child), Some(255));
    let frames = samples(dir, "out.mp4").len() / (FRAME / 2);
    assert!((1..100).contains(&frames), "{frames}");
    assert_eq!(temporaries(dir), [""; 0]);
}

/// FFmpeg looks for the last number once, when it opens the input.
#[test]
fn png_files_that_appear_later_are_left_out() {
    let fixture = Fixture::new("png-files-later");
    let dir = &fixture.0;
    let mut child = slow_encode(dir);
    link(dir, 101..=150);
    std::fs::write(dir.join("a-151.png"), "half a file").unwrap();
    assert_eq!(ended(&mut child), Some(0));
    assert_eq!(samples(dir, "out.mp4").len() / (FRAME / 2), 100);
}
