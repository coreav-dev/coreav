//! `-g` beside libx264: the coded video is the pinned FFmpeg's.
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

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, native, observed, probe};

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

/// With `-b:v` the pictures differ from FFmpeg's, as they do without `-g`,
/// but not where the GOPs start.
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
