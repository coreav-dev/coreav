//! `-g` beside libx264, and unusual frame rates: the coded video is the
//! pinned FFmpeg's.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

mod encoded_mp4;

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use encoded_mp4::{Fixture, ffmpeg, native, observed, probe};

const LIMIT: Duration = Duration::from_secs(120);

/// Six seconds of video at `rate` frames a second beside a tone.
fn source(dir: &Path, file: &str, rate: &str) {
    let video = format!("testsrc2=size=64x48:rate={rate}:duration=6");
    let tone = "sine=frequency=440:sample_rate=48000:duration=6";
    let inputs = ["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", tone];
    let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    let audio = ["-c:a", "aac", "-aac_pns", "0", file];
    ffmpeg(&[&inputs, &coded[..], &audio].concat(), dir);
}

/// Every video packet's size, flags and hash. The first holds x264's
/// settings, and with them both GOP lengths.
fn video(dir: &Path, file: &str) -> Vec<String> {
    let entries = "packet=pts_time,size,flags,data_hash";
    let select = ["-select_streams", "v:0", "-show_entries", entries];
    let more = ["-show_data_hash", "md5", "-of", "csv=p=0", file];
    probe(dir, &[&select[..], &more].concat())
        .lines()
        .map(str::to_owned)
        .collect()
}

fn keyframes(packets: &[String]) -> usize {
    packets.iter().filter(|line| line.contains("K_")).count()
}

#[test]
fn gop_lengths_match_the_pinned_ffmpeg() {
    let fixture = Fixture::new("gop-match");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    source(dir, "ntsc.mp4", "24000/1001");
    source(dir, "sixty.mp4", "60");
    let cases: &[(&str, &[&str], &str, usize)] = &[
        ("ten.mp4", &["-g", "10"], "mp4", 6),
        ("ten.mp4", &["-g", "10", "-preset", "ultrafast"], "mp4", 6),
        ("ten.mp4", &["-g", "10", "-crf", "30"], "mkv", 6),
        ("ten.mp4", &["-c:v", "libx264", "-g", "1"], "mp4", 60),
        ("ten.mp4", &["-g", "0"], "mp4", 60),
        ("ten.mp4", &["-g", "2"], "mp4", 30),
        ("ten.mp4", &["-g", "300"], "mp4", 1),
        ("ten.mp4", &["-g", "7", "-g", "020"], "mp4", 3),
        ("ten.mp4", &["-g", "10", "-t", "2"], "mp4", 2),
        ("ntsc.mp4", &["-g", "19"], "mp4", 8),
        ("ntsc.mp4", &["-g", "48"], "mp4", 3),
        ("ntsc.mp4", &["-g", "250"], "mkv", 1),
        ("sixty.mp4", &["-g", "48"], "mp4", 8),
        ("sixty.mp4", &["-g", "300"], "mp4", 2),
        ("sixty.mp4", &["-g", "2147483647"], "mp4", 1),
    ];
    for (file, options, extension, count) in cases {
        let (output, reference) = (format!("native.{extension}"), format!("oracle.{extension}"));
        let options = [&["-c:v", "libx264", "-c:a", "aac"], *options].concat();
        let result = native(dir, &[], file, &options, &output);
        assert!(result.status.success(), "{file} {options:?}: {result:?}");
        ffmpeg(&[&["-i", file], &options[..], &[&reference]].concat(), dir);
        let packets = video(dir, &output);
        assert_eq!(packets, video(dir, &reference), "{file} {options:?}");
        assert_eq!(keyframes(&packets), *count, "{file} {options:?}");
        if *extension == "mp4" {
            assert_eq!(
                observed(dir, &output),
                observed(dir, &reference),
                "{file} {options:?}"
            );
        }
    }
}

/// The encoder is told a rate that FFmpeg would guess wrong from rounded
/// times, such as 7.3 frames a second.
#[test]
fn unusual_rates_encode_as_the_pinned_ffmpeg_does() {
    let fixture = Fixture::new("gop-rates");
    let dir = &fixture.0;
    let rates = [
        "7.3",
        "14.7",
        "23.7",
        "90",
        "12000/1001",
        "30000/1001",
        "60000/1001",
        "25",
    ];
    for rate in rates {
        source(dir, "source.mp4", rate);
        let options = ["-c:v", "libx264", "-preset", "fast", "-an"];
        let result = native(dir, &[], "source.mp4", &options, "native.mp4");
        assert!(result.status.success(), "{rate}: {result:?}");
        ffmpeg(
            &[&["-i", "source.mp4"], &options[..], &["oracle.mp4"]].concat(),
            dir,
        );
        assert_eq!(video(dir, "native.mp4"), video(dir, "oracle.mp4"), "{rate}");
    }
}

/// The parameter sets count in no bit rate, and frames that MP4 or Matroska
/// times unevenly still have the source's rate or their own times.
#[test]
fn bit_rates_are_spent_as_the_pinned_ffmpeg_does() {
    let fixture = Fixture::new("gop-bit-rates");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    source(dir, "ntsc.mp4", "30000/1001");
    ffmpeg(&["-i", "ntsc.mp4", "-c", "copy", "ntsc.mkv"], dir);
    let uneven = ["-vf", "select='not(eq(mod(n,7),3))'", "-fps_mode", "vfr"];
    let more = ["-c:v", "libx264", "-an", "uneven.mp4"];
    ffmpeg(&[&["-i", "ntsc.mp4"], &uneven[..], &more].concat(), dir);
    ffmpeg(&["-i", "uneven.mp4", "-c", "copy", "uneven.mkv"], dir);
    let cases: &[(&str, &[&str], &str)] = &[
        ("ten.mp4", &["-b:v", "60k"], "mp4"),
        ("ten.mp4", &["-b:v", "200k", "-g", "10"], "flv"),
        ("ntsc.mp4", &["-b:v", "100k"], "mp4"),
        ("ntsc.mp4", &["-b:v", "2M", "-threads", "1"], "mkv"),
        ("ntsc.mp4", &["-b:v", "100k", "-ss", "1", "-t", "2"], "mp4"),
        ("ntsc.mp4", &["-b:v", "100k", "-frames:v", "1"], "mp4"),
        ("ntsc.mkv", &["-b:v", "100k"], "mp4"),
        ("uneven.mkv", &["-b:v", "100k"], "mkv"),
        (
            "uneven.mp4",
            &["-b:v", "100k", "-fps_mode", "passthrough"],
            "mp4",
        ),
    ];
    for (file, options, extension) in cases {
        let (output, reference) = (format!("native.{extension}"), format!("oracle.{extension}"));
        let options = [&["-c:v", "libx264", "-an"], *options].concat();
        let result = native(dir, &[], file, &options, &output);
        assert!(result.status.success(), "{file} {options:?}: {result:?}");
        ffmpeg(&[&["-i", file], &options[..], &[&reference]].concat(), dir);
        let pictures = |file: &str| {
            let packets = video(dir, file);
            assert!(!packets.is_empty());
            // Sizes, flags and hashes: how far the times agree is not this
            // test's subject.
            let parts = packets.iter().map(|line| line.split_once(',').unwrap().1);
            parts.map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(
            pictures(&output),
            pictures(&reference),
            "{file} {options:?}"
        );
    }
}

/// With `-b:v` too, the GOPs start and the frames are coded as in the pinned
/// FFmpeg's output.
#[test]
fn gop_lengths_beside_a_bit_rate_start_gops_where_the_pinned_ffmpeg_does() {
    let fixture = Fixture::new("gop-bitrate");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    let more = ["-preset", "ultrafast", "-strict", "-2", "-c:a", "aac"];
    let options = [&["-c:v", "libx264", "-b:v", "200k", "-g", "10"], &more[..]].concat();
    let result = native(dir, &[], "ten.mp4", &options, "native.mp4");
    assert!(result.status.success(), "{result:?}");
    ffmpeg(
        &[&["-i", "ten.mp4"], &options[..], &["oracle.mp4"]].concat(),
        dir,
    );
    let starts = |file| {
        let select = ["-select_streams", "v:0", "-show_entries"];
        probe(
            dir,
            &[&select[..], &["packet=pts,flags", "-of", "csv=p=0", file]].concat(),
        )
    };
    assert_eq!(starts("native.mp4"), starts("oracle.mp4"));
    assert_eq!(video(dir, "native.mp4"), video(dir, "oracle.mp4"));
    assert_eq!(keyframes(&video(dir, "native.mp4")), 6);
}

#[test]
fn other_gop_lengths_refuse_without_touching_the_destination() {
    let fixture = Fixture::new("gop-refused");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    std::fs::write(dir.join("kept.mp4"), "kept").unwrap();
    let refused: &[&[&str]] = &[
        &["-c:v", "libx264", "-g", "-1"],
        &["-c:v", "libx264", "-g", "+10"],
        &["-c:v", "libx264", "-g", "10.5"],
        &["-c:v", "libx264", "-g", "1e2"],
        &["-c:v", "libx264", "-g", "10k"],
        &["-c:v", "libx264", "-g", "2147483648"],
        &["-c:v", "libx264", "-g", ""],
        &["-c:v", "libx264", "-g:v", "10"],
        &["-c:v", "libx264", "-g", "10", "-keyint_min", "5"],
        &["-c:v", "libx264", "-g", "10", "-fps_mode", "passthrough"],
        &["-c", "copy", "-g", "10"],
        &["-c:v", "copy", "-c:a", "aac", "-g", "10"],
    ];
    for options in refused {
        let result = native(dir, &[], "ten.mp4", options, "kept.mp4");
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
    }
    let result = native(dir, &["-g", "10"], "ten.mp4", &["-an"], "kept.mp4");
    assert_eq!(result.status.code(), Some(4), "{result:?}");
}

/// `-n` keeps an existing output, the input itself included, and ends as
/// FFmpeg does. FFmpeg replaces numbered images even so; CoreAV keeps them.
#[test]
fn an_existing_output_kept_by_n_ends_as_ffmpeg_does() {
    let fixture = Fixture::new("gop-kept");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    let commands: &[&[&str]] = &[
        &["-c:v", "libx264", "-an", "-g", "10", "kept.mp4"],
        &["-c:v", "libx264", "-an", "kept.mp4"],
        &["-c:v", "copy", "-c:a", "aac", "kept.mp4"],
        &["-c", "copy", "kept.mp4"],
        &["kept.wav"],
        &["-frames:v", "1", "kept.png"],
        &["-c:v", "libx264", "-an", "-g", "10", "ten.mp4"],
        &["-c", "copy", "ten.mp4"],
    ];
    for name in ["kept.mp4", "kept.wav", "kept.png", "kept1.png"] {
        std::fs::write(dir.join(name), "kept").unwrap();
    }
    let source = std::fs::read(dir.join("ten.mp4")).unwrap();
    for options in commands {
        let options = [&["-n"], *options].concat();
        let output = options.last().unwrap();
        let before = std::fs::read(dir.join(output)).unwrap();
        let mut reference = Command::new(test_oracle::require().ffmpeg());
        let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
        coreav
            .arg("ffmpeg")
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"));
        let codes = [&mut reference, &mut coreav].map(|command| {
            command
                .args(["-i", "ten.mp4"])
                .args(&options)
                .current_dir(dir);
            let result = bounded::output(command, None, LIMIT).unwrap();
            assert_eq!(std::fs::read(dir.join(output)).unwrap(), before);
            result.status.code()
        });
        assert_eq!(codes, [Some(0); 2], "{options:?}");
    }
    assert_eq!(std::fs::read(dir.join("ten.mp4")).unwrap(), source);
    let coreav = |options: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
        command
            .args(["ffmpeg", "-n", "-i"])
            .args(options)
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .env("COREAV_FALLBACK", test_oracle::require().ffmpeg())
            .current_dir(dir);
        bounded::output(&mut command, None, LIMIT).unwrap()
    };
    let numbered = coreav(&["ten.mp4", "-frames:v", "1", "kept%d.png"]);
    assert_eq!(numbered.status.code(), Some(2), "{numbered:?}");
    let message = String::from_utf8_lossy(&numbered.stderr);
    assert!(message.contains("already exists"), "{message}");
    assert_eq!(std::fs::read(dir.join("kept1.png")).unwrap(), b"kept");
    // FFmpeg fails on an input it can't read before it looks at the output.
    let options = ["kept.mp4", "-c:v", "libx264", "-g", "10", "kept.mp4"];
    let unread = coreav(&options);
    let mut ffmpeg = Command::new(test_oracle::require().ffmpeg());
    ffmpeg.args(["-n", "-i"]).args(options).current_dir(dir);
    let reference = bounded::output(&mut ffmpeg, None, LIMIT).unwrap();
    assert!(!reference.status.success(), "{reference:?}");
    assert_eq!(unread.status.code(), reference.status.code(), "{unread:?}");
    assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
}

/// A directory that takes no new files until this is dropped.
struct Locked(PathBuf);

impl Locked {
    fn new(dir: PathBuf) -> Self {
        std::fs::set_permissions(&dir, Permissions::from_mode(0o555)).unwrap();
        Self(dir)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        std::fs::set_permissions(&self.0, Permissions::from_mode(0o755)).unwrap();
    }
}

/// An encode with `-g`, with `-re` or to FLV that fails after its input is
/// read is refused without a file left, and FFmpeg then finishes it.
#[test]
fn encodes_that_fail_after_reading_reach_the_fallback() {
    let fixture = Fixture::new("gop-failed");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    let large = "testsrc=size=8192x4608:rate=1:duration=1";
    let coded = [
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
    ];
    ffmpeg(
        &[&["-f", "lavfi", "-i", large], &coded[..], &["large.mp4"]].concat(),
        dir,
    );
    let locked = dir.join("locked");
    std::fs::create_dir(&locked).unwrap();
    for file in ["out.mp4", "out.flv"] {
        std::fs::write(locked.join(file), "old").unwrap();
    }
    let locked = Locked::new(locked);
    // The superuser writes there all the same.
    let unwritable = std::fs::write(locked.0.join("probe"), "").is_err();
    let run = |input: &[&str], source: &str, options: &[&str], output: &str, broken, fallback| {
        let oracle = test_oracle::require().ffmpeg();
        let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
        command
            .args(["ffmpeg", "-y"])
            .args(input)
            .args(["-i", source, "-an"])
            .args(coded)
            .args(options)
            .arg(output)
            .current_dir(dir)
            .env("COREAV_FFMPEG", oracle)
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .env_remove("COREAV_STRICT_SAFE");
        if source == "large.mp4" {
            // A build can have a decoder that runs this FFmpeg and takes the
            // size.
            command.env("COREAV_FFMPEG", dir.join("no-ffmpeg-program"));
        }
        if broken {
            command.env("COREAV_X264", "/usr/bin/false");
        } else {
            command.env("COREAV_X264", dir.join("no-x264-program"));
        }
        if fallback {
            command.env("COREAV_FALLBACK", oracle);
        } else {
            command.env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"));
        }
        bounded::output(&mut command, None, LIMIT).unwrap()
    };
    for (input, options, extension) in [
        (&[][..], &["-g", "10"][..], "mp4"),
        (&["-re"], &[], "mp4"),
        (&[], &[], "flv"),
    ] {
        let plain = format!("out.{extension}");
        let kept = format!("locked/out.{extension}");
        for (source, output, broken) in [
            ("large.mp4", &plain, true),
            ("ten.mp4", &plain, true),
            ("ten.mp4", &kept, false),
        ] {
            if output == &kept && !unwritable {
                continue;
            }
            let refused = run(input, source, options, output, broken, false);
            assert_eq!(refused.status.code(), Some(4), "{source}: {refused:?}");
            let undecoded = String::from_utf8_lossy(&refused.stderr).contains("decoding: ");
            assert_eq!(undecoded, source == "large.mp4", "{refused:?}");
            assert!(!dir.join(&plain).exists(), "{source} {output}");
            let finished = run(input, source, options, output, broken, true);
            assert!(finished.status.success(), "{source}: {finished:?}");
            assert!(!video(dir, output).is_empty(), "{source} {output}");
            let _ = std::fs::remove_file(dir.join(&plain));
            let left = std::fs::read_dir(dir)
                .unwrap()
                .chain(std::fs::read_dir(&locked.0).unwrap())
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().ends_with(".part")
                })
                .count();
            assert_eq!(left, 0, "{source} {output}");
        }
    }
}

/// A concat list from a pipe is left unread for the fallback.
#[test]
fn a_concat_list_from_a_pipe_reaches_the_fallback_unread() {
    let fixture = Fixture::new("gop-list");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    let made = Command::new("mkfifo").arg(dir.join("list")).status();
    assert!(made.unwrap().success());
    let list = dir.join("list");
    std::thread::spawn(move || std::fs::write(list, "ffconcat version 1.0\nfile ten.mp4\n"));
    let oracle = test_oracle::require().ffmpeg();
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y", "-f", "concat", "-i", "list", "-an"])
        .args(["-c:v", "libx264", "-g", "10", "out.mp4"])
        .current_dir(dir)
        .env("COREAV_FFMPEG", oracle)
        .env("COREAV_FALLBACK", oracle)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    let result = bounded::output(&mut command, None, LIMIT).unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(keyframes(&video(dir, "out.mp4")), 6);
}

/// With `-g` an input that CoreAV cannot read is refused, so that FFmpeg can.
#[test]
fn gop_lengths_leave_inputs_that_only_ffmpeg_reads_to_the_fallback() {
    let fixture = Fixture::new("gop-unread");
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10");
    for (file, options) in [
        ("in.avi", &[][..]),
        ("in.y4m", &["-an"]),
        ("in%03d.png", &["-an"]),
    ] {
        ffmpeg(&[&["-i", "ten.mp4"], options, &[file]].concat(), dir);
        for output in ["out.mp4", "out.mkv", "out.flv"] {
            let options = ["-c:v", "libx264", "-g", "10"];
            let result = native(dir, &[], file, &options, output);
            assert_eq!(result.status.code(), Some(4), "{file}: {result:?}");
            assert!(!dir.join(output).exists(), "{file}");
        }
    }
}
