//! `--native-opus-encoder` changes the packets' bytes and the encoder's name of
//! the commands it takes, and nothing of any other command
//! (`docs/design/opus-encoder.md`, "Selection").
#![cfg(all(
    feature = "native-opus-encoder",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NO_PROGRAM: &str = "/nonexistent/no-ffmpeg-program";
/// Constant bit rate, which the native encoder takes at the default rate.
const TAKEN: [&str; 4] = ["-c:a", "libopus", "-vbr", "off"];

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn success(result: Output) -> Vec<u8> {
    assert!(result.status.success(), "{result:?}");
    result.stdout
}

fn oracle(dir: &Path, args: &[&str]) {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    );
}

/// Stereo and mono FLAC in Matroska, 2.5 and 1.7 seconds.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("coreav-opus-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let fixture = Fixture(dir);
    let stereo = "aevalsrc=0.3*sin(880*PI*t)|0.2*sin(1320*PI*t):s=48000:d=2.5";
    let mono = "sine=440:r=44100:d=1.7";
    for (source, file) in [(stereo, "stereo.mkv"), (mono, "mono.mkv")] {
        oracle(
            &fixture.0,
            &["-f", "lavfi", "-i", source, "-c:a", "flac", file],
        );
    }
    fixture
}

fn coreav(dir: &Path, outer: &[&str], args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(outer)
        .args(args)
        .current_dir(dir)
        .env("COREAV_FFMPEG", NO_PROGRAM)
        .env("COREAV_FALLBACK", NO_PROGRAM)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    command
}

/// Runs the encode with `outer` before the subcommand, and returns the file.
fn encode(dir: &Path, outer: &[&str], args: &[&str], file: &str) -> Vec<u8> {
    let args = [&["ffmpeg", "-y"], args, &[file]].concat();
    success(coreav(dir, outer, &args).output().unwrap());
    std::fs::read(dir.join(file)).unwrap()
}

/// What the oracle's `ffprobe` reads of the audio, without the encoder's tag.
fn probed(dir: &Path, file: &str) -> String {
    let output = Command::new(test_oracle::require().ffprobe())
        .args(["-v", "error", "-select_streams", "a", "-of", "default=nw=1"])
        .args(["-show_entries", "format=start_time,duration"])
        .args([
            "-show_entries",
            "stream:stream_tags:packet:packet_side_data",
        ])
        .arg(file)
        .current_dir(dir)
        .output();
    String::from_utf8(success(output.unwrap()))
        .unwrap()
        .lines()
        // The tag's length moves the packets.
        .filter(|line| {
            !line.to_lowercase().starts_with("tag:encoder=") && !line.starts_with("pos=")
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

fn names_the_native_encoder(bytes: &[u8]) -> bool {
    let name = b"CoreAV coreav-opus";
    bytes.windows(name.len()).any(|window| window == name)
}

#[test]
fn native_files_have_the_packets_and_times_of_libopus_files() {
    let fixture = fixture("times");
    let dir = &fixture.0;
    // Whole bytes a packet: libopus 1.4 rounds other rates down, 1.6 to the
    // nearest.
    for (source, rate) in [
        ("stereo.mkv", "96k"),
        ("stereo.mkv", "64400"),
        ("stereo.mkv", "510k"),
        ("mono.mkv", "64k"),
    ] {
        for container in ["opus", "mka", "webm", "mp4"] {
            let args = [&["-i", source], &TAKEN[..], &["-b:a", rate]].concat();
            let (native, plain) = (format!("n.{container}"), format!("p.{container}"));
            let mine = encode(dir, &["--native-opus-encoder"], &args, &native);
            let theirs = encode(dir, &[], &args, &plain);
            assert_ne!(mine, theirs, "{source} {rate} {container}");
            // MP4 has no tag for it.
            assert_eq!(names_the_native_encoder(&mine), container != "mp4");
            assert!(!names_the_native_encoder(&theirs));
            assert_eq!(probed(dir, &native), probed(dir, &plain));
        }
    }
}

/// The sizes of variable packets are the encoder's own; their times are not.
#[test]
fn variable_rates_are_native_too() {
    let fixture = fixture("variable");
    let dir = &fixture.0;
    let times = |file: &str| -> Vec<String> {
        let probed = probed(dir, file);
        let kept = probed
            .lines()
            .filter(|line| !line.starts_with("size=") && !line.starts_with("bit_rate="));
        kept.map(str::to_owned).collect()
    };
    for options in [&[][..], &["-vbr", "on"], &["-vbr", "constrained"]] {
        for source in ["stereo.mkv", "mono.mkv"] {
            let args = [&["-i", source, "-c:a", "libopus"], options].concat();
            let mine = encode(dir, &["--native-opus-encoder"], &args, "native.mka");
            let theirs = encode(dir, &[], &args, "plain.mka");
            let native = names_the_native_encoder(&mine);
            // The default rate of a mono file, 48 or 64 kbit/s, decides.
            assert!(native || source == "mono.mkv", "{options:?}");
            assert!(native || mine == theirs);
            assert_eq!(times("native.mka"), times("plain.mka"), "{options:?}");
        }
    }
}

#[test]
fn every_other_command_keeps_its_bytes() {
    let fixture = fixture("others");
    let dir = &fixture.0;
    // Ogg has a random serial number.
    let same = |outer: &[&str], options: &[&str]| {
        let args = [&["-i", "stereo.mkv", "-c:a", "libopus"], options].concat();
        let theirs = encode(dir, outer, &args, "plain.mka");
        let outer = [&["--native-opus-encoder"], outer].concat();
        let mine = encode(dir, &outer, &args, "native.mka");
        assert!(mine == theirs, "{outer:?} {options:?}");
    };
    let options: [&[&str]; 11] = [
        &["-b:a", "63999"],
        &["-vbr", "off", "-b:a", "63999"],
        &["-vbr", "off", "-b:a", "512k"],
        &["-vbr", "off", "-ar", "24000"],
        &["-vbr", "off", "-application", "voip"],
        &["-vbr", "off", "-application", "lowdelay"],
        &["-vbr", "off", "-frame_duration", "10"],
        &["-vbr", "off", "-compression_level", "5"],
        &["-vbr", "off", "-cutoff", "20000"],
        &["-vbr", "off", "-fec", "on"],
        &["-vbr", "off", "-packet_loss", "1"],
    ];
    for options in options {
        same(&[], options);
    }
    if cfg!(target_os = "linux") {
        // Elsewhere strict-safe mode starts no encoder process.
        same(&["--strict-safe"], &["-vbr", "off"]);
    }
}

#[test]
fn refusals_and_help_keep_their_bytes() {
    let dir = std::env::temp_dir();
    for args in [
        &["ffmpeg", "-h"][..],
        &["ffmpeg", "-i", "/nonexistent/in.mkv", "out.opus"],
        &[
            "ffmpeg", "-i", "-", "-c:a", "libopus", "-vbr", "off", "o.opus",
        ],
        &["ffmpeg", "-i", "in.mkv", "-c:a", "libvorbis", "out.ogg"],
        &["ffmpeg", "-nonsense"],
    ] {
        let run = |outer: &[&str]| {
            let output = coreav(&dir, outer, args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            (output.status.code(), output.stdout, output.stderr)
        };
        assert_eq!(run(&["--native-opus-encoder"]), run(&[]), "{args:?}");
    }
}

#[test]
fn selection_requires_the_ffmpeg_command() {
    let output = coreav(
        &std::env::temp_dir(),
        &["--native-opus-encoder"],
        &["ffprobe", "-h"],
    )
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("--native-opus-encoder requires the ffmpeg command"));
}

/// Beside an encoded video the audio takes the same path.
#[cfg(feature = "native-h264")]
#[test]
fn audio_beside_an_encoded_video_is_native_too() {
    let fixture = fixture("video");
    let dir = &fixture.0;
    let video = ["-f", "lavfi", "-i", "color=s=64x64:r=25:d=2.5"];
    let codecs = ["-c:v", "libx264", "-c:a", "copy", "both.mkv"];
    oracle(dir, &[&video[..], &["-i", "stereo.mkv"], &codecs].concat());
    let run = |outer: &[&str], file: &str| {
        let args = [
            &["ffmpeg", "-y", "-i", "both.mkv", "-c:v", "libx264"],
            &TAKEN[..],
        ]
        .concat();
        let output = coreav(dir, outer, &[&args[..], &[file]].concat())
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .output();
        success(output.unwrap());
    };
    run(&["--native-opus-encoder"], "native.mp4");
    run(&[], "plain.mp4");
    let read = |file: &str| std::fs::read(dir.join(file)).unwrap();
    assert_ne!(read("native.mp4"), read("plain.mp4"));
    assert_eq!(probed(dir, "native.mp4"), probed(dir, "plain.mp4"));
}
