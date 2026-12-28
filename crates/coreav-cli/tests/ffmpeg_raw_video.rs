//! Raw `rgb24` frames from a pipe or a file, encoded with libx264 as the
//! pinned FFmpeg encodes them.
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
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

/// The writer of the pipe is still running, so only a command that reads
/// nothing before it is refused ends. FFmpeg opens the encoder after reading
/// more than one frame, so its own refusal of the last two needs the end.
#[test]
fn a_refused_command_does_not_wait_for_the_pipe() {
    let fixture = Fixture::new("raw-video-open-pipe");
    let dir = &fixture.0;
    let input = frames(dir, 1);
    let size = ["-r", "10", "-s", "64x48", "-i", "-"];
    let encode = [&ENCODE[..], &["-threads", "1"]].concat();
    let late = [&encode[..], &["-max_muxing_queue_size", "4294967295"]].concat();
    for (options, output, waits) in [
        (vec!["-vn", "-f", "s16le"], "-", false),
        (vec!["-f", "f32le"], "-", false),
        (late, "out.mp4", false),
        (
            [&encode[..], &["-profile:v", "high", "-crf", "0"]].concat(),
            "out.mp4",
            true,
        ),
        (
            [&encode[..], &["-profile:v", "main", "-crf", "0.9"]].concat(),
            "out.mp4",
            true,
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
            // Fails when the command has ended already.
            let _ = pipe.as_mut().unwrap().write_all(&input);
            if waits && fallback.is_some() {
                pipe = None;
            }
            let end = Instant::now() + LIMIT;
            let status = loop {
                match child.try_wait().unwrap() {
                    Some(status) => break status.code(),
                    None if Instant::now() > end => {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        break None;
                    }
                    None => std::thread::sleep(Duration::from_millis(10)),
                }
            };
            drop(pipe);
            statuses.push(status);
            // FFmpeg can leave an empty file.
            assert!(fallback.is_some() || !dir.join("out.mp4").exists());
            let _ = std::fs::remove_file(dir.join("out.mp4"));
        }
        assert_eq!(statuses, [Some(4), Some(234)], "{options:?}");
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
    let script = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        path
    };
    let encoder = script("encoder", "cat > /dev/null; exit 1");
    let fallback = script("ffmpeg", "echo ran > fallback-ran");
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
