//! Image, raw-video and YUV4MPEG output against the pinned oracle binary.

#![cfg(feature = "native-h264")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Fixture {
    dir: PathBuf,
    oracle: &'static test_oracle::Oracle,
    input: PathBuf,
}

fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn checked_output(output: Output) -> Vec<u8> {
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn fixture(name: &str) -> Option<Fixture> {
    let oracle = test_oracle::require();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ffmpeg-frames-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.mp4");
    checked(
        Command::new(oracle.ffmpeg())
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=5:duration=2",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&input),
    );
    Some(Fixture { dir, oracle, input })
}

impl Fixture {
    fn coreav(&self, args: &[&str], name: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg", "-i"])
            .arg(&self.input)
            .args(args)
            .arg(if name == "-" || name.starts_with("pipe:") {
                PathBuf::from(name)
            } else {
                self.dir.join(name)
            })
            .env("COREAV_FALLBACK", self.dir.join("must-not-run"))
            .output()
            .unwrap()
    }

    fn success(&self, args: &[&str], name: &str) -> Vec<u8> {
        let output = self.coreav(args, name);
        assert!(
            output.status.success(),
            "{args:?} {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        output.stdout
    }

    fn decode(&self, name: &str, format: &str) -> Vec<u8> {
        checked(
            Command::new(self.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(self.dir.join(name))
                .args(["-pix_fmt", format, "-f", "rawvideo", "-"]),
        )
    }

    fn fields(&self, name: &str) -> serde_json::Value {
        serde_json::from_slice(&checked(
            Command::new(self.oracle.ffprobe())
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                "stream=codec_name,width,height,pix_fmt,sample_aspect_ratio,display_aspect_ratio,color_range,chroma_location,r_frame_rate",
                    "-of",
                    "json",
                ])
                .arg(self.dir.join(name)),
        ))
        .unwrap()
    }
}

#[test]
fn raw_file_pipe_and_y4m_keep_every_decoded_sample() {
    let Some(f) = fixture("raw") else { return };
    let reference = f.decode("input.mp4", "yuv420p");
    assert_eq!(reference.len(), 64 * 48 * 3 / 2 * 10);
    f.success(&["-c:v", "rawvideo", "-pix_fmt", "yuv420p"], "out.yuv");
    assert_eq!(std::fs::read(f.dir.join("out.yuv")).unwrap(), reference);
    let colours = f.success(&["-f", "rawvideo", "-pix_fmt", "rgb24"], "-");
    assert_eq!(colours.len(), 64 * 48 * 3 * 10);
    for pipe in ["-", "pipe:", "pipe:1"] {
        assert_eq!(f.success(&["-f", "rawvideo"], pipe), reference, "{pipe}");
        let raw = f.success(&["-f", "rawvideo", "-pix_fmt", "rgb24"], pipe);
        assert!(raw == colours, "{pipe}");
    }
    f.success(&[], "out.y4m");
    assert_eq!(f.decode("out.y4m", "yuv420p"), reference);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .arg(f.dir.join("reference.y4m")),
    );
    assert_eq!(f.fields("out.y4m"), f.fields("reference.y4m"));
    f.success(&["-ss", "0.4", "-t", "0.6"], "trim.yuv");
    let frame_bytes = 64 * 48 * 3 / 2;
    assert_eq!(
        std::fs::read(f.dir.join("trim.yuv")).unwrap(),
        reference[frame_bytes * 2..frame_bytes * 5]
    );
}

#[test]
fn image_names_limits_seeking_and_update_are_codec_independent() {
    let Some(f) = fixture("images") else { return };
    for extension in ["png", "bmp"] {
        let single = format!("single.{extension}");
        f.success(&["-frames:v", "1"], &single);
        let reference = format!("reference.{extension}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .args(["-frames:v", "1"])
                .arg(f.dir.join(&reference)),
        );
        assert_eq!(f.fields(&single), f.fields(&reference));
        for pattern in ["%d", "%03d", "%07d"] {
            f.success(
                &["-frames:v", "2", "-f", "image2"],
                &format!("{pattern}.{extension}"),
            );
            let width = match pattern {
                "%03d" => 3,
                "%07d" => 7,
                _ => 0,
            };
            assert!(f.dir.join(format!("{:0width$}.{extension}", 2)).is_file());
            assert!(!f.dir.join(format!("{:0width$}.{extension}", 3)).exists());
        }
        f.success(&["-update", "1"], &format!("update.{extension}"));
        f.success(
            &["-ss", "1.8", "-vframes", "1"],
            &format!("last.{extension}"),
        );
        assert_eq!(
            f.decode(&format!("update.{extension}"), "rgb24"),
            f.decode(&format!("last.{extension}"), "rgb24")
        );
        f.success(&["-ss", "1", "-vframes", "1"], &format!("seek.{extension}"));
        f.success(
            &["-ss", "1", "-vframes", "1", "-update", "1"],
            &format!("same.{extension}"),
        );
        assert_eq!(
            f.decode(&format!("seek.{extension}"), "rgb24"),
            f.decode(&format!("same.{extension}"), "rgb24")
        );
        checked(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["--strict-safe", "ffmpeg", "-ss", "1", "-i"])
                .arg(&f.input)
                .args(["-vframes", "1"])
                .arg(f.dir.join(format!("input-seek.{extension}"))),
        );
        assert_eq!(
            f.decode(&format!("input-seek.{extension}"), "rgb24"),
            f.decode(&format!("seek.{extension}"), "rgb24")
        );
    }
}

#[test]
fn image_output_inherits_h264_container_colour_without_vui_signalling() {
    let Some(mut f) = fixture("container-colour") else {
        return;
    };
    let raw = f.decode("input.mp4", "yuv420p");
    let tagged = f.dir.join("tagged.mp4");
    checked(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/colr_craft.py"))
            .arg(&f.input)
            .arg(&tagged)
            .args(["nclx", "1", "1", "1", "1"]),
    );
    f.input = tagged;
    f.success(&["-frames:v", "1"], "tagged.png");
    let mut picture =
        coreav_frame::Picture::zeroed(64, 48, coreav_frame::PixelFormat::YUV420P).unwrap();
    let mut at = 0;
    for (plane, (width, height)) in [(64, 48), (32, 24), (32, 24)].into_iter().enumerate() {
        for y in 0..height {
            picture
                .row_mut(plane, y)
                .unwrap()
                .copy_from_slice(&raw[at..at + width]);
            at += width;
        }
    }
    let color = coreav_frame::ColorInfo {
        matrix: Some(1),
        full_range: Some(true),
        ..Default::default()
    };
    let rgb = picture
        .resize_to_rgb(
            64,
            48,
            coreav_frame::Filter::Bicubic,
            &color,
            coreav_frame::ChromaUpsampling::FfmpegCompatible,
        )
        .unwrap();
    let mut expected = Vec::new();
    rgb.write_packed(&mut expected).unwrap();
    let actual = f.decode("tagged.png", "rgb24");
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
}

#[test]
fn raw_stdout_keeps_the_closed_pipe_exit_status() {
    let Some(f) = fixture("closed-pipe") else {
        return;
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg", "-i"])
        .arg(&f.input)
        .args(["-frames:v", "1", "-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(141));
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn a_non_blocking_pipe_gets_every_frame() {
    use std::io::Read;
    let Some(f) = fixture("non-blocking") else {
        return;
    };
    for args in [
        &["-c:v", "bmp", "-f", "image2pipe"][..],
        &["-f", "rawvideo", "-pix_fmt", "rgb24"],
    ] {
        let (mut reader, writer) = std::io::pipe().unwrap();
        rustix::fs::fcntl_setfl(&writer, rustix::fs::OFlags::NONBLOCK).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
        command
            .args(["--strict-safe", "ffmpeg", "-v", "error", "-i"])
            .arg(&f.input)
            .args(args)
            .arg("-");
        let child = command
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let expected = checked(command.stdout(Stdio::piped()));
        assert!(expected.len() > 1 << 16, "{args:?}");
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        assert!(bytes == expected, "{args:?} {}", bytes.len());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn raw_stdout_reports_a_final_flush_failure() {
    let Some(f) = fixture("flush-failure") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=black:size=8x8:rate=1:duration=1",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&f.input),
    );
    let reference = f.decode("input.mp4", "yuv420p");
    assert_eq!(reference.len(), 96);
    assert!(!reference.contains(&b'\n'));
    let output = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg", "-i"])
        .arg(&f.input)
        .args(["-frames:v", "1", "-f", "rawvideo", "-"])
        .stdout(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(!output.stderr.is_empty());
}

#[test]
fn dropping_frames_matches_the_oracles_raw_samples() {
    let Some(f) = fixture("rate") else { return };
    for rate in ["1", "1/1", "0.5", "5"] {
        let name = format!("rate-{}.yuv", rate.replace('/', "-"));
        f.success(&["-r", rate], &name);
        let reference = checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .args(["-r", rate, "-f", "rawvideo", "-"]),
        );
        assert_eq!(
            std::fs::read(f.dir.join(name)).unwrap(),
            reference,
            "rate {rate}"
        );
    }
    f.success(&["-r", "1/1"], "frame%03d.bmp");
    assert!(f.dir.join("frame004.bmp").is_file());
    assert!(!f.dir.join("frame005.bmp").exists());
}

#[test]
fn unsupported_conversion_and_duplication_create_no_output() {
    let Some(f) = fixture("refusals") else { return };
    for (args, name) in [
        (vec!["-pix_fmt", "yuv444p"], "conversion.yuv"),
        (vec!["-pix_fmt", "rgb24", "-s", "32x24"], "scaled-rgb.yuv"),
        (vec!["-pix_fmt", "bgr24", "-s", "48x64"], "scaled-bgr.yuv"),
        (vec!["-pix_fmt", "rgb24"], "colours.y4m"),
        (
            vec!["-pix_fmt", "bgr24", "-c:v", "rawvideo", "-f", "image2"],
            "colours%d.raw",
        ),
        (vec!["-s", "64x48"], "sized%d.png"),
        (vec!["-r", "1000"], "duplicate%07d.png"),
        (vec!["-s", "1920x1080"], "scaled.yuv"),
        (vec!["-vf", "scale=32:24"], "filtered.png"),
        (vec!["-map", "0:v", "-map", "0:v"], "twice.yuv"),
    ] {
        let output = f.coreav(&args, name);
        assert_eq!(
            output.status.code(),
            Some(4),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        assert!(!f.dir.join(name).exists());
    }
    assert_eq!(std::fs::read_dir(&f.dir).unwrap().count(), 1);
}

#[test]
fn images_and_raw_output_never_replace_the_input() {
    let Some(f) = fixture("overwrite") else {
        return;
    };
    let before = std::fs::read(&f.input).unwrap();
    let output = f.coreav(&["-y", "-f", "rawvideo"], "input.mp4");
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(std::fs::read(&f.input).unwrap(), before);
    f.success(&["-frames:v", "1"], "out.png");
    assert_eq!(
        f.coreav(&["-n", "-frames:v", "1"], "out.png").status.code(),
        Some(0)
    );
    assert_eq!(
        f.coreav(&["-frames:v", "1"], "out.png").status.code(),
        Some(4)
    );
    f.success(&["-y", "-frames:v", "1"], "out.png");
    f.success(
        &[
            "-ss", "10", "-vframes", "1", "-c:v", "png", "-an", "-f", "rawvideo",
        ],
        "empty.png",
    );
    assert!(std::fs::read(f.dir.join("empty.png")).unwrap().is_empty());
}

#[test]
fn the_oracle_recovers_every_sample_of_the_image_encoders() {
    use coreav_frame::{Chroma, Picture, PixelFormat};
    let Some(f) = fixture("image-samples") else {
        return;
    };
    for (format, name, decoded) in [
        (PixelFormat::Rgb24, "rgb.png", "rgb24"),
        (PixelFormat::Rgba, "rgba.png", "rgba"),
        (
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 8,
            },
            "gray.png",
            "gray",
        ),
        (
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 16,
            },
            "gray16.png",
            "gray16le",
        ),
    ] {
        let mut picture = Picture::zeroed(5, 3, format).unwrap();
        for y in 0..3 {
            for (x, value) in picture.row_mut(0, y).unwrap().iter_mut().enumerate() {
                *value = (y * 73 + x * 41) as u8;
            }
        }
        let mut expected = Vec::new();
        picture.write_packed(&mut expected).unwrap();
        std::fs::write(
            f.dir.join(name),
            coreav_thumbnail::encode_png(&picture).unwrap(),
        )
        .unwrap();
        assert_eq!(f.decode(name, decoded), expected, "{format:?}");
        if format == PixelFormat::Rgb24 {
            std::fs::write(
                f.dir.join("rgb.bmp"),
                coreav_thumbnail::encode_bmp(&picture).unwrap(),
            )
            .unwrap();
            assert_eq!(f.decode("rgb.bmp", "rgb24"), expected);
        }
    }
}

#[test]
fn seeking_counts_leading_empty_edits_on_the_input_timeline() {
    let Some(mut f) = fixture("empty-edit") else {
        return;
    };
    let delayed = f.dir.join("delayed.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=4",
                "-itsoffset",
                "2",
                "-i",
            ])
            .arg(&f.input)
            .args([
                "-map",
                "1:v",
                "-map",
                "0:a",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-use_editlist",
                "1",
            ])
            .arg(&delayed),
    );
    f.input = delayed;
    f.success(&["-ss", "1", "-frames:v", "1"], "after-seek.yuv");
    let expected = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(["-ss", "1", "-frames:v", "1", "-f", "rawvideo", "-"]),
    );
    assert!(!expected.is_empty());
    assert_eq!(
        std::fs::read(f.dir.join("after-seek.yuv")).unwrap(),
        expected
    );
    // The first frame, 2 seconds in, also fills the time before it.
    f.success(&["-t", "1"], "before-video.yuv");
    let expected = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(["-t", "1", "-f", "rawvideo", "-"]),
    );
    assert_eq!(expected.len(), 5 * 64 * 48 * 3 / 2);
    assert_eq!(
        std::fs::read(f.dir.join("before-video.yuv")).unwrap(),
        expected
    );
}

#[test]
fn unavailable_decoders_refuse_before_output_and_allow_normal_fallback() {
    let Some(mut f) = fixture("unavailable") else {
        return;
    };
    let input = f.dir.join("hevc.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args([
                "-frames:v",
                "2",
                "-c:v",
                "libx265",
                "-x265-params",
                "pools=1:frame-threads=1:log-level=error",
                "-threads",
                "1",
            ])
            .arg(&input),
    );
    f.input = input;
    let strict = f.coreav(&["-frames:v", "1"], "strict.png");
    assert_eq!(
        strict.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&strict.stderr)
    );
    assert!(!f.dir.join("strict.png").exists());
    let output = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-i"])
        .arg(&f.input)
        .args(["-frames:v", "1"])
        .arg(f.dir.join("normal.png"))
        .env_remove("COREAV_STRICT_SAFE")
        .env("COREAV_FALLBACK", f.oracle.ffmpeg())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(f.dir.join("normal.png").is_file());
}

/// `plain`, an MP4 file of one track, with the matrices of its track and
/// movie headers (ISO/IEC 14496-12 6.2.2).
fn placed(plain: &[u8], track: [i32; 9], movie: [i32; 9]) -> Vec<u8> {
    let mut out = plain.to_vec();
    for (kind, matrix, at) in [(b"tkhd", track, 44), (b"mvhd", movie, 40)] {
        let header = out.windows(4).position(|w| w == kind).unwrap();
        assert_eq!(out[header + 4], 0, "version");
        for (i, value) in matrix.iter().enumerate() {
            let at = header + at + 4 * i;
            out[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
    }
    out
}

/// A matrix whose linear part is `[a, b, c, d]` 65,536ths.
fn matrix([a, b, c, d]: [i32; 4]) -> [i32; 9] {
    [a, b, 0, c, d, 0, 0, 0, 0x4000_0000]
}

const ONE: i32 = 0x1_0000;
const UPRIGHT: [i32; 4] = [ONE, 0, 0, ONE];
const TURN_90: [i32; 4] = [0, ONE, -ONE, 0];
const MIRROR: [i32; 4] = [-ONE, 0, 0, ONE];
const TRANSPOSE: [i32; 4] = [0, ONE, ONE, 0];
const TURN_30: [i32; 4] = [56_756, 32_768, -32_768, 56_756];

#[test]
fn frames_are_turned_and_mirrored_as_the_pinned_ffmpeg_does() {
    let Some(mut f) = fixture("orientations") else {
        return;
    };
    let plain = std::fs::read(&f.input).unwrap();
    let stored = f.decode("input.mp4", "yuv420p");
    let half = |[a, b, c, d]: [i32; 4]| [a / 2, b / 2, c / 2, d / 2];
    let mut seen = Vec::new();
    for (name, track, movie) in [
        ("upright", UPRIGHT, UPRIGHT),
        ("90", TURN_90, UPRIGHT),
        ("180", [-ONE, 0, 0, -ONE], UPRIGHT),
        ("270", [0, -ONE, ONE, 0], UPRIGHT),
        ("mirror", MIRROR, UPRIGHT),
        ("flip", [ONE, 0, 0, -ONE], UPRIGHT),
        ("transpose", TRANSPOSE, UPRIGHT),
        ("antitranspose", [0, -ONE, -ONE, 0], UPRIGHT),
        ("scaled-90", half(TURN_90), UPRIGHT),
        ("movie-90", UPRIGHT, TURN_90),
        ("movie-mirror", UPRIGHT, MIRROR),
        ("both", TURN_90, MIRROR),
        ("back", TURN_90, [0, -ONE, ONE, 0]),
    ] {
        f.input = f.dir.join(format!("{name}.mp4"));
        std::fs::write(&f.input, placed(&plain, matrix(track), matrix(movie))).unwrap();
        let mut inputs = vec![f.input.clone()];
        if movie == UPRIGHT && name != "scaled-90" {
            inputs.push(f.dir.join(format!("{name}-matroska.mkv")));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-i"])
                    .arg(&f.input)
                    .args(["-c", "copy"])
                    .arg(&inputs[1]),
            );
        }
        for input in inputs {
            f.input = input;
            let label = f.input.file_name().unwrap().to_str().unwrap().to_owned();
            let reference = f.decode(&label, "yuv420p");
            assert_eq!(reference.len(), stored.len());
            assert!(
                f.success(&["-f", "rawvideo"], "-") == reference,
                "{label}: raw"
            );
            let y4m = format!("{label}.y4m");
            f.success(&[], &y4m);
            assert!(f.decode(&y4m, "yuv420p") == reference, "{label}: Y4M");
            let expected = format!("{label}-reference.y4m");
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-i"])
                    .arg(&f.input)
                    .arg(f.dir.join(&expected)),
            );
            let read = |name| std::fs::read(f.dir.join(name)).unwrap();
            if name != "upright" {
                assert!(read(&y4m) == read(&expected), "{label}: whole Y4M");
            }
            check_raw_colours(&f, &[], 10);
            let bmp = format!("{label}-%d.bmp");
            f.success(&["-frames:v", "1"], &bmp.replace("%d", "1"));
            let theirs = checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-i"])
                    .arg(&f.input)
                    .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]),
            );
            let ours = f.decode(&bmp.replace("%d", "1"), "rgb24");
            assert!(furthest(&ours, &theirs) <= COLOUR_ROUNDING, "{label}: BMP");
            let kept = checked(
                Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["--strict-safe", "ffmpeg", "-noautorotate", "-i"])
                    .arg(&f.input)
                    .args(["-f", "rawvideo", "-"]),
            );
            assert!(kept == stored, "{label}: -noautorotate");
            if input_is_track_alone(&label) && !seen.contains(&reference) {
                seen.push(reference);
            }
        }
    }
    assert_eq!(seen.len(), 8, "each orientation gives other samples");

    // Raw video isn't scaled, so the stored size gives the stored pictures.
    f.input = f.dir.join("movie-90.mp4");
    let turned = f.decode("movie-90.mp4", "yuv420p");
    let sized = |size| f.success(&["-s", size, "-f", "rawvideo"], "-");
    assert!(sized("64x48") == stored);
    assert!(sized("48x64") == turned);
    // The track's own turn gives a size too.
    f.input = f.dir.join("back.mp4");
    let sized = |size| f.success(&["-s", size, "-f", "rawvideo"], "-");
    assert!(sized("64x48") == stored);
    assert!(sized("48x64") == f.decode("90.mp4", "yuv420p"));
    let colours = ["-s", "48x64", "-f", "rawvideo", "-pix_fmt", "rgb24"];
    check_left_to_ffmpeg(&f, &colours);

    // The roll of an equirectangular projection turns the viewer.
    let mirrored = std::fs::read(f.dir.join("transpose-matroska.mkv")).unwrap();
    let yaw = [&[0x76, 0x73, 0x88][..], &180_f64.to_be_bytes()].concat();
    let at = (0..mirrored.len() - yaw.len())
        .find(|at| mirrored[*at..].starts_with(&yaw))
        .unwrap();
    let mut sphere = mirrored;
    // ProjectionType 1, then a Void element in the rest of the yaw's place.
    sphere[at..at + yaw.len()].copy_from_slice(&[0x76, 0x71, 0x81, 1, 0xEC, 0x85, 0, 0, 0, 0, 0]);
    f.input = f.dir.join("sphere.mkv");
    std::fs::write(&f.input, sphere).unwrap();
    assert!(f.decode("sphere.mkv", "yuv420p") == stored);
    assert!(f.success(&["-f", "rawvideo"], "-") == stored, "a sphere");

    let wide = f.dir.join("wide.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(f.dir.join("input.mp4"))
            .args(["-vf", "setsar=4/3", "-c:v", "libx264"])
            .arg(&wide),
    );
    let wide = placed(
        &std::fs::read(wide).unwrap(),
        matrix(TURN_90),
        matrix(UPRIGHT),
    );
    f.input = f.dir.join("wide-90.mp4");
    std::fs::write(&f.input, wide).unwrap();
    f.success(&[], "wide.y4m");
    let shape = &f.fields("wide.y4m")["streams"][0]["sample_aspect_ratio"];
    assert_eq!(shape, "3:4");
}

/// The bits of a parameter set, read from the front.
struct SetBits<'a> {
    unit: &'a [u8],
    at: usize,
}

impl SetBits<'_> {
    fn bit(&mut self) -> u8 {
        let bit = self.unit[self.at / 8] >> (7 - self.at % 8) & 1;
        self.at += 1;
        bit
    }

    /// An Exp-Golomb number (ITU-T H.264 9.1).
    fn number(&mut self) -> u32 {
        let mut zeros = 0;
        while self.bit() == 0 {
            zeros += 1;
        }
        (0..zeros).fold(1, |value, _| value << 1 | u32::from(self.bit())) - 1
    }
}

/// `raw`, an H.264 byte stream of x264's High profile, with sequence parameter
/// sets that end before their video usability information (7.3.2.1.1).
fn without_vui(raw: &[u8]) -> Vec<u8> {
    let starts: Vec<usize> = (3..raw.len())
        .filter(|at| raw[at - 3..*at] == [0, 0, 1])
        .collect();
    let mut out = Vec::new();
    for (i, start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(raw.len(), |next| next - 3);
        let unit = &raw[*start..end];
        out.extend([0, 0, 0, 1]);
        if unit[0] & 0x1F != 7 {
            out.extend(unit);
            continue;
        }
        let mut bits = SetBits { unit, at: 32 };
        let format = [(); 4].map(|()| bits.number());
        assert_eq!(format, [0, 1, 0, 0], "set 0 of 8-bit 4:2:0");
        assert_eq!([bits.bit(), bits.bit()], [0, 0], "no scaling lists");
        bits.number();
        let order = bits.number();
        assert_ne!(order, 1);
        if order == 0 {
            bits.number();
        }
        bits.number();
        bits.bit();
        bits.number();
        bits.number();
        assert_eq!([(); 4].map(|()| bits.bit()), [1, 1, 0, 1], "no crop, a VUI");
        let kept = bits.at - 1;
        bits.at = 0;
        let mut kept: Vec<u8> = (0..kept).map(|_| bits.bit()).chain([0, 1]).collect();
        kept.resize(kept.len().next_multiple_of(8), 0);
        let bytes = kept.chunks(8);
        out.extend(bytes.map(|byte| byte.iter().fold(0, |value, bit| value << 1 | bit)));
    }
    out
}

/// The whole YUV4MPEG2 file is FFmpeg's, its header included, when pictures
/// are turned: FFmpeg's filters keep the chroma place and range that the
/// decoder states.
#[test]
fn turned_yuv4mpeg_files_are_those_of_the_pinned_ffmpeg() {
    let Some(mut f) = fixture("turned-y4m") else {
        return;
    };
    let encode = |filter: &str, name: &str, format: &str| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=64x48:rate=5:duration=1")
                .args([
                    "-vf", filter, "-c:v", "libx264", "-threads", "1", "-bf", "0",
                ])
                .args(["-profile:v", "high", "-f", format])
                .arg(f.dir.join(name)),
        );
        std::fs::read(f.dir.join(name)).unwrap()
    };
    let mut files = Vec::new();
    for (name, filter) in [
        ("unstated", "format=yuv420p"),
        ("left", "format=yuv420p,setparams=chroma_location=left"),
        ("center", "format=yuv420p,setparams=chroma_location=center"),
        ("wide", "format=yuv420p,setsar=4/3"),
        ("full", "scale=out_range=pc,format=yuv420p"),
    ] {
        files.push((name, encode(filter, &format!("{name}-plain.mp4"), "mp4")));
    }
    let raw = encode("format=yuv420p", "raw.h264", "h264");
    std::fs::write(f.dir.join("bare.h264"), without_vui(&raw)).unwrap();
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-r", "5", "-i"])
            .arg(f.dir.join("bare.h264"))
            .args(["-c", "copy"])
            .arg(f.dir.join("bare-plain.mp4")),
    );
    for (source, kind) in [
        ("bare", "mp4"),
        ("bare", "mkv"),
        ("bare", "ts"),
        ("unstated", "mp4"),
        ("unstated", "mkv"),
        ("unstated", "ts"),
    ] {
        let name = format!("{source}-listed.{kind}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(f.dir.join(format!("{source}-plain.mp4")))
                .args(["-c", "copy"])
                .arg(f.dir.join(&name)),
        );
        if (source, kind) == ("unstated", "mkv") {
            // Void in place of ChromaSitingHorz and ChromaSitingVert, which
            // other writers leave out.
            let mut file = std::fs::read(f.dir.join(&name)).unwrap();
            for siting in [[0x55, 0xB7, 0x81, 1], [0x55, 0xB8, 0x81, 2]] {
                let at = file.windows(4).position(|w| w == siting).unwrap();
                file[at..at + 4].copy_from_slice(&[0xEC, 0x82, 0, 0]);
            }
            std::fs::write(f.dir.join(&name), file).unwrap();
        }
        let entries = "stream=chroma_location,sample_aspect_ratio";
        let listed = |program: &mut Command| {
            checked(
                program
                    .args(["-v", "error", "-show_entries", entries, "-of", "json"])
                    .arg(f.dir.join(&name))
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            )
        };
        let ours = listed(Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffprobe"));
        assert!(
            ours == listed(&mut Command::new(f.oracle.ffprobe())),
            "{name}: {}",
            String::from_utf8_lossy(&ours)
        );
    }
    files.push(("bare", std::fs::read(f.dir.join("bare-plain.mp4")).unwrap()));
    for (name, plain) in files {
        for (turn, track, movie) in [
            ("90", TURN_90, UPRIGHT),
            ("mirror", MIRROR, UPRIGHT),
            ("transpose", TRANSPOSE, UPRIGHT),
            ("movie-90", UPRIGHT, TURN_90),
            ("back", TURN_90, [0, -ONE, ONE, 0]),
            ("doubled", TURN_90.map(|v| 2 * v), TURN_90),
        ] {
            let label = format!("{name}-{turn}");
            f.input = f.dir.join(format!("{label}.mp4"));
            std::fs::write(&f.input, placed(&plain, matrix(track), matrix(movie))).unwrap();
            let theirs = f.dir.join(format!("{label}-reference.y4m"));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-i"])
                    .arg(&f.input)
                    .arg(&theirs),
            );
            let ours = format!("{label}.y4m");
            f.success(&[], &ours);
            let ours = std::fs::read(f.dir.join(ours)).unwrap();
            assert!(ours == std::fs::read(theirs).unwrap(), "{label}");
        }
    }
}

/// FFmpeg multiplies by a movie matrix of zeros, and shows such pictures as
/// stored.
#[test]
fn a_movie_matrix_of_zeros_shows_the_stored_frames() {
    let Some(mut f) = fixture("zero-movie") else {
        return;
    };
    let plain = std::fs::read(&f.input).unwrap();
    let stored = f.decode("input.mp4", "yuv420p");
    for (name, track) in [("90", TURN_90), ("mirror", MIRROR), ("30", TURN_30)] {
        f.input = f.dir.join(format!("{name}.mp4"));
        std::fs::write(&f.input, placed(&plain, matrix(track), [0; 9])).unwrap();
        assert!(f.decode(&format!("{name}.mp4"), "yuv420p") == stored);
        assert!(f.success(&["-f", "rawvideo"], "-") == stored, "{name}");
        let y4m = format!("{name}.y4m");
        f.success(&[], &y4m);
        assert!(f.decode(&y4m, "yuv420p") == stored, "{name}: Y4M");
        check_raw_colours(&f, &[], 10);
    }
}

#[test]
fn a_size_for_a_turned_track_at_another_angle_is_left_to_the_fallback() {
    let Some(mut f) = fixture("odd-size") else {
        return;
    };
    let odd = std::fs::read(&f.input).unwrap();
    let odd = placed(&odd, matrix(TURN_90), matrix(TURN_30));
    f.input = f.dir.join("odd.mp4");
    std::fs::write(&f.input, odd).unwrap();
    check_left_to_ffmpeg(&f, &["-s", "64x48", "-f", "rawvideo"]);
}

/// FFmpeg takes a roll of 89.6 degrees for a quarter turn and scales the turned
/// pictures. CoreAV doesn't scale raw video: the stored size gives the stored
/// pictures, as for a file that states no turn.
#[test]
fn a_size_leaves_a_roll_near_a_quarter_turn_as_stored() {
    let Some(mut f) = fixture("near-quarter") else {
        return;
    };
    let stored = f.decode("input.mp4", "yuv420p");
    let near = f.dir.join("near.mkv");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-display_rotation", "89.6", "-i"])
            .arg(&f.input)
            .args(["-c", "copy"])
            .arg(&near),
    );
    f.input = near;
    assert!(f.success(&["-s", "64x48", "-f", "rawvideo"], "-") == stored);
}

/// FFmpeg gives 4:4:4 for 4:2:2 pictures on their side. CoreAV leaves a
/// quarter turn that the track states to it and applies nothing else.
#[cfg(feature = "libvpx")]
#[test]
fn raw_video_of_4_2_2_on_its_side_follows_the_track_alone() {
    let Some(mut f) = fixture("orientation-422") else {
        return;
    };
    let plain = f.dir.join("422.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=5:duration=1")
            .args(["-c:v", "libvpx-vp9", "-pix_fmt", "yuv422p"])
            .arg(&plain),
    );
    let plain = std::fs::read(plain).unwrap();
    let stored = f.decode("422.mp4", "yuv422p");
    let half = [-ONE, 0, 0, -ONE];
    let upside_down = placed(&plain, matrix(half), matrix(UPRIGHT));
    std::fs::write(f.dir.join("180.mp4"), upside_down).unwrap();
    let upside_down = f.decode("180.mp4", "yuv422p");
    for (name, track, movie, expected) in [
        ("transpose", TRANSPOSE, UPRIGHT, &stored),
        ("movie-90", UPRIGHT, TURN_90, &stored),
        ("half", half, TURN_90, &upside_down),
    ] {
        f.input = f.dir.join(format!("{name}.mp4"));
        std::fs::write(&f.input, placed(&plain, matrix(track), matrix(movie))).unwrap();
        assert!(f.success(&["-f", "rawvideo"], "-") == *expected, "{name}");
        let y4m = format!("{name}.y4m");
        if name == "half" {
            assert_eq!(f.coreav(&[], &y4m).status.code(), Some(4), "{name}: Y4M");
        } else {
            f.success(&[], &y4m);
            assert!(f.decode(&y4m, "yuv422p") == *expected, "{name}: Y4M");
            assert_eq!(f.fields(&y4m)["streams"][0]["width"], 64, "{name}");
        }
        let colours = ["-s", "48x64", "-f", "rawvideo", "-pix_fmt", "rgb24"];
        check_left_to_ffmpeg(&f, &colours);
    }
    f.input = f.dir.join("odd.mp4");
    std::fs::write(&f.input, placed(&plain, matrix(TURN_90), matrix(TURN_30))).unwrap();
    check_left_to_ffmpeg(&f, &["-f", "rawvideo"]);
    f.input = f.dir.join("90.mp4");
    std::fs::write(&f.input, placed(&plain, matrix(TURN_90), matrix(UPRIGHT))).unwrap();
    check_left_to_ffmpeg(&f, &["-f", "rawvideo"]);
    let copy = f.dir.join("90-matroska.mkv");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(["-c", "copy"])
            .arg(&copy),
    );
    for input in [copy, f.dir.join("transpose.mp4"), f.dir.join("90.mp4")] {
        f.input = input;
        if f.input.extension().unwrap() == "mkv" {
            check_left_to_ffmpeg(&f, &["-f", "rawvideo"]);
        }
        check_raw_colours(&f, &[], 5);
    }
}

/// FFmpeg turns 4:2:2 pictures on their side as 4:4:4 and encodes that.
#[cfg(feature = "libvpx")]
#[test]
fn encodes_of_4_2_2_on_its_side_are_those_of_the_pinned_ffmpeg() {
    let Some(f) = fixture("encode-422") else {
        return;
    };
    let plain = f.dir.join("422.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=5:duration=1")
            .args(["-c:v", "libvpx-vp9", "-pix_fmt", "yuv422p"])
            .arg(&plain),
    );
    let plain = std::fs::read(plain).unwrap();
    for (name, track, movie) in [
        ("90", TURN_90, UPRIGHT),
        ("movie-90", UPRIGHT, TURN_90),
        ("movie-transpose", UPRIGHT, TRANSPOSE),
        ("movie-half", UPRIGHT, [-ONE, 0, 0, -ONE]),
    ] {
        let input = f.dir.join(format!("{name}.mp4"));
        std::fs::write(&input, placed(&plain, matrix(track), matrix(movie))).unwrap();
        let encode = |program: &mut Command, output: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&input)
                    .args(["-c:v", "libx264", "-crf", "1"])
                    .arg(f.dir.join(output))
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_X264", f.dir.join("no-x264-program"))
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            )
        };
        encode(
            Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"),
            "ours.mp4",
        );
        encode(&mut Command::new(f.oracle.ffmpeg()), "theirs.mp4");
        assert_eq!(f.fields("ours.mp4"), f.fields("theirs.mp4"), "{name}");
        let [ours, theirs] = ["ours.mp4", "theirs.mp4"].map(|n| f.decode(n, "yuv444p"));
        assert!(furthest(&ours, &theirs) <= 8, "{name}");
    }
}

/// Copies `input` with an H.264 display orientation message, which FFmpeg
/// writes into the first keyframe.
fn with_message(f: &Fixture, input: &Path, message: &str, name: &str) -> PathBuf {
    let path = f.dir.join(name);
    let filter = format!("h264_metadata=display_orientation=insert:{message}");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-i"])
            .arg(input)
            .args(["-c", "copy", "-bsf:v", &filter])
            .arg(&path),
    );
    path
}

#[test]
fn frames_follow_an_orientation_message_as_in_the_pinned_ffmpeg() {
    let Some(mut f) = fixture("orientation-messages") else {
        return;
    };
    let plain = f.input.clone();
    let stored = f.decode("input.mp4", "yuv420p");
    let mut seen = Vec::new();
    for rotation in [0, 90, 180, 270] {
        for flip in ["0", "horizontal", "vertical", "horizontal+vertical"] {
            for container in ["mp4", "mkv"] {
                let label = format!("{rotation}-{flip}.{container}");
                let message = format!("rotate={rotation}:flip={flip}");
                f.input = with_message(&f, &plain, &message, &label);
                let reference = f.decode(&label, "yuv420p");
                assert!(
                    f.success(&["-f", "rawvideo"], "-") == reference,
                    "{label}: raw"
                );
                let kept = checked(
                    Command::new(env!("CARGO_BIN_EXE_coreav"))
                        .args(["--strict-safe", "ffmpeg", "-noautorotate", "-i"])
                        .arg(&f.input)
                        .args(["-f", "rawvideo", "-"]),
                );
                assert!(kept == stored, "{label}: -noautorotate");
                if !seen.contains(&reference) {
                    if reference == stored {
                        check_left_to_ffmpeg(&f, &["-f", "rawvideo", "-pix_fmt", "rgb24"]);
                    } else {
                        check_raw_colours(&f, &[], 10);
                    }
                    let y4m = format!("{label}.y4m");
                    f.success(&[], &y4m);
                    assert!(f.decode(&y4m, "yuv420p") == reference, "{label}: Y4M");
                    if reference != stored {
                        let theirs = f.dir.join("reference.y4m");
                        checked(
                            Command::new(f.oracle.ffmpeg())
                                .args(["-v", "error", "-y", "-i"])
                                .arg(&f.input)
                                .arg(&theirs),
                        );
                        let ours = std::fs::read(f.dir.join(&y4m)).unwrap();
                        assert!(ours == std::fs::read(theirs).unwrap(), "{label}: header");
                    }
                    let image = f.dir.join(format!("{label}.png"));
                    checked(
                        Command::new(env!("CARGO_BIN_EXE_coreav"))
                            .arg("thumbnail")
                            .arg(&f.input)
                            .arg("-o")
                            .arg(&image),
                    );
                    let image = image.file_name().unwrap().to_str().unwrap();
                    let first = format!("{label}-first.png");
                    f.success(&["-frames:v", "1"], &first);
                    assert!(
                        f.decode(image, "rgb24") == f.decode(&first, "rgb24"),
                        "{label}: thumbnail"
                    );
                    seen.push(reference);
                }
            }
        }
    }
    assert_eq!(seen.len(), 8, "each orientation gives other samples");
}

#[test]
fn an_orientation_message_counts_from_the_picture_that_decoding_starts_at() {
    let Some(mut f) = fixture("orientation-seeks") else {
        return;
    };
    let clip = |name: &str, options: &[&str]| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&f.input)
                .args(["-c:v", "libx264", "-g", "4", "-bf", "2"])
                .args(["-sc_threshold", "0", "-pix_fmt", "yuv420p"])
                .args(options)
                .arg(f.dir.join(name)),
        );
        f.dir.join(name)
    };
    let groups = clip("groups.mp4", &[]);
    let one = clip("one.mp4", &["-g", "10"]);
    let open = "keyint=4:min-keyint=4:bframes=3:b-adapt=0:open-gop=1:scenecut=0";
    let open = clip("open.mp4", &["-t", "1.8", "-x264-params", open]);
    let raw = ["-f", "rawvideo", "-"];
    let same = |input: &Path, before: &[&str], after: &[&str]| {
        let run = |program: &mut Command| {
            checked(
                program
                    .args(before)
                    .arg("-i")
                    .arg(input)
                    .args(after)
                    .args(raw),
            )
        };
        let reference = run(Command::new(f.oracle.ffmpeg()).args(["-v", "error"]));
        let native = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg"])
            .env("COREAV_FALLBACK", f.dir.join("must-not-run")));
        assert!(
            native == reference,
            "{} {before:?} {after:?}",
            input.display()
        );
        native
    };
    let first = with_message(&f, &groups, "rotate=180", "first.mp4");
    let plain = same(&groups, &["-ss", "1.2"], &[]);
    // The message is in the first group of pictures alone.
    assert!(same(&first, &["-ss", "1.2"], &[]) == plain);
    assert!(same(&first, &[], &["-ss", "1.2"]) != plain);
    // Pictures before the keyframe that FFmpeg starts at can't be decoded, so
    // the ones without a message don't count.
    let open = [
        with_message(&f, &open, "rotate=180", "open-message.mp4"),
        with_message(&f, &open, "rotate=180", "open-message.mkv"),
    ];
    for input in &open {
        for time in ["0.8", "1.0", "1.2", "1.4"] {
            same(input, &["-ss", time], &[]);
        }
    }
    // Two video tracks leave it uncertain where FFmpeg starts.
    let two = f.dir.join("two.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-i"])
            .arg(&first)
            .args(["-map", "0:v", "-map", "0:v", "-c", "copy"])
            .arg(&two),
    );
    same(&two, &["-ss", "1.2"], &["-map", "0:0"]);
    let whole = with_message(&f, &one, "rotate=180", "whole.mp4");
    // The message is in the keyframe alone, and the frame shown is a later one.
    f.input = whole.clone();
    checked(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["thumbnail", "--exact", "--at", "1"])
            .arg(&f.input)
            .arg("-o")
            .arg(f.dir.join("exact.png"))
            .env("COREAV_FFMPEG", f.oracle.ffmpeg()),
    );
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-ss", "1", "-i"])
            .arg(&f.input)
            .args(["-frames:v", "1"])
            .arg(f.dir.join("exact-reference.png")),
    );
    let [exact, reference] =
        ["exact.png", "exact-reference.png"].map(|name| f.decode(name, "rgb24"));
    assert!(near(&exact, &reference), "a message before the frame shown");
    let turned = same(&whole, &["-ss", "1.2"], &[]);
    assert!(turned != same(&one, &["-ss", "1.2"], &[]));
    // An edit list hides the keyframe, and with it the message.
    let cut = f.dir.join("cut.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-ss", "0.4", "-i"])
            .arg(&whole)
            .args(["-c", "copy"])
            .arg(&cut),
    );
    same(&cut, &[], &[]);
    f.input = cut;
    f.success(&["-frames:v", "1"], "cut.png");
    checked(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .arg("thumbnail")
            .arg(&f.input)
            .arg("-o")
            .arg(f.dir.join("cut-thumbnail.png")),
    );
    let [thumbnail, shown] = ["cut-thumbnail.png", "cut.png"].map(|name| f.decode(name, "rgb24"));
    assert!(thumbnail == shown, "a hidden keyframe's message");

    // FFmpeg counts the time again from the second picture, which has no
    // message, and writes a frame more.
    f.input = whole;
    let rgb = ["-f", "rawvideo", "-pix_fmt", "rgb24", "-"];
    let short = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg", "-t", "0.6", "-i"])
        .arg(&f.input)
        .args(rgb)
        .output()
        .unwrap();
    assert_eq!(short.status.code(), Some(4));
    let kept = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args([
            "--strict-safe",
            "ffmpeg",
            "-noautorotate",
            "-t",
            "0.6",
            "-i",
        ])
        .arg(&f.input)
        .args(rgb)
        .output()
        .unwrap();
    assert_eq!(checked_output(kept).len(), 3 * 64 * 48 * 3);

    // A later message that asks for another turn, of the same size.
    let list = f.dir.join("list.txt");
    with_message(&f, &one, "rotate=0:flip=vertical", "flipped.mp4");
    std::fs::write(&list, "file 'whole.mp4'\nfile 'flipped.mp4'\n").unwrap();
    let changes = f.dir.join("changes.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-f", "concat", "-i"])
            .arg(&list)
            .args(["-c", "copy"])
            .arg(&changes),
    );
    let early = same(&changes, &[], &["-frames:v", "10"]);
    let stored = checked(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg", "-noautorotate", "-i"])
            .arg(&changes)
            .args(raw),
    );
    f.input = changes;
    let unsettled = f.success(&["-f", "rawvideo"], "-");
    assert!(unsettled == stored && !unsettled.starts_with(&early));
    check_left_to_ffmpeg(&f, &["-f", "rawvideo", "-pix_fmt", "rgb24"]);
}

/// Writes H.265 whose keyframes ask for a quarter turn. FFmpeg can't add the
/// message, so this puts it before each of their slices.
fn h265_with_message(f: &Fixture, format: &str) -> PathBuf {
    let stream = f.dir.join(format!("{format}.265"));
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-i"])
            .arg(&f.input)
            .args(["-c:v", "libx265", "-g", "5", "-pix_fmt", format])
            .args(["-x265-params", "log-level=0:bframes=0:repeat-headers=1"])
            .arg(&stream),
    );
    let plain = std::fs::read(&stream).unwrap();
    // A prefix SEI unit: message 47, no mirrors, 0x4000 of 65,536, to persist.
    const MESSAGE: [u8; 11] = [0, 0, 1, 0x4E, 1, 47, 3, 0x08, 0, 0x18, 0x80];
    let mut turned = Vec::new();
    for (at, byte) in plain.iter().enumerate() {
        // The first slice of an IDR picture, units 19 and 20.
        if plain[at..].starts_with(&[0, 0, 1])
            && matches!(plain.get(at + 3).map(|header| header >> 1), Some(19 | 20))
        {
            turned.extend(MESSAGE);
        }
        turned.push(*byte);
    }
    assert!(turned.len() > plain.len());
    std::fs::write(&stream, turned).unwrap();
    let file = f.dir.join(format!("h265-{format}.mp4"));
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-r", "5", "-i"])
            .arg(&stream)
            .args(["-c", "copy", "-bsf:v"])
            .arg("setts=dts=N:pts=N:duration=1:time_base=1/5")
            .arg(&file),
    );
    file
}

/// FFmpeg as the decoder turns the pictures itself, and CoreAV's decoders
/// don't.
#[test]
fn a_message_turns_pictures_once_whichever_decoder_runs() {
    let Some(mut f) = fixture("turned-once") else {
        return;
    };
    let source = f.input.clone();
    let native = (true, "yuv420p");
    let mut files = vec![(native, with_message(&f, &source, "rotate=90", "h264.mp4"))];
    if cfg!(feature = "ffmpeg-fallback") {
        for format in ["yuv422p", "yuv444p", "yuv420p10le"] {
            let name = format!("h264-{format}.mp4");
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&source)
                    .args(["-c:v", "libx264", "-pix_fmt", format, "-bsf:v"])
                    .arg("h264_metadata=display_orientation=insert:rotate=90")
                    .arg(f.dir.join(&name)),
            );
            files.push(((false, format), f.dir.join(name)));
        }
        files.push(((false, "yuv444p"), h265_with_message(&f, "yuv444p")));
    }
    if cfg!(any(feature = "native-hevc", feature = "ffmpeg-fallback")) {
        let own = cfg!(feature = "native-hevc");
        files.push(((own, "yuv420p"), h265_with_message(&f, "yuv420p")));
    }
    for ((native, format), input) in files {
        let label = input.display().to_string();
        f.input = input;
        // Strict-safe mode leaves out FFmpeg as the decoder.
        let strict = f.coreav(&["-f", "rawvideo"], "-").status.code();
        assert_eq!(strict, Some(if native { 0 } else { 4 }), "{label}");
        let run = |arguments: &[&str], output: &str| {
            checked(
                Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["ffmpeg", "-v", "error", "-y", "-i"])
                    .arg(&f.input)
                    .args(arguments)
                    .arg(f.dir.join(output))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_X264", f.dir.join("no-x264-program"))
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            );
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&f.input)
                    .args(arguments)
                    .arg(f.dir.join(format!("reference-{output}"))),
            );
        };
        run(&["-f", "rawvideo"], "out.yuv");
        let [ours, theirs] =
            ["out.yuv", "reference-out.yuv"].map(|name| std::fs::read(f.dir.join(name)).unwrap());
        assert!(ours == theirs, "{label}: raw");
        let first = f.dir.join("reference.png");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&f.input)
                .args(["-frames:v", "1"])
                .arg(&first),
        );
        let mut images = vec!["thumbnail.png", "exact.png"];
        if format != "yuv420p10le" {
            run(&["-frames:v", "1"], "out.png");
            images.push("out.png");
        }
        run(&["-c:v", "libx264", "-crf", "1"], "out.mp4");
        for (name, exact) in [("thumbnail.png", None), ("exact.png", Some("--exact"))] {
            checked(
                Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["thumbnail", "--force"])
                    .args(exact)
                    .arg(&f.input)
                    .arg("-o")
                    .arg(f.dir.join(name))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg()),
            );
        }
        let size = |name: &str| {
            let fields = f.fields(name);
            let stream = &fields["streams"][0];
            (stream["width"].as_u64(), stream["height"].as_u64())
        };
        for name in ["out.mp4", "reference-out.mp4", "reference.png"] {
            assert_eq!(size(name), (Some(48), Some(64)), "{label}: {name}");
        }
        let [ours, theirs] = ["out.mp4", "reference-out.mp4"].map(|name| f.decode(name, format));
        assert!(near(&ours, &theirs), "{label}: encode");
        let first = f.decode("reference.png", "rgb24");
        for name in images {
            assert_eq!(size(name), (Some(48), Some(64)), "{label}: {name}");
            assert!(near(&f.decode(name, "rgb24"), &first), "{label}: {name}");
        }
    }
}

/// The HEVC decoder follows the message of a keyframe that an edit list hides.
#[test]
#[cfg(any(feature = "native-hevc", feature = "ffmpeg-fallback"))]
fn a_hidden_h265_message_turns_the_thumbnail_whichever_decoder_runs() {
    let Some(f) = fixture("turned-hidden") else {
        return;
    };
    let whole = h265_with_message(&f, "yuv420p");
    let cut = f.dir.join("cut.mp4");
    let reference = f.dir.join("reference.png");
    for (seek, input, options, output) in [
        (&["-ss", "0.4"][..], &whole, ["-c", "copy"], &cut),
        (&[], &cut, ["-frames:v", "1"], &reference),
    ] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(seek)
                .arg("-i")
                .arg(input)
                .args(options)
                .arg(output),
        );
    }
    let hidden = checked(
        Command::new(f.oracle.ffprobe())
            .args(["-v", "error", "-show_entries", "packet=flags"])
            .args(["-of", "csv=p=0", "-read_intervals", "%+#1"])
            .arg(&cut),
    );
    assert!(hidden.starts_with(b"KD"), "the cut hides the keyframe");
    checked(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["thumbnail", "--force"])
            .arg(&cut)
            .arg("-o")
            .arg(f.dir.join("thumbnail.png"))
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FFMPEG", f.oracle.ffmpeg()),
    );
    let ours = f.fields("thumbnail.png");
    assert_eq!(ours["streams"][0]["width"], 48);
    assert_eq!(ours["streams"][0]["height"], 64);
    let [ours, theirs] = ["thumbnail.png", "reference.png"].map(|name| f.decode(name, "rgb24"));
    assert!(near(&ours, &theirs));
}

/// No decoder follows the container, so its turn is CoreAV's to make.
#[test]
fn a_matrix_turns_an_encode_once_whichever_decoder_runs() {
    let Some(f) = fixture("turned-matrix") else {
        return;
    };
    let mut formats = vec!["yuv420p"];
    if cfg!(feature = "ffmpeg-fallback") {
        formats.push("yuv444p");
    }
    for format in formats {
        let [plain, input] = ["plain", "turned"].map(|n| f.dir.join(format!("{n}-{format}.mp4")));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&f.input)
                .args(["-c:v", "libx264", "-pix_fmt", format])
                .arg(&plain),
        );
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
                .arg(&plain)
                .args(["-c", "copy"])
                .arg(&input),
        );
        let encode = |program: &mut Command, name: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&input)
                    .args(["-c:v", "libx264", "-crf", "1"])
                    .arg(f.dir.join(name))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_X264", f.dir.join("no-x264-program"))
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            )
        };
        encode(
            Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"),
            "ours.mp4",
        );
        encode(&mut Command::new(f.oracle.ffmpeg()), "theirs.mp4");
        let ours = f.fields("ours.mp4");
        assert_eq!(ours, f.fields("theirs.mp4"), "{format}");
        assert_eq!(ours["streams"][0]["width"], 48, "{format}");
        let [ours, theirs] = ["ours.mp4", "theirs.mp4"].map(|name| f.decode(name, format));
        assert!(near(&ours, &theirs), "{format}");
    }
}

#[test]
fn a_message_swaps_the_pixel_shape_whichever_decoder_runs() {
    let Some(mut f) = fixture("turned-shape") else {
        return;
    };
    let source = f.input.clone();
    let mut formats = vec!["yuv420p"];
    if cfg!(feature = "ffmpeg-fallback") {
        formats.push("yuv444p");
    }
    let sizes = formats.into_iter().map(|format| {
        f.input = f.dir.join(format!("{format}.mp4"));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&source)
                .args(["-vf", "setsar=4/3", "-c:v", "libx264", "-pix_fmt", format])
                .args([
                    "-bsf:v",
                    "h264_metadata=display_orientation=insert:rotate=90",
                ])
                .arg(&f.input),
        );
        let encode = |program: &mut Command, name: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&f.input)
                    .args(["-c:v", "libx264"])
                    .arg(f.dir.join(name))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_X264", f.dir.join("no-x264-program"))
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            )
        };
        encode(
            Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"),
            "ours.mp4",
        );
        encode(&mut Command::new(f.oracle.ffmpeg()), "theirs.mp4");
        let ours = f.fields("ours.mp4");
        assert_eq!(ours, f.fields("theirs.mp4"), "{format}");
        assert_eq!(ours["streams"][0]["sample_aspect_ratio"], "3:4");
        let image = f.dir.join("thumbnail.png");
        checked(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["thumbnail", "--force"])
                .arg(&f.input)
                .arg("-o")
                .arg(&image)
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FFMPEG", f.oracle.ffmpeg()),
        );
        let stream = f.fields("thumbnail.png")["streams"][0].clone();
        [&stream["width"], &stream["height"]].map(|side| side.as_u64().unwrap())
    });
    // 48x64 pixels that are 3:4, shown as square ones.
    assert!(
        sizes
            .collect::<Vec<_>>()
            .iter()
            .all(|size| *size == [48, 85])
    );
}

/// Whether samples differ by rounding and by how chroma is scaled, not by
/// their place.
fn near(a: &[u8], b: &[u8]) -> bool {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sum < 8 * a.len() as u64
}

fn input_is_track_alone(label: &str) -> bool {
    label.ends_with(".mp4") && !label.starts_with("movie")
}

/// The seconds a decoder's packets may take that give no picture. Each run of
/// 64 of them once cost five seconds.
const NO_PICTURE: Duration = Duration::from_secs(15);

#[test]
fn packets_before_the_first_keyframe_cost_no_wait() {
    let Some(f) = fixture("cut-wait") else { return };
    let whole = f.dir.join("whole.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=30:duration=20")
            .args(["-c:v", "libx264", "-threads", "1", "-preset", "veryfast"])
            .args(["-g", "100000", "-keyint_min", "100000"])
            .args(["-sc_threshold", "0", "-pix_fmt", "yuv420p"])
            .arg(&whole),
    );
    let cut = f.dir.join("input.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-ss", "15", "-i"])
            .arg(&whole)
            .args(["-c", "copy"])
            .arg(&cut),
    );
    let reference = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&cut)
            .args(["-f", "rawvideo", "-"]),
    );
    let started = Instant::now();
    let ours = f.success(&["-f", "rawvideo"], "-");
    let took = started.elapsed();
    assert!(ours == reference, "{} {}", ours.len(), reference.len());
    assert!(took < NO_PICTURE, "{took:?}");
}

/// Past 4 GiB of decoded pictures a file can't use the limits of a long video
/// by packing several frames into each packet.
#[cfg(feature = "native-vp9")]
#[test]
fn several_frames_in_each_packet_end_at_the_first_limit() {
    let Some(f) = fixture("packed-frames") else {
        return;
    };
    let ivf = f.dir.join("packed.ivf");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=gray:size=8192x4096:rate=25")
            .args(["-frames:v", "1", "-c:v", "libvpx-vp9"])
            .args(["-deadline", "realtime", "-cpu-used", "8"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&ivf),
    );
    // After the keyframe, 99 packets that each show it twice more.
    let mut file = std::fs::read(&ivf).unwrap();
    let twice = [0x88, 0x88, 0xc1, 1, 1, 0xc1];
    file[24..28].copy_from_slice(&100u32.to_le_bytes());
    for time in 1..100u64 {
        file.extend(6u32.to_le_bytes());
        file.extend(time.to_le_bytes());
        file.extend(twice);
    }
    std::fs::write(&ivf, file).unwrap();
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-i"])
            .arg(&ivf)
            .args(["-c", "copy"])
            .arg(&f.input),
    );
    let output = f.coreav(&["-ss", "100", "-f", "rawvideo"], "-");
    let message = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(message.contains("exceed the packets"), "{message}");
}

#[cfg(any(feature = "native-vp9", feature = "libvpx"))]
#[test]
fn hidden_frames_cost_no_wait() {
    let Some(f) = fixture("hidden-wait") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=gray:size=64x64:rate=30:duration=20")
            .args(["-c:v", "libvpx-vp9", "-g", "1", "-lag-in-frames", "0"])
            .args(["-auto-alt-ref", "0", "-deadline", "realtime"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&f.input),
    );
    // Clears `show_frame` in the header of every keyframe but the first.
    let mut file = std::fs::read(&f.input).unwrap();
    let headers: Vec<usize> = file
        .windows(4)
        .enumerate()
        .filter(|(_, w)| w[0] & 0xfe == 0x82 && w[1..] == [0x49, 0x83, 0x42])
        .map(|(at, _)| at)
        .collect();
    assert_eq!(headers.len(), 600);
    for at in &headers[1..] {
        file[*at] &= !2;
    }
    std::fs::write(&f.input, file).unwrap();
    let options = ["-frames:v", "2", "-f", "rawvideo"];
    let reference = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(options)
            .arg("-"),
    );
    let started = Instant::now();
    let ours = f.success(&options, "-");
    let took = started.elapsed();
    assert!(ours == reference, "{} {}", ours.len(), reference.len());
    assert!(took < NO_PICTURE, "{took:?}");
}

/// 88 pictures of 8192x4096 are more than 4 GiB, the limit for one thumbnail.
#[test]
fn a_video_past_the_limit_of_a_thumbnail_decodes_whole() {
    let Some(f) = fixture("past-4-gib") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=gray:size=8192x4096:rate=25")
            .args(["-frames:v", "88", "-c:v", "libx264"])
            .args(["-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .arg(&f.input),
    );
    let options = ["-ss", "3.48", "-f", "rawvideo"];
    let reference = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(options)
            .arg("-"),
    );
    let ours = f.success(&options, "-");
    assert_eq!(ours.len(), 8192 * 4096 * 3 / 2);
    assert!(ours == reference);
}

/// Clips whose frames are shown for unequal times, by name.
fn uneven_clips(f: &Fixture) -> Vec<PathBuf> {
    let held = "if(lt(N,4),N*40,if(lt(N,8),N*40+1000,N*40+1180))";
    let jitter = "N*40+gt(mod(N,3),0)*13";
    let crowded = "N*8+gt(N,9)*300";
    let late = &["-f", "lavfi", "-i", "sine=duration=2:sample_rate=8000"][..];
    let clips = [
        ("held.mp4", held, &[][..]),
        ("held.mkv", held, &[]),
        ("jitter.mp4", jitter, &[]),
        ("jitter.mkv", jitter, &[]),
        ("crowded.mp4", crowded, &[]),
        ("late.mp4", "N*40+330", late),
        ("late.mkv", "N*40+330", late),
    ];
    clips
        .into_iter()
        .map(|(name, times, audio)| {
            let path = f.dir.join(name);
            let filter = format!("settb=1/1000,setpts='{times}'");
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                    .arg("testsrc2=size=64x48:rate=25:duration=0.8")
                    .args(audio)
                    .args(["-vf", &filter, "-fps_mode", "passthrough"])
                    .args(["-enc_time_base", "1/1000", "-c:v", "libx264"])
                    .args(["-threads", "1", "-pix_fmt", "yuv420p", "-c:a", "aac"])
                    .arg(&path),
            );
            path
        })
        .collect()
}

/// FFmpeg repeats and drops frames of unevenly timed video, so that images
/// and raw video, which carry no times, keep a constant rate.
#[test]
fn unevenly_timed_frames_repeat_and_drop_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("uneven") else { return };
    let options: &[(&[&str], &[&str])] = &[
        (&[], &[]),
        (&["-ss", "0.1"], &[]),
        (&["-ss", "0.5", "-t", "0.7"], &[]),
        (&[], &["-ss", "0.1"]),
        (&[], &["-ss", "0.45", "-t", "0.9"]),
        (&["-t", "1"], &["-frames:v", "7"]),
        (&[], &["-to", "0.3"]),
    ];
    let mut other_counts = 0;
    for input in uneven_clips(&f) {
        for (before, after) in options {
            other_counts += usize::from(same_raw_frames(&f, &input, before, after) != 20);
        }
    }
    assert!(other_counts > 7, "{other_counts}");
}

/// The number of frames of `input` as raw video, after comparing their bytes
/// with the pinned FFmpeg's.
fn same_raw_frames(f: &Fixture, input: &Path, before: &[&str], after: &[&str]) -> usize {
    let run = |command: &mut Command| {
        command.args(before).arg("-i").arg(input).args(after);
        checked(command.args(["-f", "rawvideo", "-"]))
    };
    let reference = run(Command::new(f.oracle.ffmpeg()).args(["-v", "error"]));
    let native = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg"])
        .env("COREAV_FALLBACK", f.dir.join("must-not-run")));
    let frame = 64 * 48 * 3 / 2;
    assert_eq!(
        native.len() / frame,
        reference.len() / frame,
        "frames of {} with {before:?} {after:?}",
        input.display()
    );
    assert!(
        native == reference,
        "{} with {before:?} {after:?}",
        input.display()
    );
    reference.len() / frame
}

/// Two seconds at 25 frames a second, with a keyframe every ten frames.
fn even_clip(f: &Fixture, name: &str, options: &[&str]) -> PathBuf {
    let path = f.dir.join(name);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=2")
            .args(["-f", "lavfi", "-i"])
            .arg("sine=duration=2:sample_rate=8000")
            .args(["-c:v", "libx264", "-threads", "1", "-g", "10"])
            .args(["-pix_fmt", "yuv420p", "-c:a", "aac"])
            .args(options)
            .arg(&path),
    );
    path
}

/// `frames` frames at `times`, in ticks of 90 kHz, from a source of `rate`
/// frames a second, which Matroska states.
fn timed_clip(
    f: &Fixture,
    name: &str,
    (rate, frames): (&str, u32),
    times: &str,
    options: &[&str],
) -> PathBuf {
    let path = f.dir.join(name);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size=64x48:rate={rate}"))
            .args(["-frames:v", &frames.to_string(), "-vf"])
            .arg(format!("settb=1/90000,setpts='{times}'"))
            .args(["-fps_mode", "passthrough", "-enc_time_base", "1/90000"])
            .args(["-threads", "1", "-pix_fmt", "yuv420p"])
            .args(options)
            .arg(&path),
    );
    path
}

const X264: &[&str] = &["-c:v", "libx264", "-preset", "ultrafast", "-bf", "0"];

/// Matroska states a frame's duration in nanoseconds and its time in
/// milliseconds: FFmpeg rounds the duration down.
#[test]
fn matroska_frames_that_last_no_whole_tick_are_chosen_as_by_the_pinned_ffmpeg() {
    let Some(f) = fixture("rounded-duration") else {
        return;
    };
    for (name, rate, ticks) in [
        ("15.mkv", "15", "6000"),
        ("23.976.mkv", "24000/1001", "3753.75"),
    ] {
        let times = format!("round(N*{ticks})");
        let input = timed_clip(&f, name, (rate, 40), &times, X264);
        for start in ["0.1", "0.3", "0.55"] {
            same_raw_frames(&f, &input, &["-ss", start], &[]);
            same_raw_frames(&f, &input, &[], &["-ss", start]);
        }
        same_raw_frames(&f, &input, &[], &["-t", "1"]);
    }
}

/// FFmpeg guesses the rate of a Matroska file that states 5 frames a second
/// or fewer, and `CoreAV` writes each frame of an uneven one once.
#[test]
fn a_slow_stated_matroska_rate_is_not_believed() {
    let Some(f) = fixture("slow-rate") else {
        return;
    };
    let times = "round((N+mod(N*7,11)*0.05)*18000)";
    let input = timed_clip(&f, "slow.mkv", ("5", 10), times, X264);
    let frames = same_raw_frames(&f, &input, &["-ss", "0.52"], &["-t", "0.4"]);
    assert_eq!(frames, 2);
}

/// At a rate with a large numerator FFmpeg places frames on a coarse grid,
/// which decides between one and two output frames near a half.
#[test]
fn frames_near_a_half_are_placed_as_by_the_pinned_ffmpeg() {
    let Some(f) = fixture("placed") else { return };
    for shift in [200, 280, 320] {
        let times = format!("round((N+mod(N*N*7919+{shift},1009)/1009*0.95)*1500)");
        let input = timed_clip(&f, &format!("{shift}.mp4"), ("25", 1000), &times, X264);
        same_raw_frames(&f, &input, &[], &[]);
    }
}

/// The rate that `ffprobe` lists counts here, not the common step of all times,
/// which a long pause can hide.
#[test]
fn a_long_pause_leaves_the_listed_rate_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("long-pause") else {
        return;
    };
    for (rate, ticks, after, pause) in [
        ("25", 3600, 10, 20_142_360),
        ("30", 3000, 2, 16_095_300),
        ("30000/1001", 3003, 10, 9_973_263),
    ] {
        let times = format!("N*{ticks}+gt(N,{after})*{pause}");
        let input = timed_clip(&f, &format!("{pause}.mp4"), (rate, 13), &times, X264);
        let frames = same_raw_frames(&f, &input, &[], &[]);
        assert!(frames > 3000, "{frames}");
        same_raw_frames(&f, &input, &["-ss", "0.2"], &["-t", "9"]);
    }
}

/// One file name holds the first image only, and the second fails in both.
#[test]
fn a_long_pause_keeps_all_images_as_in_the_pinned_ffmpeg() {
    let Some(mut f) = fixture("long-pause-images") else {
        return;
    };
    let times = "N*3600+gt(N,10)*20142360";
    f.input = timed_clip(&f, "paused.mp4", ("25", 13), times, X264);
    let oracle = |name: &str| {
        Command::new(f.oracle.ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&f.input)
            .args(["-t", "0.75"])
            .arg(f.dir.join(name))
            .output()
            .unwrap()
    };
    let read = |name: String| std::fs::read(f.dir.join(name)).ok();
    let images = |stem: &str| -> Vec<_> {
        (1..)
            .map_while(|n| read(format!("{stem}{n}.bmp")))
            .collect()
    };
    let repeats = |images: &[Vec<u8>]| -> Vec<_> {
        images.windows(2).map(|pair| pair[0] == pair[1]).collect()
    };
    assert!(oracle("reference%d.bmp").status.success());
    f.success(&["-t", "0.75"], "native%d.bmp");
    let (ours, theirs) = (images("native"), images("reference"));
    assert_eq!(theirs.len(), 19);
    assert_eq!(repeats(&ours), repeats(&theirs));
    assert!(!oracle("reference.bmp").status.success());
    assert_eq!(f.coreav(&["-t", "0.75"], "one.bmp").status.code(), Some(2));
    assert_eq!(read("one.bmp".into()).as_ref(), ours.first());
    assert_eq!(read("reference.bmp".into()).as_ref(), theirs.first());
}

/// In a fragmented file FFmpeg guesses the rate from the first 20 frames.
#[test]
fn fragments_repeat_held_frames_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("fragments") else {
        return;
    };
    let fragments = [X264, &["-movflags", "frag_keyframe+empty_moov"]].concat();
    let times = "round(N*3753.75+gt(N,11)*63000)";
    let input = timed_clip(&f, "held.mp4", ("25", 300), times, &fragments);
    let frames = same_raw_frames(&f, &input, &[], &[]);
    assert!(frames > 310, "{frames}");
}

/// The rates that `coreav ffprobe` guesses for uneven times, on which the
/// number of output frames depends.
#[test]
fn guessed_rates_match_the_pinned_ffprobe() {
    let Some(f) = fixture("guessed-rates") else {
        return;
    };
    let jitter = "round((N+mod(N*7,11)*0.04)*1800)";
    let burst = "round((floor(N/5)*5+mod(N,5)*0.3)*3003)";
    let held = "round(N*3753.75+gt(N,11)*63000)";
    let hevc: &[&str] = &["-c:v", "libx265", "-preset", "ultrafast"];
    let hevc = [hevc, &["-x265-params", "log-level=none", "-tag:v", "hvc1"]].concat();
    let fragments = [X264, &["-movflags", "frag_keyframe+empty_moov"]].concat();
    for (name, times, options) in [
        ("hevc-jitter.mp4", jitter, &hevc[..]),
        ("hevc-burst.mov", burst, &hevc),
        ("h264-jitter.mp4", jitter, X264),
        ("fragments-held.mp4", held, &fragments),
        ("fragments-burst.mp4", burst, &fragments),
    ] {
        let input = timed_clip(&f, name, ("25", 60), times, options);
        let rate = |command: &mut Command| {
            command.args(["-v", "error", "-show_entries", "stream=r_frame_rate"]);
            checked(command.args(["-of", "csv=p=0"]).arg(&input))
        };
        let reference = rate(&mut Command::new(f.oracle.ffprobe()));
        let native = rate(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .arg("ffprobe")
                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
        );
        assert_eq!(
            String::from_utf8_lossy(&native),
            String::from_utf8_lossy(&reference),
            "{name}"
        );
    }
}

/// FFmpeg gives a VP9 frame in MP4 no duration of its own.
#[cfg(feature = "native-vp9")]
#[test]
fn vp9_in_mp4_repeats_held_frames_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("vp9") else { return };
    let vp9: &[&str] = &["-c:v", "libvpx-vp9", "-deadline", "realtime"];
    let vp9 = [vp9, &["-cpu-used", "8"]].concat();
    let held = "N*3600+gt(N,11)*63000";
    let input = timed_clip(&f, "held.mp4", ("25", 40), held, &vp9);
    assert!(same_raw_frames(&f, &input, &[], &[]) > 50);
    same_raw_frames(&f, &input, &[], &["-t", "1"]);
    same_raw_frames(&f, &input, &["-ss", "0.3"], &["-frames:v", "7"]);
    // No standard rate fits these times, and how long FFmpeg takes a frame
    // to last then changes within the stream: each frame is written once.
    let burst = "round((floor(N/5)*5+mod(N,5)*0.3)*1500)";
    let input = timed_clip(&f, "burst.mp4", ("25", 40), burst, &vp9);
    same_raw_frames(&f, &input, &[], &["-frames:v", "7"]);
}

/// With `delay_moov` and in DASH files FFmpeg states a cut between two frames
/// as an edit list that starts inside the first frame, and shows that frame.
#[test]
fn a_fragmented_cut_keeps_its_first_frame_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("fragmented-cut") else {
        return;
    };
    let fragments = |flags| ["-movflags", flags];
    let delayed = fragments("frag_keyframe+delay_moov");
    let based = fragments("frag_keyframe+delay_moov+default_base_moof");
    let cmaf = fragments("cmaf+delay_moov");
    let timed = ["-frag_duration", "300000", "-movflags", "delay_moov"];
    let dash = ["-f", "dash", "-single_file", "1"];
    let formats: [(&str, &[&str]); 5] = [
        ("delayed", &delayed),
        ("based", &based),
        ("cmaf", &cmaf),
        ("timed", &timed),
        ("dash", &dash),
    ];
    for (frames, start) in [("0", "0.0001"), ("0", "0.02"), ("2", "0.033")] {
        let source = even_clip(&f, &format!("{start}.mp4"), &["-bf", frames]);
        for (name, format) in formats {
            let cut = f.dir.join(format!("{start}-{name}.mp4"));
            let output = match name {
                "dash" => f.dir.join(format!("{start}.mpd")),
                _ => cut.clone(),
            };
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-ss", start, "-i"])
                    .arg(&source)
                    .args(["-c", "copy", "-an"])
                    .args(format)
                    .arg(&output),
            );
            if name == "dash" {
                let segments = f.dir.join(format!("{start}-stream0.mp4"));
                std::fs::rename(segments, &cut).unwrap();
            }
            for (before, after) in [
                (&[][..], &[][..]),
                (&["-ss", "0.02"], &[]),
                (&["-ss", "0.1"], &[]),
                (&[], &["-ss", "0.02"]),
                (&[], &["-t", "0.5"]),
            ] {
                same_raw_frames(&f, &cut, before, after);
            }
        }
    }
}

/// The rate of a short fragmented track is guessed, but even times show it,
/// so a lower output rate leaves frames out.
#[test]
fn a_short_fragmented_file_keeps_a_lower_rate_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("short-fragments") else {
        return;
    };
    let clips: &[(&str, &[&str])] = &[
        ("h264", X264),
        #[cfg(feature = "native-vp9")]
        ("vp9", &["-c:v", "libvpx-vp9", "-deadline", "realtime"]),
    ];
    for (name, codec) in clips {
        let options = [*codec, &["-movflags", "frag_keyframe+empty_moov"]].concat();
        let input = timed_clip(&f, &format!("{name}.mp4"), ("25", 10), "N*3600", &options);
        assert_eq!(same_raw_frames(&f, &input, &[], &[]), 10);
        assert_eq!(same_raw_frames(&f, &input, &[], &["-r", "5"]), 4);
        same_raw_frames(&f, &input, &[], &["-r", "12.5"]);
        same_raw_frames(&f, &input, &["-ss", "0.1"], &["-r", "5"]);
    }
}

/// A copy that starts between keyframes keeps the frames before its start,
/// and its edit list hides them.
#[test]
fn cut_files_start_where_the_pinned_ffmpeg_starts() {
    let Some(f) = fixture("cut") else { return };
    let options: &[(&[&str], &[&str])] = &[
        (&[], &[]),
        (&[], &["-t", "0.5"]),
        (&[], &["-frames:v", "1"]),
        (&["-ss", "0.3"], &[]),
        (&[], &["-ss", "0.3", "-t", "0.5"]),
    ];
    for (reordered, frames) in [("b", "2"), ("p", "0")] {
        let source = even_clip(&f, &format!("{reordered}.mp4"), &["-bf", frames]);
        for (tracks, audio) in [("av", &[][..]), ("v", &["-an"])] {
            for start in ["0.5", "0.613", "1.03"] {
                for extension in ["mp4", "mov"] {
                    let cut = f
                        .dir
                        .join(format!("{reordered}-{tracks}-{start}.{extension}"));
                    checked(
                        Command::new(f.oracle.ffmpeg())
                            .args(["-v", "error", "-y", "-ss", start, "-i"])
                            .arg(&source)
                            .args(audio)
                            .args(["-c", "copy"])
                            .arg(&cut),
                    );
                    for (before, after) in options {
                        same_raw_frames(&f, &cut, before, after);
                    }
                }
            }
        }
    }
}

/// The pictures between the first keyframe of a cut and the next shown one
/// reference pictures before the cut. FFmpeg leaves them out of the start.
#[cfg(feature = "native-hevc")]
#[test]
fn an_h265_cut_beside_sound_starts_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("h265-cut") else { return };
    let source = f.dir.join("source.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=3.6")
            .args(["-c:v", "libx265", "-g", "30", "-pix_fmt", "yuv420p"])
            .args(["-x265-params", "log-level=none:open-gop=1:pools=1"])
            .arg(&source),
    );
    for start in ["1.03", "1.6", "2.5"] {
        let cut = f.dir.join(format!("{start}.mkv"));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-ss", start, "-i"])
                .arg(&source)
                .args(["-f", "lavfi", "-i", "sine=r=48000:duration=1"])
                .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy"])
                .args(["-c:a", "pcm_s16le"])
                .arg(&cut),
        );
        same_raw_frames(&f, &cut, &[], &[]);
        same_raw_frames(&f, &cut, &["-ss", "0.3"], &[]);
        same_raw_frames(&f, &cut, &[], &["-t", "0.7"]);
    }
}

/// The pictures before the first keyframe shown can't be decoded, so the file
/// doesn't start with them.
#[cfg(feature = "native-hevc")]
#[test]
fn a_fragmented_h265_cut_starts_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("fragmented-h265-cut") else {
        return;
    };
    let source = f.dir.join("source.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=2")
            .args(["-f", "lavfi", "-i", "sine=r=48000:duration=2"])
            .args(["-c:v", "libx265", "-g", "20", "-pix_fmt", "yuv420p"])
            .args(["-x265-params", "log-level=none:open-gop=1:pools=1"])
            .args(["-c:a", "aac"])
            .arg(&source),
    );
    let sound = &["-map", "0"][..];
    let mute = &["-map", "0:v"][..];
    for (start, streams) in [
        ("0.744", sound),
        ("0.784", sound),
        ("0.784", mute),
        ("0.82", sound),
        ("0.82", mute),
    ] {
        let cut = f.dir.join("cut.mp4");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-ss", start, "-i"])
                .arg(&source)
                .args(streams)
                .args(["-c", "copy", "-movflags", "frag_keyframe+delay_moov"])
                .arg(&cut),
        );
        same_raw_frames(&f, &cut, &[], &["-map", "0:v"]);
        same_raw_frames(&f, &cut, &["-ss", "0.02"], &["-map", "0:v"]);
        same_raw_frames(&f, &cut, &[], &["-map", "0:v", "-frames:v", "5"]);
    }
}

/// An H.265 cut copied from Matroska to MP4 has timestamps that stop
/// increasing, and pictures that give no frame before them.
#[cfg(feature = "native-hevc")]
#[test]
fn an_h265_cut_copied_to_mp4_keeps_every_frame_of_the_pinned_ffmpeg() {
    let Some(f) = fixture("h265-cut-mp4") else {
        return;
    };
    let source = f.dir.join("source.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=5:duration=30")
            .args(["-c:v", "libx265", "-g", "12", "-pix_fmt", "yuv420p"])
            .args(["-x265-params", "log-level=none:open-gop=1:pools=1"])
            .arg(&source),
    );
    for start in ["6.33", "8.2", "21"] {
        let cut = f.dir.join(format!("{start}.mkv"));
        let copy = f.dir.join(format!("{start}.mp4"));
        for (input, output) in [(&source, &cut), (&cut, &copy)] {
            let mut command = Command::new(f.oracle.ffmpeg());
            command.args(["-v", "error", "-y"]);
            if input == &source {
                command.args(["-ss", start]);
            }
            command.arg("-i").arg(input).args(["-c", "copy"]);
            checked(command.arg(output));
        }
        same_raw_frames(&f, &copy, &[], &[]);
        same_raw_frames(&f, &copy, &[], &["-t", "1"]);
    }
}

/// An H.264 cut can begin with pictures shown before its first keyframe,
/// which can't be decoded and don't move the start of the file.
#[test]
fn an_open_gop_h264_cut_beside_sound_starts_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("open-gop-cut") else {
        return;
    };
    let source = f.dir.join("source.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=3")
            .args(["-c:v", "libx264", "-g", "12", "-pix_fmt", "yuv420p"])
            .args(["-threads", "1", "-x264-params"])
            .arg("open-gop=1:bframes=1:b-adapt=0:ref=1")
            .arg(&source),
    );
    for start in ["1.0", "2.0"] {
        let cut = f.dir.join(format!("{start}.mkv"));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-ss", start, "-i"])
                .arg(&source)
                .args(["-f", "lavfi", "-i", "sine=r=48000:duration=1"])
                .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy"])
                .args(["-c:a", "pcm_s16le"])
                .arg(&cut),
        );
        same_raw_frames(&f, &cut, &[], &[]);
        same_raw_frames(&f, &cut, &["-ss", "0.3"], &[]);
    }
}

/// `-ss` half an output frame before a frame: rounding decides whether the
/// first frame is written twice.
#[test]
fn a_start_between_two_frames_rounds_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("start-ties") else {
        return;
    };
    for (rate, starts) in [
        ("12", ["0.291667", "0.291668"]),
        ("15", ["0.3", "0.5"]),
        ("24", ["0.1875", "0.3125"]),
        ("30", ["0.116667", "0.316667"]),
        ("90", ["0.038889", "0.238889"]),
    ] {
        let clip = timed_clip(
            &f,
            &format!("{rate}.mp4"),
            (rate, 40),
            &format!("N*90000/{rate}"),
            &[X264, &["-video_track_timescale", "1000000"]].concat(),
        );
        for start in starts {
            same_raw_frames(&f, &clip, &[], &["-ss", start, "-frames:v", "4"]);
        }
    }
}

/// FFmpeg gives up on the start of AC-3 whose second packet follows more than
/// five seconds of video.
#[test]
fn ac3_after_a_long_gap_leaves_the_start_to_the_video_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("ac3-gap") else { return };
    let source = f.dir.join("source.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=15:duration=9")
            .args(["-c:v", "libx264", "-g", "250", "-sc_threshold", "0"])
            .args(["-threads", "1", "-pix_fmt", "yuv420p"])
            .arg(&source),
    );
    let fragments = ["-movflags", "frag_keyframe+empty_moov"];
    for (codec, layout) in [
        ("ac3", ["-use_editlist", "0"]),
        ("ac3", fragments),
        ("eac3", fragments),
        ("aac", fragments),
    ] {
        for start in ["3", "4.5", "5.5"] {
            let cut = f.dir.join(format!("{codec}-{}-{start}.mov", layout[1]));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-ss", start, "-i"])
                    .arg(&source)
                    .args(["-f", "lavfi", "-i", "sine=r=48000:duration=3"])
                    .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy"])
                    .args(["-c:a", codec])
                    .args(layout)
                    .arg(&cut),
            );
            same_raw_frames(&f, &cut, &[], &[]);
        }
    }
}

/// The first AC-3 packet lies past the end of the file, and the video starts
/// late and is long enough for FFmpeg to stop looking for the next one.
#[test]
fn ac3_whose_first_packet_is_damaged_keeps_the_pinned_ffmpegs_frames() {
    let Some(f) = fixture("ac3-damaged") else {
        return;
    };
    for codec in ["ac3", "eac3"] {
        for late in ["0.105", "0.5"] {
            let input = f.dir.join(format!("{codec}-{late}.mp4"));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                    .arg("sine=r=48000:duration=8")
                    .args(["-itsoffset", late, "-f", "lavfi", "-i"])
                    .arg("testsrc2=size=64x48:rate=15:duration=8")
                    .args(["-map", "1:v", "-map", "0:a", "-c:v", "libx264"])
                    .args(["-threads", "1", "-pix_fmt", "yuv420p", "-c:a", codec])
                    .args(["-movflags", "+faststart"])
                    .arg(&input),
            );
            let mut bytes = std::fs::read(&input).unwrap();
            // The sound's table is the last one: version, count, first offset.
            let table = bytes.windows(4).rposition(|kind| kind == b"stco").unwrap();
            bytes[table + 12..table + 16].copy_from_slice(&0x7fff_ffff_u32.to_be_bytes());
            std::fs::write(&input, bytes).unwrap();
            same_raw_frames(&f, &input, &[], &[]);
        }
    }
}

/// FFmpeg counts the delay of an Opus track at the input rate it states, so
/// a file with sound from 8 kHz starts 32 ms later.
#[test]
fn late_video_beside_opus_starts_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("opus-start") else {
        return;
    };
    for rate in ["8000", "16000", "24000", "48000"] {
        for late in ["0.105", "0.115", "0.125", "0.14"] {
            let input = f.dir.join(format!("{rate}-{late}.mkv"));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-itsoffset", late, "-i"])
                    .arg(&f.input)
                    .args(["-f", "lavfi", "-i"])
                    .arg(format!("sine=sample_rate={rate}:duration=1"))
                    .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy"])
                    .args(["-c:a", "libopus"])
                    .arg(&input),
            );
            same_raw_frames(&f, &input, &[], &[]);
        }
    }
}

/// An edit that starts at a later keyframe leaves samples unread, and FFmpeg
/// then takes the durations from the start of the sample tables.
#[test]
fn a_later_start_among_keyframes_keeps_the_pinned_ffmpegs_durations() {
    let Some(f) = fixture("keyframes") else {
        return;
    };
    let input = f.dir.join("keyframes.mp4");
    let times = "N*40+gt(N,2)*160+gt(N,6)*400+gt(N,9)*80";
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=0.48")
            .args(["-vf", &format!("settb=1/1000,setpts='{times}'")])
            .args(["-fps_mode", "passthrough", "-enc_time_base", "1/1000"])
            .args(["-c:v", "libx264", "-threads", "1", "-g", "1"])
            .args(["-pix_fmt", "yuv420p", "-video_track_timescale", "1000"])
            .arg(&input),
    );
    let whole = std::fs::read(&input).unwrap();
    // One edit: its media time follows the version, the count and the
    // segment's duration (ISO/IEC 14496-12 8.6.6).
    let media_time = whole.windows(4).position(|w| w == b"elst").unwrap() + 16;
    // The last start is past every frame.
    for start in [40_u32, 80, 280, 5000] {
        let mut bytes = whole.clone();
        bytes[media_time..media_time + 4].copy_from_slice(&start.to_be_bytes());
        std::fs::write(&input, bytes).unwrap();
        same_raw_frames(&f, &input, &[], &[]);
        same_raw_frames(&f, &input, &[], &["-t", "0.5"]);
    }
}

/// The time, size and place in the file of a packet.
struct Placed {
    pts: usize,
    size: usize,
    place: usize,
}

/// Twelve frames of 1280x720 with `reorder` B-frames in a row, and their
/// packets. The first picture takes long to decode, so what follows it is read
/// before it is done.
fn large_clip(f: &Fixture, reorder: &str) -> (PathBuf, Vec<Placed>) {
    let input = f.dir.join(format!("large{reorder}.mp4"));
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["testsrc2=size=1280x720:rate=25", "-frames:v", "12"])
            .args(["-c:v", "libx264", "-threads", "1", "-pix_fmt", "yuv420p"])
            .args(["-bf", reorder, "-b_strategy", "0"])
            .args(["-x264-params", "b-pyramid=none:scenecut=0"])
            .arg(&input),
    );
    let packets = checked(
        Command::new(f.oracle.ffprobe())
            .args(["-v", "error", "-show_entries", "packet=pts,size,pos"])
            .args(["-of", "csv=p=0"])
            .arg(&input),
    );
    let packets = (String::from_utf8(packets).unwrap().lines())
        .map(|line| {
            let mut fields = line.split(',').map(|field| field.parse().unwrap());
            let [pts, size, place] = [(); 3].map(|()| fields.next().unwrap());
            Placed { pts, size, place }
        })
        .collect();
    (input, packets)
}

/// The first `frames` frames of `input` as raw video, as `program` writes them.
fn first_frames(program: &mut Command, input: &Path, frames: usize) -> Output {
    program.arg("-i").arg(input);
    program.args(["-frames:v", &frames.to_string(), "-f", "rawvideo", "-"]);
    program.output().unwrap()
}

impl Fixture {
    fn native(&self, tool: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
        command.args(["--strict-safe", tool]);
        command.env("COREAV_FALLBACK", self.dir.join("must-not-run"));
        command
    }

    fn pinned(&self) -> Command {
        let mut command = Command::new(self.oracle.ffmpeg());
        command.args(["-v", "error"]);
        command
    }

    /// Why `-show_frames` of `input` is left to FFmpeg.
    fn listing_refusal(&self, input: &Path) -> String {
        let listed = (self.native("ffprobe").arg("-show_frames").arg(input))
            .output()
            .unwrap();
        let message = String::from_utf8(listed.stderr).unwrap();
        assert_eq!(listed.status.code(), Some(4), "{message}");
        message
    }
}

/// A damaged packet leaves the frames before it as they are, on every run.
#[test]
fn frames_before_a_damaged_packet_are_written_on_every_run() {
    let Some(f) = fixture("damaged-packet") else {
        return;
    };
    for reorder in ["0", "2"] {
        let (input, packets) = large_clip(&f, reorder);
        let whole = std::fs::read(&input).unwrap();
        for (at, header) in [(1, false), (1, true), (3, false), (3, true)] {
            let place = packets[at].place;
            let mut bytes = whole.clone();
            if header {
                bytes[place + 5..place + 8].fill(0);
            } else {
                bytes[place] = 0x7f;
            }
            std::fs::write(&input, bytes).unwrap();
            let after = packets[at..].iter().map(|p| p.pts).min().unwrap();
            let before = packets[..at].iter().filter(|p| p.pts < after).count();
            let case = format!("-bf {reorder}, packet {at}, header {header}");
            let reference = checked_output(first_frames(&mut f.pinned(), &input, before));
            assert_eq!(reference.len(), before * 1280 * 720 * 3 / 2, "{case}");
            let mut first = None;
            for _ in 0..4 {
                let native = first_frames(&mut f.native("ffmpeg"), &input, before);
                assert_eq!(
                    first.get_or_insert_with(|| native.clone()),
                    &native,
                    "{case}"
                );
                if reorder == "0" || native.status.success() {
                    assert!(checked_output(native) == reference, "{case}");
                } else {
                    // The decoder still holds a frame back for its order.
                    assert_eq!(native.status.code(), Some(1), "{case}");
                }
                let more = first_frames(&mut f.native("ffmpeg"), &input, before + 1);
                assert_eq!(more.status.code(), Some(1), "{case}");
                let message = f.listing_refusal(&input);
                let named = format!("stopped at packet {}:", at + 1);
                assert!(message.contains(&named), "{case}: {message}");
            }
        }
    }
}

/// A packet before the damaged one may give no frame, and no error either. No
/// other frame is then written in the place of the damaged one.
#[test]
fn no_frame_stands_in_for_a_damaged_one_after_a_missing_one() {
    let Some(f) = fixture("missing-picture") else {
        return;
    };
    let (input, packets) = large_clip(&f, "3");
    let order: Vec<usize> = packets[..9].iter().map(|p| p.pts / 512).collect();
    assert_eq!(order, [0, 4, 1, 2, 3, 8, 5, 6, 7]);
    let whole = std::fs::read(&input).unwrap();
    // Frame 1 or 2 is missing before damage to frame 3, and 5 before 7.
    for (missing, damaged) in [(2, 4), (3, 4), (6, 8)] {
        let mut bytes = whole.clone();
        // Filler data gives no picture and no error (H.264 7.4.1).
        let kind = &mut bytes[packets[missing].place + 4];
        *kind = *kind & 0xe0 | 12;
        bytes[packets[damaged].place] = 0x7f;
        std::fs::write(&input, bytes).unwrap();
        for frames in order[damaged] + 1..=8 {
            let native = first_frames(&mut f.native("ffmpeg"), &input, frames);
            let case = format!("packet {missing}, {frames} frames");
            assert_eq!(native.status.code(), Some(1), "{case}");
        }
    }
}

/// Neither is a later frame that a damaged time puts there.
#[test]
fn no_frame_with_a_damaged_time_stands_in_for_a_damaged_one() {
    let Some(f) = fixture("damaged-time") else {
        return;
    };
    let (input, packets) = large_clip(&f, "3");
    let mut bytes = std::fs::read(&input).unwrap();
    // The composition offset of packet 5, from runs of samples with the same
    // one (ISO/IEC 14496-12 8.6.1.3), gives frame 8 the time of frame 4.
    let word = |bytes: &[u8], at: usize| {
        usize::try_from(u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())).unwrap()
    };
    let table = bytes.windows(4).position(|w| w == b"ctts").unwrap();
    let (mut run, mut first) = (table + 12, 0);
    while first + word(&bytes, run) <= 5 {
        first += word(&bytes, run);
        run += 8;
    }
    assert_eq!((first, word(&bytes, run)), (5, 1));
    let offset = u32::try_from(word(&bytes, run + 4) - 4 * 512).unwrap();
    bytes[run + 4..run + 8].copy_from_slice(&offset.to_be_bytes());
    bytes[packets[6].place] = 0x7f;
    std::fs::write(&input, bytes).unwrap();
    for limit in [["-frames:v", "6"], ["-t", "0.24"]] {
        let native = (f.native("ffmpeg").arg("-i").arg(&input))
            .args(limit)
            .args(["-f", "rawvideo", "-"])
            .output()
            .unwrap();
        assert_eq!(native.status.code(), Some(1), "{limit:?}");
    }
}

/// A stream that may code fields is not listed, but a damaged packet before the
/// parameter set that says so is what stops the listing, on every run.
#[test]
fn a_damaged_packet_is_named_before_a_later_refusal_of_fields() {
    let Some(f) = fixture("damaged-then-fields") else {
        return;
    };
    let fields = f.dir.join("fields.h264");
    checked(
        (f.pinned().args(["-y", "-f", "lavfi", "-i"]))
            .args(["testsrc2=size=1280x720:rate=25", "-frames:v", "1"])
            .args(["-c:v", "libx264", "-x264-params", "interlaced=1"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&fields),
    );
    let fields = std::fs::read(&fields).unwrap();
    let units = fields.windows(3).enumerate();
    let starts: Vec<usize> =
        (units.filter(|(_, w)| *w == [0, 0, 1]).map(|(at, _)| at + 3)).collect();
    let set = starts.iter().position(|at| fields[*at] & 31 == 7).unwrap();
    let set = &fields[starts[set]..starts[set + 1] - 3];

    let (input, packets) = large_clip(&f, "0");
    let mut bytes = std::fs::read(&input).unwrap();
    // Splits a packet after `size` bytes: the rest is filler data.
    let filler = |bytes: &mut [u8], packet: &Placed, size: usize| {
        let rest = u32::try_from(packet.size - size - 4).unwrap();
        let at = packet.place + size;
        bytes[at..at + 4].copy_from_slice(&rest.to_be_bytes());
        bytes[at + 4] = 12;
    };
    // The second packet's slice ends early, which a decoding thread finds.
    let (at, size) = (packets[1].place, packets[1].size / 2);
    let length = u32::try_from(size - 4).unwrap().to_be_bytes();
    bytes[at..at + 4].copy_from_slice(&length);
    filler(&mut bytes, &packets[1], size);
    std::fs::write(&input, &bytes).unwrap();
    assert!(f.listing_refusal(&input).contains("stopped at packet 2:"));
    // The third holds only the parameter set.
    let at = packets[2].place;
    let length = u32::try_from(set.len()).unwrap().to_be_bytes();
    bytes[at..at + 4].copy_from_slice(&length);
    bytes[at + 4..at + 4 + set.len()].copy_from_slice(set);
    filler(&mut bytes, &packets[2], 4 + set.len());
    std::fs::write(&input, &bytes).unwrap();
    for _ in 0..8 {
        let message = f.listing_refusal(&input);
        assert!(message.contains("stopped at packet 2:"), "{message}");
    }
}

/// FFmpeg fills the time to a frame that one damaged composition offset puts
/// seconds late. An offset of more than 30 hours makes it lose the times of
/// the whole track, and then no gap may be filled.
#[test]
fn a_damaged_offset_never_fills_more_than_the_pinned_ffmpeg() {
    let Some(f) = fixture("damaged-offset") else {
        return;
    };
    let input = even_clip(
        &f,
        "damaged.mp4",
        &["-an", "-bf", "2", "-movflags", "frag_keyframe"],
    );
    let whole = std::fs::read(&input).unwrap();
    // The composition offset of the first fragment's third sample, after a
    // data offset, the first sample's flags and two fields a sample
    // (ISO/IEC 14496-12 8.8.8).
    let run = whole.windows(4).position(|w| w == b"trun").unwrap() + 4;
    assert_eq!(whole[run..run + 4], [0, 0, 0x0a, 0x05]);
    let offset = run + 16 + 2 * 8 + 4;
    let damaged = |ticks: u32| {
        let mut bytes = whole.clone();
        bytes[offset..offset + 4].copy_from_slice(&ticks.to_be_bytes());
        std::fs::write(&input, bytes).unwrap();
    };
    damaged(12_800 * 10);
    let filled = same_raw_frames(&f, &input, &[], &[]);
    assert!(filled > 200, "{filled}");
    damaged(12_800 * 31 * 3600);
    assert_eq!(same_raw_frames(&f, &input, &[], &[]), 50);
}

/// A destination that is refused while the last frame repeats fails the
/// command: FFmpeg must not start it again after images are written.
#[cfg(unix)]
#[test]
fn a_refusal_while_the_last_frame_repeats_starts_no_fallback() {
    let Some(f) = fixture("refused-tail") else {
        return;
    };
    let input = f.dir.join("tail.mkv");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=0.8")
            .args(["-vf", "settb=1/1000,setpts='N*40+gt(N,15)*(N-15)*160'"])
            .args(["-fps_mode", "passthrough", "-enc_time_base", "1/1000"])
            .args(["-c:v", "libx264", "-threads", "1", "-bf", "0"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&input),
    );
    let frames = same_raw_frames(&f, &input, &[], &[]);
    // The last frame starts at 1.4 seconds, as the 36th.
    assert!(frames > 36, "{frames}");
    images_before_a_link(&f, &input, frames, &[]);
}

/// Writes `input` as images with a link where the `refused` one belongs, and
/// checks that the images before it are there and that no fallback started.
#[cfg(unix)]
fn images_before_a_link(f: &Fixture, input: &Path, refused: usize, args: &[&str]) {
    use std::os::unix::fs::PermissionsExt as _;
    let marker = f.dir.join("fallback-ran");
    let fallback = f.dir.join("ffmpeg");
    std::fs::write(
        &fallback,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
    let images = f.dir.join("images");
    let _ = std::fs::remove_dir_all(&images);
    std::fs::create_dir(&images).unwrap();
    std::fs::write(images.join("kept"), b"kept").unwrap();
    std::os::unix::fs::symlink("kept", images.join(format!("{refused}.png"))).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i"])
        .arg(input)
        .args(args)
        .arg(images.join("%d.png"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .env("COREAV_FALLBACK", &fallback)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
    assert!(images.join(format!("{}.png", refused - 1)).exists());
    assert!(!marker.exists(), "{args:?}");
    assert_eq!(std::fs::read(images.join("kept")).unwrap(), b"kept");
}

/// Nor may FFmpeg start when the refused image still waits as a damaged packet
/// ends the video.
#[cfg(unix)]
#[test]
fn a_refusal_behind_a_damaged_packet_starts_no_fallback() {
    let Some(f) = fixture("refused-damaged") else {
        return;
    };
    let (input, packets) = large_clip(&f, "0");
    let mut bytes = std::fs::read(&input).unwrap();
    bytes[packets[3].place] = 0x7f;
    std::fs::write(&input, bytes).unwrap();
    for args in [&[][..], &["-threads", "1"], &["-threads", "8"]] {
        images_before_a_link(&f, &input, 3, args);
    }
}

/// A `-t` of no whole tick limits nothing when FFmpeg chooses frames, and
/// after `-i` still ends the output after one frame.
#[test]
fn very_short_windows_choose_the_pinned_ffmpegs_frames() {
    let Some(f) = fixture("short-windows") else {
        return;
    };
    for name in ["even.mp4", "even.mkv"] {
        let input = even_clip(&f, name, &["-an"]);
        for limit in ["0.0001", "0.0004", "0.001", "0.02", "0.04"] {
            let count = same_raw_frames(&f, &input, &[], &["-t", limit]);
            assert_eq!(count, 1, "{name} -t {limit}");
            same_raw_frames(&f, &input, &["-t", limit], &[]);
            same_raw_frames(&f, &input, &["-ss", limit], &[]);
            same_raw_frames(&f, &input, &[], &["-ss", limit]);
            same_raw_frames(&f, &input, &["-ss", "0.5"], &["-t", limit]);
            let y4m = |command: &mut Command, output: &str| {
                let output = f.dir.join(output);
                command.arg("-i").arg(&input).args(["-t", limit]);
                checked(command.arg(&output));
                f.decode(output.to_str().unwrap(), "yuv420p")
            };
            let reference = y4m(
                Command::new(f.oracle.ffmpeg()).args(["-v", "error", "-y"]),
                "reference.y4m",
            );
            let native = y4m(
                Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["--strict-safe", "ffmpeg", "-y"])
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
                "native.y4m",
            );
            assert_eq!(native.len(), 64 * 48 * 3 / 2, "{name} -t {limit}");
            assert!(native == reference, "{name} -t {limit}");
        }
    }
}

/// FFmpeg reads both times to whole microseconds and stops before it writes
/// anything when `-to` is then no later than `-ss`, unless `-t` is given too.
#[test]
fn a_window_that_ends_by_its_start_writes_nothing_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("empty-windows") else {
        return;
    };
    let outputs: [&[&str]; 6] = [
        &["-f", "rawvideo", "kept.yuv"],
        &["-pix_fmt", "rgb24", "-f", "rawvideo", "kept.rgb"],
        &["kept.y4m"],
        &["-frames:v", "1", "kept.png"],
        &["-frames:v", "1", "kept.bmp"],
        &["-c", "copy", "kept.mp4"],
    ];
    let empty: [&[&str]; 4] = [
        &["-to", "0"],
        &["-ss", "1", "-to", "1"],
        &["-ss", "1", "-to", "0.5"],
        &["-ss", "1", "-to", "1.0000009"],
    ];
    for name in ["even.mp4", "even.mkv"] {
        let input = even_clip(&f, name, &["-an"]);
        for window in empty {
            for output in outputs {
                let kept = f.dir.join(output.last().unwrap());
                let copy = output.contains(&"copy");
                for before in [true, false] {
                    if copy && (before || name == "even.mkv") {
                        continue;
                    }
                    let run = |command: &mut Command| {
                        std::fs::write(&kept, "kept").unwrap();
                        let (first, second) = if before {
                            (window, &[][..])
                        } else {
                            (&[][..], window)
                        };
                        let ended = command
                            .current_dir(&f.dir)
                            .args(["-v", "error", "-y"])
                            .args(first)
                            .arg("-i")
                            .arg(&input)
                            .args(second)
                            .args(output)
                            .output()
                            .unwrap();
                        assert!(std::fs::read(&kept).unwrap() == b"kept", "{command:?}");
                        ended
                    };
                    let reference = run(&mut Command::new(f.oracle.ffmpeg()));
                    assert_eq!(reference.status.code(), Some(234), "{reference:?}");
                    let native = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
                        .arg("ffmpeg")
                        .env("COREAV_FALLBACK", f.dir.join("must-not-run")));
                    assert_eq!(
                        native.status.code(),
                        Some(2),
                        "{window:?} {output:?} {native:?}"
                    );
                }
            }
        }
        for window in [
            &["-ss", "1", "-to", "1.000001"][..],
            &["-ss", "1", "-to", "1", "-t", "0.5"],
            &["-to", "0", "-t", "0.5"],
        ] {
            assert!(same_raw_frames(&f, &input, window, &[]) > 0);
            assert!(same_raw_frames(&f, &input, &[], window) > 0);
        }
    }
}

/// The window is read before the output's options can send the command to the
/// fallback, here a duration that is no whole number of samples.
#[test]
fn an_empty_window_beside_a_part_of_a_sample_runs_no_ffmpeg() {
    let Some(f) = fixture("empty-window-pcm") else {
        return;
    };
    let mut tone = Command::new(f.oracle.ffmpeg());
    tone.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("sine=frequency=440:sample_rate=48000:duration=2")
        .args(["-c:a", "flac", "-strict", "-2"])
        .arg(f.dir.join("tone.mp4"));
    checked(&mut tone);
    let kept = f.dir.join("kept.wav");
    let run = |command: &mut Command| {
        std::fs::write(&kept, "kept").unwrap();
        let ended = command
            .current_dir(&f.dir)
            .args(["-v", "error", "-y", "-to", "0", "-i", "tone.mp4"])
            .args(["-t", "0.000001", "kept.wav"])
            .output()
            .unwrap();
        assert!(std::fs::read(&kept).unwrap() == b"kept", "{command:?}");
        ended.status.code()
    };
    let oracle = f.oracle.ffmpeg();
    assert_eq!(run(&mut Command::new(oracle)), Some(234));
    let native = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffmpeg")
        .env("COREAV_FALLBACK", oracle));
    assert_eq!(native, Some(2));
}

/// An H.264 stream that states one frame a second, but whose frames are
/// closer together before a long gap: the gap is filled at the stated rate.
#[test]
fn a_low_stated_rate_limits_the_repeats_as_in_the_pinned_ffmpeg() {
    let Some(f) = fixture("stated-rate") else {
        return;
    };
    let input = f.dir.join("stated.mp4");
    let times = "N*40+mod(N*7,11)*5+eq(N,19)*600000";
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=0.8")
            .args(["-vf", &format!("settb=1/1000,setpts='{times}'")])
            .args(["-fps_mode", "passthrough", "-enc_time_base", "1/1000"])
            .args(["-c:v", "libx264", "-threads", "1", "-bf", "0"])
            .args(["-pix_fmt", "yuv420p"])
            .args(["-bsf:v", "h264_metadata=tick_rate=2"])
            .arg(&input),
    );
    let count = same_raw_frames(&f, &input, &[], &[]);
    assert!((600..1300).contains(&count), "{count}");
}

/// Matroska need not state how long a frame lasts. `-r` on evenly timed
/// frames keeps FFmpeg's choice of them.
#[test]
fn matroska_without_a_frame_duration_drops_the_pinned_ffmpegs_frames() {
    let Some(f) = fixture("no-duration") else {
        return;
    };
    let input = even_clip(&f, "even.mkv", &["-an"]);
    let mut bytes = std::fs::read(&input).unwrap();
    // DefaultDuration, four bytes long, becomes a Void element.
    let at = bytes
        .windows(4)
        .position(|w| w == [0x23, 0xE3, 0x83, 0x84])
        .unwrap();
    bytes[at..at + 2].copy_from_slice(&[0xEC, 0x86]);
    std::fs::write(&input, bytes).unwrap();
    for rate in ["1", "5", "10", "12.5"] {
        same_raw_frames(&f, &input, &[], &["-r", rate]);
    }
    assert_eq!(same_raw_frames(&f, &input, &[], &[]), 50);
}

#[test]
fn images_repeat_held_frames_as_the_pinned_ffmpeg_does() {
    let Some(mut f) = fixture("held-images") else {
        return;
    };
    f.input = uneven_clips(&f).swap_remove(0);
    let count = |pattern: &str| {
        (1..)
            .take_while(|n| f.dir.join(pattern.replace("%d", &n.to_string())).exists())
            .count()
    };
    for encoder in ["png", "bmp"] {
        let reference = format!("reference%d.{encoder}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .arg(f.dir.join(&reference)),
        );
        let native = format!("native%d.{encoder}");
        f.success(&[], &native);
        assert!(count(&reference) > 40);
        assert_eq!(count(&native), count(&reference), "{encoder}");
        let image = |n: &str| std::fs::read(f.dir.join(native.replace("%d", n))).unwrap();
        assert_eq!(image("5"), image("6"));
    }
}

/// The files that `ffmpeg -threads THREADS` writes for `input`, by name, with
/// standard output, the exit status and the messages. Without a count the
/// host's is used.
fn written(
    f: &Fixture,
    threads: Option<&str>,
    input: &Path,
    args: &[&str],
) -> (Output, Vec<(String, Vec<u8>)>) {
    written_beside(f, threads, input, args, |_| ())
}

/// [`written`] in a directory that `prepare` was given.
fn written_beside(
    f: &Fixture,
    threads: Option<&str>,
    input: &Path,
    args: &[&str],
    prepare: impl Fn(&Path),
) -> (Output, Vec<(String, Vec<u8>)>) {
    let dir = f.dir.join("written");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    prepare(&dir);
    let output = (f.native("ffmpeg").arg("-i").arg(input))
        .args(threads.iter().flat_map(|n| ["-threads", n]))
        .args(args)
        .current_dir(&dir)
        .output()
        .unwrap();
    let mut files: Vec<_> = (std::fs::read_dir(&dir).unwrap())
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect();
    files.sort();
    (output, files)
}

/// Images made on several threads are those of one, in the same order, also
/// where a held frame is written again and where a damaged packet ends them.
#[test]
fn images_are_the_same_at_every_thread_count() {
    let Some(f) = fixture("image-threads") else {
        return;
    };
    let held = uneven_clips(&f).swap_remove(0);
    let (damaged, packets) = large_clip(&f, "0");
    let mut bytes = std::fs::read(&damaged).unwrap();
    bytes[packets[7].place] = 0x7f;
    std::fs::write(&damaged, bytes).unwrap();
    let colours = ["-f", "rawvideo", "-pix_fmt"];
    for (input, code, images) in [(&held, 0, 127), (&damaged, 1, 7)] {
        for args in [
            &["%d.png"][..],
            &["%d.bmp"],
            &["-update", "1", "last.png"],
            &["-frames:v", "5", "%d.png"],
            &[colours[0], colours[1], colours[2], "rgb24", "-"],
            &[colours[0], colours[1], colours[2], "bgr24", "-"],
            &["-f", "rawvideo", "-"],
        ] {
            let case = format!("{} {args:?}", input.display());
            let one = written(&f, Some("1"), input, args);
            let limited = args.contains(&"-frames:v");
            assert_eq!(
                one.0.status.code(),
                Some(if limited { 0 } else { code }),
                "{case}: {}",
                String::from_utf8_lossy(&one.0.stderr)
            );
            match args[0] {
                "%d.png" | "%d.bmp" => assert_eq!(one.1.len(), images, "{case}"),
                "-frames:v" => assert_eq!(one.1.len(), 5, "{case}"),
                "-update" => assert_eq!(one.1.len(), 1, "{case}"),
                _ => assert!(!one.0.stdout.is_empty(), "{case}"),
            }
            for threads in [None, Some("2"), Some("40")] {
                let several = written(&f, threads, input, args);
                assert!(several == one, "{case}, -threads {threads:?}");
            }
        }
    }
}

/// An image that can't be written and a reader that goes away end the command
/// after the same images at every thread count, and leave no later one.
#[cfg(unix)]
#[test]
fn a_failed_write_ends_the_output_as_on_one_thread() {
    use std::io::Read as _;
    let Some(f) = fixture("failed-write") else {
        return;
    };
    let held = uneven_clips(&f).swap_remove(0);
    for kind in ["bmp", "png"] {
        let link = |dir: &Path| {
            std::fs::write(dir.join("kept"), b"kept").unwrap();
            std::os::unix::fs::symlink("kept", dir.join(format!("5.{kind}"))).unwrap();
        };
        let name = format!("%d.{kind}");
        let write = |threads| written_beside(&f, threads, &held, &["-y", &name], link);
        let one = write(Some("1"));
        assert_eq!(one.0.status.code(), Some(1), "{kind}: {:?}", one.0);
        let names: Vec<_> = one.1.iter().map(|(name, _)| name.as_str()).collect();
        let image = |n: u32| format!("{n}.{kind}");
        let expected = [1, 2, 3, 4, 5].map(image);
        assert_eq!(names[..5], expected, "{kind}");
        assert_eq!(names[5..], ["kept"], "{kind}");
        for threads in [None, Some("2"), Some("40")] {
            assert!(write(threads) == one, "{kind}, -threads {threads:?}");
        }
    }
    // Small pictures have no output thread.
    let large = f.dir.join("large.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1920x1080:r=25",
            ])
            .args(["-frames:v", "6", "-c:v", "libx264", "-preset", "ultrafast"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&large),
    );
    for format in ["yuv420p", "rgb24"] {
        let write = |threads: &[&str]| {
            let output = (f.native("ffmpeg").arg("-i").arg(&large))
                .args(threads)
                .args(["-f", "rawvideo", "-pix_fmt", format, "-"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{format}: {output:?}");
            output.stdout
        };
        assert!(write(&[]) == write(&["-threads", "1"]), "{format}");
        for threads in [&[][..], &["-threads", "1"], &["-threads", "4"]] {
            let mut child = (f.native("ffmpeg").arg("-i").arg(&large))
                .args(threads)
                .args(["-f", "rawvideo", "-pix_fmt", format, "-"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut reader = child.stdout.take().unwrap();
            reader.read_exact(&mut [0]).unwrap();
            drop(reader);
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(141), "{format} {threads:?}");
            assert!(output.stderr.is_empty(), "{format} {threads:?}");
        }
    }
}

/// Constant video that starts after its audio: the first frame fills the
/// time before it.
#[test]
fn y4m_repeats_a_late_first_frame_as_the_pinned_ffmpeg_does() {
    let Some(mut f) = fixture("late-y4m") else {
        return;
    };
    f.input = uneven_clips(&f).swap_remove(5);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .arg(f.dir.join("reference.y4m")),
    );
    f.success(&[], "native.y4m");
    let samples = f.decode("native.y4m", "yuv420p");
    assert_eq!(samples.len(), 28 * 64 * 48 * 3 / 2);
    assert!(samples == f.decode("reference.y4m", "yuv420p"));
}

/// How far a colour value may be from the pinned FFmpeg's. Its fixed-point
/// conversions round differently on each processor, CoreAV's rounds to
/// nearest everywhere (`docs/design/frame-output.md`). Another matrix, range
/// or chroma place moves values much further.
const COLOUR_ROUNDING: u8 = 4;

/// Two slow waves of colour, so that every matrix, range and chroma place
/// gives other values.
fn colour_clip(f: &Fixture, name: &str, size: &str, options: &[&str]) -> PathBuf {
    let path = f.dir.join(name);
    let waves = "format=yuv444p,geq=lum='128+60*sin((X+3*N)/3.1+Y/7)'\
                 :cb='128+50*sin(X/5.3+Y/2.7+N)':cr='128+50*cos(X/2.9-Y/6.1+N)'";
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!(
                "nullsrc=size={size}:rate=5:duration=0.8,{waves},setparams=range=tv"
            ))
            .args(["-c:v", "libx264", "-qp", "8", "-threads", "1"])
            .args(["-pix_fmt", "yuv420p"])
            .args(options)
            .arg(&path),
    );
    path
}

/// The largest difference between two pictures of the same size.
fn furthest(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap()
}

/// Raw `rgb24` and `bgr24` of the fixture's input, compared with its PNG
/// files byte for byte and with the pinned FFmpeg's raw output.
fn check_raw_colours(f: &Fixture, options: &[&str], frames: usize) -> Vec<u8> {
    let raw = |format: &str| {
        let with = [&["-f", "rawvideo", "-pix_fmt", format], options].concat();
        let reference = checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .args(&with)
                .arg("-"),
        );
        let native = f.success(&with, "-");
        let far = furthest(&native, &reference);
        assert!(
            far <= COLOUR_ROUNDING,
            "{} {with:?}: {far}",
            f.input.display()
        );
        native
    };
    let (rgb, bgr) = (raw("rgb24"), raw("bgr24"));
    assert_eq!(rgb.len(), 64 * 48 * 3 * frames);
    let swapped: Vec<u8> = (bgr.chunks_exact(3).flat_map(|p| [p[2], p[1], p[0]])).collect();
    assert!(rgb == swapped);
    let images = f.input.file_stem().unwrap().to_str().unwrap();
    let images = format!("{images}{}-%d.png", options.concat());
    let cut: Vec<&str> = match options.iter().position(|o| *o == "-s") {
        Some(at) => [&options[..at], &options[at + 2..]].concat(),
        None => options.to_vec(),
    };
    f.success(&cut, &images);
    assert!(rgb == f.decode(&images, "rgb24"), "{images}");
    rgb
}

#[test]
fn raw_colours_are_the_png_pixels_for_every_matrix_and_range() {
    let Some(mut f) = fixture("raw-colours") else {
        return;
    };
    let mut pictures = Vec::new();
    for matrix in ["", "smpte170m", "bt709", "bt2020nc", "smpte240m", "fcc"] {
        for range in ["", "tv", "pc"] {
            let mut tags = Vec::new();
            if !matrix.is_empty() {
                tags.extend(["-colorspace", matrix]);
            }
            if !range.is_empty() {
                tags.extend(["-color_range", range]);
            }
            f.input = colour_clip(&f, &format!("{matrix}-{range}.mp4"), "64x48", &tags);
            pictures.push(((matrix, range), check_raw_colours(&f, &[], 4)));
        }
    }
    let of = |matrix, range| &pictures.iter().find(|p| p.0 == (matrix, range)).unwrap().1;
    assert!(of("", "") == of("smpte170m", "tv"));
    assert!(furthest(of("smpte170m", "tv"), of("bt709", "tv")) > 2 * COLOUR_ROUNDING);
    assert!(furthest(of("bt709", "tv"), of("bt709", "pc")) > 2 * COLOUR_ROUNDING);
}

#[test]
fn raw_colours_leave_other_matrices_to_the_fallback() {
    let Some(mut f) = fixture("raw-colour-matrices") else {
        return;
    };
    let plain = f.input.clone();
    f.input = f.dir.join("tagged.mp4");
    for matrix in [0, 3, 8, 10, 11, 12, 13, 14] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&plain)
                .args(["-c", "copy", "-bsf:v"])
                .arg(format!("h264_metadata=matrix_coefficients={matrix}"))
                .arg(&f.input),
        );
        let raw = ["-f", "rawvideo", "-pix_fmt", "rgb24"];
        let refused = f.coreav(&raw, "-");
        assert_eq!(refused.status.code(), Some(4), "{matrix}");
        assert!(refused.stdout.is_empty(), "{matrix}");
        let reference = Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(raw)
            .arg("-")
            .output()
            .unwrap();
        // It converts these two in ways that CoreAV doesn't follow.
        let converts = matches!(matrix, 0 | 3);
        assert_eq!(reference.status.success(), converts, "{matrix}");
        f.success(&["-f", "rawvideo"], "-");
        f.success(&["-frames:v", "1"], &format!("{matrix}.png"));
    }
}

#[test]
fn raw_colours_keep_the_pinned_ffmpegs_frames_size_and_turn() {
    let Some(mut f) = fixture("raw-colour-frames") else {
        return;
    };
    check_raw_colours(&f, &[], 10);
    check_raw_colours(&f, &["-s", "64x48"], 10);
    check_raw_colours(&f, &["-ss", "0.4", "-t", "0.6"], 3);
    check_raw_colours(&f, &["-frames:v", "2", "-s", "64x48"], 2);
    let turned = f.dir.join("turned.mp4");
    let upright = colour_clip(&f, "upright.mp4", "64x48", &[]);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-display_rotation:v:0", "90", "-i"])
            .arg(upright)
            .args(["-c", "copy"])
            .arg(&turned),
    );
    f.input = turned;
    check_raw_colours(&f, &["-s", "48x64"], 4);
    let stored = f.coreav(
        &["-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "64x48"],
        "stored.rgb",
    );
    assert_eq!(stored.status.code(), Some(4));
    assert!(!f.dir.join("stored.rgb").exists());
}

/// FFmpeg repeats chroma samples at even heights and interpolates them at odd
/// ones, where an odd width also interpolates between columns. The fewer
/// chroma samples an axis has, the fewer of them each pixel is made from.
#[test]
fn colours_at_odd_sizes_place_chroma_as_the_pinned_ffmpeg_does() {
    use coreav_frame::{Chroma, ChromaUpsampling, ColorInfo, Filter, Picture, PixelFormat};
    let Some(f) = fixture("odd-colours") else {
        return;
    };
    for (chroma, name) in [
        (Chroma::Cs420, "yuv420p"),
        (Chroma::Cs422, "yuv422p"),
        (Chroma::Cs444, "yuv444p"),
    ] {
        let small = (1..=13).flat_map(|width| (1..=13).map(move |height| (width, height)));
        let larger = [(64, 48), (64, 47), (65, 48), (63, 47), (17, 33), (18, 17)];
        for (width, height) in small.chain(larger) {
            let mut picture =
                Picture::zeroed(width, height, PixelFormat::Yuv { chroma, depth: 8 }).unwrap();
            for plane in 0..3 {
                for y in 0..picture.plane_rows(plane).unwrap().0 {
                    let row = picture.row_mut(plane, y).unwrap();
                    for (x, value) in row.iter_mut().enumerate() {
                        *value = (64 + (x * 37 + y * 53 + plane * 29) % 128) as u8;
                    }
                }
            }
            let mut samples = Vec::new();
            picture.write_packed(&mut samples).unwrap();
            std::fs::write(f.dir.join("samples.yuv"), samples).unwrap();
            let reference = checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-f", "rawvideo", "-pix_fmt", name])
                    .args(["-s", &format!("{width}x{height}"), "-i"])
                    .arg(f.dir.join("samples.yuv"))
                    .args(["-pix_fmt", "rgb24", "-f", "rawvideo", "-"]),
            );
            let mut native = Vec::new();
            picture
                .resize_to_rgb(
                    width,
                    height,
                    Filter::Bicubic,
                    &ColorInfo::default(),
                    ChromaUpsampling::FfmpegCompatible,
                )
                .unwrap()
                .write_packed(&mut native)
                .unwrap();
            // The pinned FFmpeg for arm64 leaves the last column black at an
            // odd width and an even height.
            let last =
                usize::from(cfg!(target_arch = "aarch64") && width % 2 != 0 && height % 2 == 0);
            let stride = width as usize * 3;
            for (a, b) in native.chunks(stride).zip(reference.chunks(stride)) {
                let seen = stride - 3 * last;
                if seen > 0 {
                    let far = furthest(&a[..seen], &b[..seen]);
                    assert!(far <= COLOUR_ROUNDING, "{name} {width}x{height}: {far}");
                }
            }
            assert_eq!(native.len(), reference.len());
        }
    }
}

/// Runs `ffmpeg -i` on the fixture's input, with the pinned FFmpeg as the
/// fallback if `fallback`.
fn piped(f: &Fixture, args: &[&str], fallback: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.args(["ffmpeg", "-v", "error", "-i"]).arg(&f.input);
    command.args(args).arg("-").env_remove("COREAV_STRICT_SAFE");
    let none = f.dir.join("must-not-run");
    let program = if fallback { f.oracle.ffmpeg() } else { &none };
    command.env("COREAV_FALLBACK", program).output().unwrap()
}

/// The pinned FFmpeg's bytes for `args`, which CoreAV leaves to it before
/// any output.
fn check_left_to_ffmpeg(f: &Fixture, args: &[&str]) {
    let input = f.input.display();
    let refused = piped(f, args, false);
    assert!(!refused.status.success(), "{input} {args:?}");
    assert!(refused.stdout.is_empty(), "{input} {args:?}");
    let reference = checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&f.input)
            .args(args)
            .arg("-"),
    );
    let output = piped(f, args, true);
    assert!(output.status.success(), "{input} {args:?}");
    assert!(output.stdout == reference, "{input} {args:?}");
}

#[test]
fn raw_colours_at_other_angles_are_left_to_the_fallback() {
    let Some(mut f) = fixture("raw-colour-angles") else {
        return;
    };
    let plain = f.input.clone();
    let rgb = ["-f", "rawvideo", "-pix_fmt", "rgb24"];
    let copy = |options: &[&str], name: &str, last: &[&str]| {
        let path = f.dir.join(name);
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(options)
                .arg("-i")
                .arg(&plain)
                .args(["-c", "copy"])
                .args(last)
                .arg(&path),
        );
        path
    };
    let mut inputs = Vec::new();
    for (name, options) in [
        ("45", &["-display_rotation:v:0", "45"][..]),
        ("2", &["-display_rotation:v:0", "2"]),
        (
            "45h",
            &["-display_rotation:v:0", "45", "-display_hflip:v:0"],
        ),
    ] {
        for container in ["mp4", "mkv"] {
            inputs.push(copy(options, &format!("{name}.{container}"), &[]));
        }
    }
    for (name, message) in [
        ("sei-45", "rotate=45"),
        ("sei-2h", "rotate=2:flip=horizontal"),
    ] {
        let filter = format!("h264_metadata=display_orientation=insert:{message}");
        inputs.push(copy(&[], &format!("{name}.mp4"), &["-bsf:v", &filter]));
    }
    // The movie's own matrix applies after the track's.
    let angle = [46_341, 46_341, -46_341, 46_341];
    let movie = std::fs::read(&plain).unwrap();
    let movie = placed(&movie, matrix(TURN_90), matrix(angle));
    inputs.push(f.dir.join("movie.mp4"));
    std::fs::write(inputs.last().unwrap(), movie).unwrap();
    for input in inputs {
        f.input = input;
        check_left_to_ffmpeg(&f, &rgb);
        let y4m = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg", "-y", "-i"])
            .arg(&f.input)
            .arg(f.dir.join("angle.y4m"))
            .output()
            .unwrap();
        let expected = if f.input.ends_with("movie.mp4") { 4 } else { 0 };
        assert_eq!(y4m.status.code(), Some(expected), "{}", f.input.display());
        // The samples as they are stored need no turn.
        let stored = [&rgb[..], &["-frames:v", "1"]].concat();
        let native = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg", "-noautorotate", "-i"])
            .arg(&f.input)
            .args(&stored)
            .arg("-")
            .output()
            .unwrap();
        assert!(native.status.success(), "{}", f.input.display());
        assert_eq!(native.stdout.len(), 64 * 48 * 3);
    }
}

#[test]
fn raw_video_that_changes_size_is_left_to_the_fallback() {
    let Some(mut f) = fixture("raw-size-changes") else {
        return;
    };
    let join = |encoder: &[&str], container: &str, copy: &[&str]| {
        let mut list = String::new();
        for (name, size) in [("a", "64x48"), ("b", "96x64")] {
            let part = f.dir.join(format!("{name}.{container}"));
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                    .arg(format!("testsrc2=size={size}:rate=5:duration=0.6"))
                    .args(encoder)
                    .args(["-pix_fmt", "yuv420p"])
                    .arg(&part),
            );
            list += &format!("file '{}'\n", part.display());
        }
        std::fs::write(f.dir.join("list"), list).unwrap();
        let path = f.dir.join(format!("{}-joined.{container}", encoder[1]));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
                .arg(f.dir.join("list"))
                .args(["-c", "copy"])
                .args(copy)
                .arg(&path),
        );
        path
    };
    let x264 = ["-c:v", "libx264", "-threads", "1", "-bf", "0"];
    let annex_b = ["-bsf:v", "h264_mp4toannexb"];
    let mut inputs = vec![join(&x264, "mp4", &[]), join(&x264, "mkv", &annex_b)];
    // Here only the pictures after the change state their size themselves.
    let run = |args: &[&str]| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&f.dir),
        )
    };
    run(&["-i", "b.mp4", "-c", "copy", "-bsf:v", annex_b[1], "b.h264"]);
    run(&["-r", "5", "-i", "b.h264", "-c", "copy", "own.mp4"]);
    std::fs::write(f.dir.join("list"), "file 'a.mp4'\nfile 'own.mp4'\n").unwrap();
    let list = ["-f", "concat", "-auto_convert", "0", "-i", "list"];
    run(&[&list[..], &["-c", "copy", "later.mp4"]].concat());
    inputs.push(f.dir.join("later.mp4"));
    if cfg!(any(feature = "native-vp9", feature = "libvpx")) {
        inputs.push(join(&["-c:v", "libvpx-vp9", "-cpu-used", "8"], "webm", &[]));
    }
    if cfg!(any(feature = "native-av1", feature = "dav1d")) {
        inputs.push(join(&["-c:v", "libaom-av1", "-cpu-used", "8"], "webm", &[]));
    }
    for input in inputs {
        f.input = input;
        let shown = f.input.display().to_string();
        for args in [
            &["-f", "rawvideo", "-pix_fmt", "rgb24"][..],
            &["-f", "rawvideo", "-pix_fmt", "bgr24", "-s", "64x48"],
            &["-f", "rawvideo"],
            &["-f", "rawvideo", "-frames:v", "4"],
            &["-f", "rawvideo", "-ss", "0.8"],
        ] {
            check_left_to_ffmpeg(&f, args);
        }
        // Frames before the change don't need FFmpeg.
        let first = f.success(&["-f", "rawvideo", "-frames:v", "3"], "-");
        assert_eq!(first.len(), 64 * 48 * 3 / 2 * 3, "{shown}");
        let first = f.success(&["-f", "rawvideo", "-t", "0.6"], "-");
        assert_eq!(first.len(), 64 * 48 * 3 / 2 * 3, "{shown}");
        let refused = f.coreav(&[], "whole.y4m");
        assert_eq!(refused.status.code(), Some(4), "{shown}");
        assert!(!f.dir.join("whole.y4m").exists());
    }
}

/// With `-ss` before `-i` FFmpeg starts at a keyframe, and takes its size.
#[test]
fn an_input_seek_past_a_size_change_stays_native() {
    let Some(f) = fixture("raw-size-seeks") else {
        return;
    };
    let run = |args: &[&str]| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&f.dir),
        )
    };
    let x264 = |frames: &'static str| ["-c:v", "libx264", "-threads", "1", "-bf", frames];
    let other = |name: &'static str| ["-c:v", name, "-cpu-used", "8", "-threads", "1"];
    // FFmpeg looks 3/23 of a second earlier in Matroska with reordered frames.
    let mut inputs = vec![
        ("plain.mp4", x264("0"), "1"),
        ("reordered.mp4", x264("2"), "1"),
        ("plain.mkv", x264("0"), "1"),
        ("reordered.mkv", x264("2"), "1.13"),
    ];
    if cfg!(any(feature = "native-vp9", feature = "libvpx")) {
        inputs.push(("vp9.webm", other("libvpx-vp9"), "1"));
    }
    if cfg!(any(feature = "native-av1", feature = "dav1d")) {
        inputs.push(("av1.webm", other("libaom-av1"), "1"));
    }
    let rgb = ["-pix_fmt", "rgb24"];
    let raw = ["-f", "rawvideo", "-"];
    let native = |before: &[&str], input: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg"])
            .args(before)
            .args(["-i", input])
            .args(args)
            .current_dir(&f.dir)
            .env("COREAV_FALLBACK", f.dir.join("must-not-run"))
            .output()
            .unwrap()
    };
    for (input, encoder, from) in inputs {
        let mut list = String::new();
        for (name, size) in [("a", "64x48"), ("b", "96x64")] {
            let part = format!("{name}-{input}");
            let source = format!("testsrc2=size={size}:rate=10:duration=1");
            let source = ["-f", "lavfi", "-i", &source, "-pix_fmt", "yuv420p"];
            run(&[&source[..], &encoder, &[&part]].concat());
            list += &format!("file '{part}'\n");
        }
        std::fs::write(f.dir.join("list"), list).unwrap();
        run(&["-f", "concat", "-i", "list", "-c", "copy", input]);
        let again = format!("again-{input}");
        let list = std::fs::read_to_string(f.dir.join("list")).unwrap();
        std::fs::write(f.dir.join("list"), format!("{list}file 'a-{input}'\n")).unwrap();
        run(&["-f", "concat", "-i", "list", "-c", "copy", &again]);
        for (before, late, right) in [
            (&[][..], "2.4", true),
            (&["-t", "9"], "2.4", true),
            (&["-t", "2.6"], "2.4", false),
            (&[], "1.4", false),
        ] {
            let args = [&["-ss", late], &raw[..]].concat();
            let output = native(before, &again, &args);
            let reference = run(&[before, &["-i", &again], &args].concat());
            assert_eq!(output.status.success(), right, "{again} {before:?} {late}");
            assert!(output.stdout == reference || !right, "{again} {before:?}");
            assert!(output.stdout.is_empty() || right, "{again} {before:?}");
        }
        for seek in [from, "1.4"] {
            for args in [&raw[..], &["-t", "0.3", "-f", "rawvideo", "-"]] {
                let output = checked_output(native(&["-ss", seek], input, args));
                assert!(!output.is_empty(), "{input} {seek}");
                let reference = run(&[&["-ss", seek, "-i", input], args].concat());
                assert!(output == reference, "{input} {seek} {args:?}");
            }
            let output = checked_output(native(&["-ss", seek], input, &[&rgb[..], &raw].concat()));
            let reference = run(&[&["-ss", seek, "-i", input], &rgb[..], &raw].concat());
            assert_eq!(output.len(), reference.len(), "{input} {seek}");
            let near = |(a, b): (&u8, &u8)| a.abs_diff(*b) <= 4;
            assert!(output.iter().zip(&reference).all(near), "{input} {seek}");
            checked_output(native(&["-ss", seek], input, &["-y", "whole.y4m"]));
            let output = std::fs::read(f.dir.join("whole.y4m")).unwrap();
            let reference = run(&["-ss", seek, "-i", input, "-f", "yuv4mpegpipe", "-"]);
            // FFmpeg's header ends with an extension.
            let frames = |y4m: &[u8]| {
                let end = y4m.iter().position(|b| *b == b'\n').unwrap();
                y4m[end..].to_vec()
            };
            assert!(frames(&output) == frames(&reference), "{input} {seek}");
        }
        let earlier = if from == "1" { "0.99" } else { "1.12" };
        for seek in ["0.4", earlier] {
            let refused = native(&["-ss", seek], input, &raw);
            assert_eq!(refused.status.code(), Some(4), "{input} {seek}");
            assert!(refused.stdout.is_empty(), "{input} {seek}");
            // Where the range ends before the change, nothing changes.
            if seek == "0.4" {
                checked_output(native(
                    &["-ss", seek],
                    input,
                    &[&["-t", "0.3"], &raw[..]].concat(),
                ));
            }
        }
    }
    // FFmpeg counts from the file's start, and in a cut file from the first
    // frame shown.
    let cut = ["0.56", "0.58", "0.59", "0.6", "0.62", "0.64", "0.65"];
    let late = ["0.95", "0.99", "1", "1.05"];
    let late_matroska = ["1.05", "1.12", "1.13", "1.2"];
    for (input, output, options, seeks) in [
        ("reordered.mp4", "cut.mp4", ["-ss", "0.35"], &cut[..]),
        (
            "reordered.mp4",
            "late.mp4",
            ["-output_ts_offset", "0.5"],
            &late,
        ),
        (
            "reordered.mkv",
            "late.mkv",
            ["-output_ts_offset", "0.5"],
            &late_matroska,
        ),
    ] {
        if output == "cut.mp4" {
            run(&[&options[..], &["-i", input, "-c", "copy", output]].concat());
        } else {
            run(&[&["-i", input, "-c", "copy"], &options[..], &[output]].concat());
        }
        let mut natively = Vec::new();
        for seek in seeks {
            let reference = run(&[&["-ss", seek, "-i", output], &raw[..]].concat());
            let ours = native(&["-ss", seek], output, &raw);
            // 8 to 10 frames of 64x48 or 96x64.
            let larger = reference.len() > 10 * 64 * 48 * 3 / 2;
            assert_eq!(ours.status.success(), larger, "{output} {seek}");
            assert!(ours.stdout == reference || !larger, "{output} {seek}");
            natively.push(larger);
        }
        assert!(natively.contains(&true) && natively.contains(&false));
    }
}

#[test]
fn raw_colours_of_disagreeing_parameter_sets_are_left_to_the_fallback() {
    let Some(mut f) = fixture("raw-colour-sets") else {
        return;
    };
    let run = |args: &[&str]| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&f.dir),
        )
    };
    // One stream of three frames for each matrix.
    let part = |matrix: u8, id: u8| {
        let ids = format!("sps-id={id}");
        let source = "testsrc2=size=64x48:rate=5:duration=0.6";
        let source = ["-f", "lavfi", "-i", source, "-pix_fmt", "yuv420p"];
        let x264 = ["-c:v", "libx264", "-bf", "0", "-threads", "1"];
        run(&[&source[..], &x264, &["-x264-params", &ids, "plain.h264"]].concat());
        let tags = format!(
            "h264_metadata=matrix_coefficients={matrix}:colour_primaries=1:\
             transfer_characteristics=1:video_full_range_flag=0"
        );
        let copy = ["-i", "plain.h264", "-c", "copy", "-bsf:v", &tags];
        run(&[&copy[..], &["part.h264"]].concat());
        std::fs::read(f.dir.join("part.h264")).unwrap()
    };
    let rgb = ["-f", "rawvideo", "-pix_fmt", "rgb24"];
    let mut inputs = Vec::new();
    for id in [0, 1] {
        let (first, second) = (part(6, 0), part(0, id));
        let start = |at: usize| first[at..].windows(3).position(|code| code == [0, 0, 1]);
        let sequence = start(0).unwrap();
        assert_eq!(first[sequence + 3] & 0x1f, 7);
        let end = sequence + 3 + start(sequence + 3).unwrap();
        // The first stream's parameter set again, before the second's own.
        let both = [&first[..], &first[sequence..end], &second].concat();
        std::fs::write(f.dir.join("both.h264"), both).unwrap();
        for container in ["mp4", "mkv"] {
            let name = format!("{id}.{container}");
            let timed = ["-fflags", "+genpts", "-r", "5", "-i", "both.h264"];
            run(&[&timed[..], &["-c", "copy", &name]].concat());
            inputs.push(f.dir.join(name));
        }
        if id == 1 {
            // Both parameter sets in the decoder's configuration alone.
            let codes = second.windows(4).enumerate();
            let mut codes = codes.filter(|(_, code)| code[..3] == [0, 0, 1]);
            let picture = codes.find(|(_, code)| !matches!(code[3] & 0x1f, 7 | 8));
            let sets = &second[..picture.unwrap().0];
            let both = [sets, &first, &second].concat();
            std::fs::write(f.dir.join("both.h264"), both).unwrap();
            let timed = ["-fflags", "+genpts", "-r", "5", "-i", "both.h264"];
            let strip = ["-c", "copy", "-bsf:v", "filter_units=remove_types=7|8"];
            run(&[&timed[..], &strip, &["record.mp4"]].concat());
            inputs.push(f.dir.join("record.mp4"));
        }
    }
    for input in inputs {
        f.input = input;
        check_left_to_ffmpeg(&f, &rgb);
        let stored = f.success(&["-f", "rawvideo"], "-");
        assert_eq!(stored.len(), 6 * 64 * 48 * 3 / 2);
    }
}

/// Every frame output of `input` from `seek` on, set before it, against the
/// pinned FFmpeg's.
fn check_seek(f: &Fixture, input: &str, seek: &str) {
    let run = |program: &mut Command, args: &[&str]| {
        checked_output(
            program
                .args(["-v", "error", "-y", "-ss", seek, "-i", input])
                .args(args)
                .current_dir(&f.dir)
                .env("COREAV_FALLBACK", f.dir.join("must-not-run"))
                .output()
                .unwrap(),
        )
    };
    let coreav = |args: &[&str]| {
        let mut program = Command::new(env!("CARGO_BIN_EXE_coreav"));
        run(program.args(["--strict-safe", "ffmpeg"]), args)
    };
    let ffmpeg = |args: &[&str]| run(&mut Command::new(f.oracle.ffmpeg()), args);
    let raw = ["-f", "rawvideo", "-"];
    let stored = coreav(&raw);
    assert!(!stored.is_empty(), "{input} {seek}");
    assert!(stored == ffmpeg(&raw), "{input} {seek}");
    let two = [&["-frames:v", "2"], &raw[..]].concat();
    assert!(coreav(&two) == ffmpeg(&two), "{input} {seek}");
    let rgb = [&["-pix_fmt", "rgb24"], &raw[..]].concat();
    let colours = coreav(&rgb);
    let far = furthest(&colours, &ffmpeg(&rgb));
    assert!(far <= COLOUR_ROUNDING, "{input} {seek}: {far}");
    coreav(&["seek.y4m"]);
    assert!(f.decode("seek.y4m", "yuv420p") == stored, "{input} {seek}");
    for kind in ["png", "bmp"] {
        let images = f.dir.join(kind);
        let _ = std::fs::remove_dir_all(&images);
        std::fs::create_dir(&images).unwrap();
        coreav(&[&format!("{kind}/%d.{kind}")]);
        let count = std::fs::read_dir(&images).unwrap().count();
        assert_eq!(
            count,
            colours.len() / (64 * 48 * 3),
            "{input} {seek} {kind}"
        );
        let first = f.decode(&format!("{kind}/1.{kind}"), "rgb24");
        assert!(colours.starts_with(&first), "{input} {seek} {kind}");
        let mut files = Vec::new();
        for number in 1..=count {
            files.extend(std::fs::read(images.join(format!("{number}.{kind}"))).unwrap());
        }
        let piped = coreav(&["-c:v", kind, "-f", "image2pipe", "-"]);
        assert!(piped == files, "{input} {seek} {kind}");
    }
}

/// Without an edit list a keyframe is shown later than its decode time, by
/// which FFmpeg seeks, so frames before it can be shown after the time asked.
#[test]
fn a_seek_writes_no_frame_shown_before_its_keyframe() {
    let Some(f) = fixture("seek-keyframes") else {
        return;
    };
    let fragments = "frag_keyframe+empty_moov+default_base_moof";
    // One segment index for the file, and one for each fragment.
    let index = "dash+delay_moov+frag_keyframe+global_sidx";
    let indexes = "dash+delay_moov+frag_keyframe";
    for (input, frames, open, options) in [
        ("fragments.mp4", "3", "0", ["-movflags", fragments]),
        ("fragments.mov", "3", "0", ["-movflags", fragments]),
        ("unedited.mp4", "3", "0", ["-use_editlist", "0"]),
        ("open.mp4", "3", "1", ["-use_editlist", "0"]),
        ("edited.mp4", "3", "0", ["-use_editlist", "1"]),
        ("in-order.mp4", "0", "0", ["-movflags", fragments]),
        ("index.mp4", "3", "1", ["-movflags", index]),
        ("indexes.mp4", "3", "1", ["-movflags", indexes]),
    ] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=64x48:rate=25:duration=2.4")
                .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "25"])
                .args(["-bf", frames, "-threads", "1", "-x264-params"])
                .arg(format!("open-gop={open}"))
                .args(options)
                .arg(f.dir.join(input)),
        );
        for seek in ["0.5", "0.92", "0.96", "1", "1.5", "1.96"] {
            check_seek(&f, input, seek);
        }
    }
}

/// An index can state times before the keyframes that its fragments start
/// with. FFmpeg counts them from the start of the edit.
#[test]
fn a_seek_reads_the_time_of_a_segment_index_from_the_start_of_the_edit() {
    let Some(f) = fixture("seek-index-time") else {
        return;
    };
    let input = f.dir.join("index.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=2.4")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "25"])
            .args(["-x264-params", "open-gop=1", "-threads", "1", "-movflags"])
            .arg("dash+delay_moov+frag_keyframe+global_sidx")
            .arg(&input),
    );
    let mut bytes = std::fs::read(&input).unwrap();
    // The duration of the first reference (ISO/IEC 14496-12 8.16.3), so that
    // the later fragments start 0.08 seconds before their keyframes.
    let index = bytes.windows(4).position(|w| w == b"sidx").unwrap() + 4;
    let duration = index + 4 + 8 + 16 + 4 + 4;
    assert_eq!(bytes[duration..duration + 4], 12_800_u32.to_be_bytes());
    bytes[duration..duration + 4].copy_from_slice(&11_776_u32.to_be_bytes());
    std::fs::write(&input, bytes).unwrap();
    for seek in ["0.96", "1", "1.9", "1.94", "1.96", "1.98", "2", "2.04"] {
        same_raw_frames(&f, &input, &["-ss", seek], &[]);
    }
}

/// A frame before the keyframe of the seek is left out, however late a damaged
/// composition offset puts it. Offsets after it count from there.
#[test]
fn a_seek_past_a_damaged_offset_keeps_the_pinned_ffmpegs_frames() {
    let Some(f) = fixture("seek-damaged-offset") else {
        return;
    };
    let input = f.dir.join("damaged.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=3")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "25"])
            .args(["-bf", "2", "-threads", "1", "-movflags"])
            .arg("frag_keyframe+empty_moov+default_base_moof")
            .arg(&input),
    );
    let whole = std::fs::read(&input).unwrap();
    let runs: Vec<_> = (0..whole.len() - 4)
        .filter(|at| whole[*at..].starts_with(b"trun"))
        .map(|at| at + 4)
        .collect();
    assert_eq!(runs.len(), 3);
    for (fragment, sample, ticks, seek) in [
        (0, 8, 10_240_u32, "1.2"),
        // At the time of a frame that is written.
        (0, 8, 13_312, "1.2"),
        (1, 8, 10_240, "2.1"),
        (1, 5, 0, "1.2"),
        (2, 5, 3_072, "2.1"),
    ] {
        let run = runs[fragment];
        assert_eq!(whole[run..run + 4], [0, 0, 0x0a, 0x05]);
        // After a data offset, the first sample's flags and two fields a
        // sample (ISO/IEC 14496-12 8.8.8).
        let offset = run + 16 + sample * 8 + 4;
        let mut bytes = whole.clone();
        bytes[offset..offset + 4].copy_from_slice(&ticks.to_be_bytes());
        std::fs::write(&input, bytes).unwrap();
        same_raw_frames(&f, &input, &["-ss", seek], &[]);
    }
    // The first fragment's frames last ten times as long, and its second one
    // has the time of the last frame of the file. That one keeps its own
    // duration.
    let mut bytes = whole.clone();
    let header = whole.windows(4).position(|w| w == b"tfhd").unwrap() + 4;
    assert_eq!(whole[header..header + 4], [0, 2, 0, 0x38]);
    bytes[header + 8..header + 12].copy_from_slice(&5_120_u32.to_be_bytes());
    let offset = runs[0] + 16 + 8 + 4;
    bytes[offset..offset + 4].copy_from_slice(&33_792_u32.to_be_bytes());
    std::fs::write(&input, bytes).unwrap();
    same_raw_frames(&f, &input, &["-ss", "2.1"], &[]);
}

/// The frames left out are still taken from the decoder. Waiting for them in
/// vain costs 5 seconds for every 64 packets.
#[test]
fn a_late_seek_does_not_wait_for_the_frames_it_leaves_out() {
    let Some(f) = fixture("late-seek") else {
        return;
    };
    let input = f.dir.join("long.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=12")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "25"])
            .args(["-threads", "1", "-movflags"])
            .arg("frag_keyframe+empty_moov+default_base_moof")
            .arg(&input),
    );
    let started = std::time::Instant::now();
    same_raw_frames(&f, &input, &["-ss", "10.96"], &[]);
    let taken = started.elapsed();
    assert!(taken < std::time::Duration::from_secs(10), "{taken:?}");
}

/// FFmpeg also seeks for a time of 0, which can be a later keyframe's.
#[test]
fn a_seek_to_0_starts_at_the_pinned_ffmpegs_keyframe() {
    let Some(f) = fixture("seek-0") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=1")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "3"])
            .args(["-x264-params", "open-gop=1", "-threads", "1", "-movflags"])
            .arg("frag_keyframe+empty_moov+default_base_moof")
            .arg(f.dir.join("short.mp4")),
    );
    let frames = |args: &[&str]| {
        let mut program = Command::new(env!("CARGO_BIN_EXE_coreav"));
        let program = program.args(["--strict-safe", "ffmpeg", "-v", "error"]);
        let raw = ["-i", "short.mp4", "-f", "rawvideo", "-"];
        let output = program.args(args).args(raw).current_dir(&f.dir).output();
        checked_output(output.unwrap()).len()
    };
    assert!(frames(&["-ss", "0"]) < frames(&[]));
    for seek in ["0", "0.001", "0.04"] {
        check_seek(&f, "short.mp4", seek);
    }
}

/// Something else than the decode times can decide where FFmpeg starts. The
/// frames then stay those from the time asked on, and raw RGB goes to the
/// fallback where they begin before a keyframe that FFmpeg may start at.
#[test]
fn a_seek_whose_keyframe_is_not_certain_is_left_as_it_was() {
    let Some(f) = fixture("unsure-seeks") else {
        return;
    };
    let run = |args: &[&str]| {
        let mut program = Command::new(f.oracle.ffmpeg());
        let program = program.args(["-v", "error", "-y"]).args(args);
        checked_output(program.current_dir(&f.dir).output().unwrap())
    };
    let coreav = |args: &[&str], fallback: &Path| {
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-v", "error"])
            .args(args)
            .current_dir(&f.dir)
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FALLBACK", fallback)
            .output()
            .unwrap()
    };
    let none = f.dir.join("must-not-run");
    let source = "testsrc2=size=64x48:rate=25:duration=3";
    let source = ["-f", "lavfi", "-i", source];
    let sound = ["-f", "lavfi", "-i", "sine=duration=3", "-c:a", "aac"];
    let x264 = ["-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads", "1"];
    let fragments = ["-movflags", "frag_keyframe+empty_moov+default_base_moof"];
    let video = [&source[..], &x264].concat();
    run(&[&video[..], &["-g", "1", "intra.mp4"]].concat());
    // The edit starts inside a frame, which every frame's time counts from.
    let cut = ["-ss", "1.23", "-i", "intra.mp4", "-c", "copy", "-movflags"];
    run(&[&cut[..], &["frag_keyframe+delay_moov", "cut.mp4"]].concat());
    run(&[
        &source[..],
        &source,
        &["-map", "0:v", "-map", "1:v"],
        &x264,
        &["-g:v:0", "24", "-g:v:1", "20"],
        &fragments,
        &["two.mp4"],
    ]
    .concat());
    let audible = [&source[..], &sound, &x264, &["-g", "25"], &fragments].concat();
    run(&[&audible[..], &["sound.mp4"]].concat());
    // Without a keyframe that is right at once.
    let refresh = ["-g", "25", "-x264-params", "intra-refresh=1"];
    run(&[&video[..], &refresh, &fragments, &["refresh.mp4"]].concat());
    // Without the group of pictures that its first leading picture needs.
    let open = ["-g", "10", "-bf", "3", "-x264-params", "open-gop=1"];
    run(&[&video[..], &open, &["open.mp4"]].concat());
    let cut = ["-ss", "0.44", "-i", "open.mp4", "-c", "copy", "-movflags"];
    run(&[&cut[..], &["frag_keyframe+delay_moov", "leading.mp4"]].concat());
    // FFmpeg reads the fragments that the index names while it opens the file.
    let indexed = "frag_keyframe+empty_moov+default_base_moof+global_sidx";
    let early = ["-g", "10", "-bf", "3", "-movflags", indexed, "early.mp4"];
    run(&[&video[..], &early].concat());
    let raw = ["-f", "rawvideo", "-"];
    let rgb = ["-pix_fmt", "rgb24", "-f", "rawvideo", "-"];
    let seconds = |hundredths: u32| format!("{}.{:02}", hundredths / 100, hundredths % 100);
    for (input, stream, seeks) in [
        ("cut.mp4", "0:v:0", [0, 72, 80]),
        ("two.mp4", "0:v:1", [74, 76, 90]),
    ] {
        for seek in seeks.map(seconds) {
            let args = ["-ss", &seek, "-i", input, "-map", stream];
            let args = [&args[..], &raw].concat();
            let native = checked_output(coreav(&args, &none));
            assert!(native == run(&args), "{input} {seek}");
        }
    }
    for (input, seek) in [
        ("sound.mp4", "1.04"),
        ("refresh.mp4", "0.96"),
        ("early.mp4", "0.34"),
        ("leading.mp4", "1.04"),
    ] {
        let seek = ["-ss", seek, "-i", input];
        let args = [&seek[..], &rgb].concat();
        assert_eq!(coreav(&args, &none).status.code(), Some(4), "{input}");
        let fallback = checked_output(coreav(&args, f.oracle.ffmpeg()));
        assert!(fallback == run(&args), "{input}");
        checked_output(coreav(&[&seek[..], &raw].concat(), &none));
    }
    let nothing = ["-ss", "0.97", "-i", "refresh.mp4", "-t", "0.01"];
    let nothing = coreav(&[&nothing[..], &["none.y4m"]].concat(), &none);
    assert_eq!(nothing.status.code(), Some(4));
}

/// The first frame after the seek is shown when `-t` has passed. Its header is
/// written all the same.
#[test]
fn yuv4mpeg_without_a_frame_in_time_has_the_pinned_ffmpegs_header() {
    let Some(f) = fixture("y4m-header") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=2")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "25"])
            .args(["-bf", "3", "-threads", "1", "-movflags"])
            .arg("frag_keyframe+empty_moov+default_base_moof")
            .arg(f.dir.join("in.mp4")),
    );
    let run = |program: &mut Command, output: &str| {
        let args = ["-v", "error", "-ss", "0.96", "-i", "in.mp4", "-t", "0.04"];
        checked(program.args(args).arg(output).current_dir(&f.dir));
        std::fs::read_to_string(f.dir.join(output)).unwrap()
    };
    let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
    let native = run(coreav.args(["--strict-safe", "ffmpeg"]), "coreav.y4m");
    let reference = run(&mut Command::new(f.oracle.ffmpeg()), "ffmpeg.y4m");
    // FFmpeg repeats the chroma layout in an extension.
    assert_eq!(native, reference.replace(" XYSCSS=420MPEG2", ""));
    assert!(native.starts_with("YUV4MPEG2 W64 H48 F25:1 "), "{native}");
    // FFmpeg fails when `-to` ends the output where it starts.
    for program in [Path::new(env!("CARGO_BIN_EXE_coreav")), f.oracle.ffmpeg()] {
        let native = program != f.oracle.ffmpeg();
        let status = Command::new(program)
            .args(["--strict-safe", "ffmpeg"].iter().filter(|_| native))
            .args(["-v", "error", "-ss", "0.96", "-i", "in.mp4", "-to", "0"])
            .arg("ended.y4m")
            .current_dir(&f.dir)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success() && !f.dir.join("ended.y4m").exists());
    }
}

/// The pictures between a keyframe and the next shown one reference pictures
/// before it, so FFmpeg leaves them out after a seek too.
#[cfg(feature = "native-hevc")]
#[test]
fn a_seek_in_h265_and_an_h265_cut_writes_no_frame_shown_before_its_keyframe() {
    let Some(f) = fixture("h265-seek-keyframes") else {
        return;
    };
    let run = |args: &[&str]| {
        let mut program = Command::new(f.oracle.ffmpeg());
        checked(
            program
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&f.dir),
        )
    };
    let source = "testsrc2=size=64x48:rate=25:duration=3";
    let source = ["-f", "lavfi", "-i", source, "-pix_fmt", "yuv420p"];
    let x265 = ["-c:v", "libx265", "-g", "25", "-x265-params"];
    let open = "log-level=none:open-gop=1:pools=1:bframes=3";
    run(&[&source[..], &x265, &[open, "edited.mp4"]].concat());
    let copy = ["-i", "edited.mp4", "-c", "copy"];
    run(&[&copy[..], &["-use_editlist", "0", "unedited.mp4"]].concat());
    run(&[&["-ss", "0.72"], &copy[..], &["cut.mp4"]].concat());
    // Leading pictures that reference nothing before their keyframe.
    let decodable = "log-level=none:open-gop=0:radl=2:pools=1:bframes=3";
    let args = [&x265[..], &[decodable, "-keyint_min", "25"]].concat();
    run(&[&source[..], &args, &["decodable.mp4"]].concat());
    let copy = ["-i", "decodable.mp4", "-c", "copy"];
    run(&[&copy[..], &["-use_editlist", "0", "decodable-unedited.mp4"]].concat());
    run(&[&copy[..], &["decodable.mkv"]].concat());
    for input in [
        "edited.mp4",
        "unedited.mp4",
        "cut.mp4",
        "decodable.mp4",
        "decodable-unedited.mp4",
        "decodable.mkv",
    ] {
        for hundredths in (82..102).step_by(2) {
            check_seek(
                &f,
                input,
                &format!("{}.{:02}", hundredths / 100, hundredths % 100),
            );
        }
    }
}

#[test]
fn raw_video_that_changes_its_matrix_or_format_is_left_to_the_fallback() {
    let Some(mut f) = fixture("raw-tag-changes") else {
        return;
    };
    let run = |args: &[&str]| {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&f.dir),
        )
    };
    let source = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=5:duration=0.6",
    ];
    let x264 = ["-pix_fmt", "yuv420p", "-c:v", "libx264", "-bf", "0"];
    run(&[&source[..], &x264, &["-threads", "1", "plain.h264"]].concat());
    // Two streams of one size, the second with `matrix` in `range`.
    let changed = |matrix: u8, range: u8, container: &str| {
        let mut both = Vec::new();
        for (matrix, range) in [(6, 0), (matrix, range)] {
            let tags = format!(
                "h264_metadata=matrix_coefficients={matrix}:colour_primaries=1:\
                 transfer_characteristics=1:video_full_range_flag={range}"
            );
            run(&[
                "-i",
                "plain.h264",
                "-c",
                "copy",
                "-bsf:v",
                &tags,
                "part.h264",
            ]);
            both.extend(std::fs::read(f.dir.join("part.h264")).unwrap());
        }
        std::fs::write(f.dir.join("both.h264"), both).unwrap();
        let name = format!("{matrix}-{range}.{container}");
        run(&[
            "-fflags",
            "+genpts",
            "-r",
            "5",
            "-i",
            "both.h264",
            "-c",
            "copy",
            &name,
        ]);
        f.dir.join(name)
    };
    let rgb = ["-f", "rawvideo", "-pix_fmt", "rgb24"];
    let refused = [
        changed(0, 0, "mp4"),
        changed(3, 0, "mp4"),
        changed(0, 0, "mkv"),
    ];
    let converted = [changed(1, 0, "mp4"), changed(6, 1, "mp4")];
    let mut formats = Vec::new();
    if cfg!(any(feature = "native-vp9", feature = "libvpx")) {
        for (name, format) in [("a", "yuv420p"), ("b", "yuv444p")] {
            let vp9 = ["-c:v", "libvpx-vp9", "-cpu-used", "8", "-pix_fmt", format];
            run(&[&source[..], &vp9, &[&format!("{name}.webm")]].concat());
        }
        std::fs::write(f.dir.join("list"), "file 'a.webm'\nfile 'b.webm'\n").unwrap();
        run(&["-f", "concat", "-i", "list", "-c", "copy", "formats.webm"]);
        formats.push(f.dir.join("formats.webm"));
    }
    for input in refused {
        f.input = input;
        check_left_to_ffmpeg(&f, &rgb);
        // The frames before the change are native.
        let first = f.success(&[&rgb[..], &["-frames:v", "3"]].concat(), "-");
        assert_eq!(first.len(), 3 * 64 * 48 * 3);
    }
    for input in formats {
        f.input = input;
        check_left_to_ffmpeg(&f, &rgb);
        check_left_to_ffmpeg(&f, &["-f", "rawvideo"]);
    }
    // Each frame is converted by its own tags.
    for input in converted {
        f.input = input;
        let native = f.success(&rgb, "-");
        let shown = f.input.display().to_string();
        let reference = run(&[&["-i", &shown][..], &rgb, &["-"]].concat());
        assert_eq!(native.len(), reference.len());
        assert!(furthest(&native, &reference) <= COLOUR_ROUNDING, "{shown}");
    }
}

#[test]
fn images_to_a_pipe_are_the_pinned_ffmpegs() {
    let Some(mut f) = fixture("image2pipe") else {
        return;
    };
    let uneven = uneven_clips(&f).swap_remove(0);
    for input in [f.input.clone(), uneven] {
        f.input = input;
        for encoder in ["png", "bmp"] {
            for options in [&["-frames:v", "3"][..], &[], &["-ss", "0.5", "-t", "1"]] {
                let listed = |bytes: &[u8]| {
                    let path = f.dir.join("images.pipe");
                    std::fs::write(&path, bytes).unwrap();
                    let entries = "frame=width,height,pix_fmt,sample_aspect_ratio";
                    let frames = checked(
                        Command::new(f.oracle.ffprobe())
                            .args(["-v", "error", "-f", &format!("{encoder}_pipe")])
                            .args(["-show_entries", entries, "-of", "csv"])
                            .arg(&path),
                    );
                    String::from_utf8(frames).unwrap()
                };
                let reference = checked(
                    Command::new(f.oracle.ffmpeg())
                        .args(["-v", "error", "-i"])
                        .arg(&f.input)
                        .args(options)
                        .args(["-c:v", encoder, "-f", "image2pipe", "-"]),
                );
                let piped = f.success(
                    &[options, &["-c:v", encoder, "-f", "image2pipe"]].concat(),
                    "-",
                );
                assert_eq!(listed(&piped), listed(&reference), "{encoder} {options:?}");

                f.success(options, &format!("same%d.{encoder}"));
                let mut files = Vec::new();
                for number in 1.. {
                    let path = f.dir.join(format!("same{number}.{encoder}"));
                    let Ok(bytes) = std::fs::read(&path) else {
                        break;
                    };
                    files.extend(bytes);
                    std::fs::remove_file(path).unwrap();
                }
                assert!(piped == files, "{encoder} {options:?}");
            }
        }
    }
}

#[test]
fn a_long_image_pipe_is_whole_or_left_to_the_fallback() {
    let Some(f) = fixture("image2pipe-long") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=gray:size=1920x1080:rate=25:duration=75")
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&f.input),
    );
    // More than 4 GiB of decoded pictures, also without an end: only an hour
    // without a frame ends a long command.
    for end in [&["-t", "62"][..], &[]] {
        let options = [end, &["-r", "1", "-c:v", "bmp", "-f", "image2pipe"]].concat();
        let reference = checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .args(&options)
                .arg("-"),
        );
        assert_eq!(f.success(&options, "-").len(), reference.len());
    }
}

/// FFmpeg writes the whole pipe or nothing: its images must not follow ours.
#[test]
fn a_damaged_image_pipe_reaches_the_fallback_only_before_it_is_written() {
    let Some(f) = fixture("image2pipe-damaged") else {
        return;
    };
    // 7 MB of images, and 83 MB before the damage.
    for (size, written) in [("320x192", false), ("1280x720", true)] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=size={size}:rate=5:duration=8"))
                .args(["-c:v", "libx264", "-g", "1", "-bf", "0"])
                .args(["-preset", "ultrafast", "-pix_fmt", "yuv420p"])
                .arg(&f.input),
        );
        let pipe = ["-c:v", "bmp", "-f", "image2pipe", "-"];
        let run = |program: &mut Command| {
            program
                .args(["-v", "error", "-threads", "1", "-i"])
                .arg(&f.input)
                .args(pipe)
                .output()
                .unwrap()
        };
        let native = || {
            run(Command::new(env!("CARGO_BIN_EXE_coreav"))
                .arg("ffmpeg")
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FALLBACK", f.oracle.ffmpeg()))
        };
        let whole = native().stdout;
        let mut file = std::fs::read(&f.input).unwrap();
        let data = file.windows(4).position(|w| w == b"mdat").unwrap() + 4;
        let end = file.windows(4).position(|w| w == b"moov").unwrap() - 4;
        file[data + (end - data) * 3 / 4..end].fill(0xff);
        std::fs::write(&f.input, file).unwrap();
        let output = native();
        if written {
            assert_eq!(output.status.code(), Some(1));
            let (images, image) = (output.stdout, whole.len() / 40);
            assert!(images.len() > 64 << 20 && images.len() < whole.len());
            assert!(images.len() % image == 0 && images[..image] == whole[..image]);
        } else {
            let reference = run(&mut Command::new(f.oracle.ffmpeg()));
            assert_eq!(output.status.code(), reference.status.code());
            assert!(output.stdout == reference.stdout);
        }
    }
}

/// FFmpeg scales every picture to the size of the first one it decodes.
#[test]
fn an_image_pipe_with_a_size_change_has_the_pinned_ffmpegs_sizes() {
    let Some(mut f) = fixture("image2pipe-sizes") else {
        return;
    };
    let mut inputs = vec![("sizes.mp4", "libx264"), ("sizes.mkv", "libx264")];
    if cfg!(any(feature = "native-vp9", feature = "libvpx")) {
        inputs.extend([("sizes.webm", "libvpx-vp9"), ("vp9.mp4", "libvpx-vp9")]);
    }
    for (input, encoder) in inputs {
        let run = |args: &[&str]| {
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y"])
                    .args(args)
                    .current_dir(&f.dir),
            )
        };
        let mut list = String::new();
        for (name, size) in [("a", "64x48"), ("b", "96x64")] {
            let part = format!("{name}-{input}");
            let source = format!("testsrc2=size={size}:rate=10:duration=1");
            let source = ["-f", "lavfi", "-i", &source, "-pix_fmt", "yuv420p"];
            run(&[&source[..], &["-c:v", encoder, "-threads", "1", &part]].concat());
            list += &format!("file '{part}'\n");
        }
        std::fs::write(f.dir.join("list"), list).unwrap();
        run(&["-f", "concat", "-i", "list", "-c", "copy", input]);
        f.input = f.dir.join(input);
        for encoder in ["png", "bmp"] {
            let pipe = ["-c:v", encoder, "-f", "image2pipe"];
            check_left_to_ffmpeg(&f, &pipe);
            let sizes = |program: &mut Command| {
                let images = checked(
                    program
                        .args(["-v", "error", "-ss", "1.4", "-i"])
                        .arg(&f.input)
                        .args(pipe)
                        .arg("-")
                        .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
                );
                let path = f.dir.join("images.pipe");
                std::fs::write(&path, images).unwrap();
                checked(
                    Command::new(f.oracle.ffprobe())
                        .args(["-v", "error", "-f", &format!("{encoder}_pipe")])
                        .args(["-show_entries", "frame=width,height", "-of", "csv"])
                        .arg(&path),
                )
            };
            let native = sizes(Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"));
            assert!(native.starts_with(b"frame,96,64\n"), "{input}");
            let reference = sizes(&mut Command::new(f.oracle.ffmpeg()));
            assert!(native == reference, "{input}");
        }
    }
}

/// Joins parts of a second each, of a size and pixel format, without encoding
/// them again.
fn joined(f: &Fixture, name: &str, encoder: &str, parts: &[(&str, &str)]) -> PathBuf {
    let mut list = String::new();
    for (index, (size, format)) in parts.iter().enumerate() {
        let part = format!("{index}-{name}");
        // `testsrc2` rounds odd sizes.
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg(format!("testsrc=size={size}:rate=10:duration=1"))
                .args(["-pix_fmt", format, "-c:v", encoder, "-threads", "1"])
                .args(["-x265-params", "repeat-headers=1"])
                .arg(f.dir.join(&part)),
        );
        list += &format!("file '{part}'\n");
    }
    std::fs::write(f.dir.join("list"), list).unwrap();
    let path = f.dir.join(name);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "concat", "-i"])
            .arg(f.dir.join("list"))
            .args(["-c", "copy"])
            .arg(&path),
    );
    path
}

/// FFmpeg scales every image to the size of the first picture it decodes.
#[test]
fn images_of_video_that_changes_size_are_scaled_as_the_pinned_ffmpeg_does() {
    let Some(f) = fixture("image-sizes") else {
        return;
    };
    let yuv = "yuv420p";
    let grows = [("64x48", yuv), ("96x64", yuv)];
    let mut inputs = vec![
        joined(&f, "grows.mp4", "libx264", &grows),
        joined(&f, "grows.mkv", "libx264", &grows),
        joined(&f, "back.mp4", "libx264", &[grows[1], grows[0], grows[1]]),
        // Rows that the container's size could cut off.
        joined(&f, "near.mp4", "libx264", &[("96x48", yuv), ("96x54", yuv)]),
        joined(
            &f,
            "grey.mp4",
            "libx264",
            &[("96x64", "gray"), ("64x48", "gray")],
        ),
    ];
    let turned = |input: &Path, name: &str| {
        let output = f.dir.join(name);
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
                .arg(input)
                .args(["-c", "copy"])
                .arg(&output),
        );
        output
    };
    inputs.push(turned(&inputs[0], "turned.mp4"));
    if cfg!(any(feature = "native-vp9", feature = "libvpx")) {
        for (name, sizes, format) in [
            ("odd.webm", ["65x49", "97x63"], yuv),
            ("odd-first.webm", ["65x49", "96x64"], yuv),
            ("odd-later.webm", ["64x48", "97x63"], yuv),
            ("full.webm", ["96x64", "64x48"], "yuv444p"),
        ] {
            // The native decoder takes 4:2:0 only, and comes first.
            if format != yuv && cfg!(feature = "native-vp9") {
                continue;
            }
            let parts = sizes.map(|size| (size, format));
            inputs.push(joined(&f, name, "libvpx-vp9", &parts));
        }
        if !cfg!(feature = "native-vp9") {
            let parts = ["64x48", "96x64"].map(|size| (size, "yuv422p"));
            let upright = joined(&f, "half.mp4", "libvpx-vp9", &parts);
            inputs.push(turned(&upright, "half-turned.mp4"));
        }
    }
    for input in &inputs {
        for (before, after) in [
            (&[][..], &[][..]),
            (&[], &["-r", "2"]),
            (&[], &["-frames:v", "12"]),
            // The size comes from a picture that is left out.
            (&[], &["-ss", "1.4"]),
            // The keyframe that the seek starts at has the other size.
            (&["-ss", "1.4"], &[]),
            (&["-ss", "0.3"], &["-t", "1"]),
            // FFmpeg counts this limit anew after the change.
            (&["-t", "1.1"], &[]),
            (&["-ss", "0.3", "-t", "0.8"], &[]),
            (&["-t", "0.8"], &[]),
        ] {
            for extension in ["png", "bmp"] {
                let label = format!("{} {before:?} {after:?}", input.display());
                let images = |program: &mut Command, name: &str| {
                    let dir = f.dir.join(name);
                    let _ = std::fs::remove_dir_all(&dir);
                    std::fs::create_dir(&dir).unwrap();
                    let files = dir.join(format!("%03d.{extension}"));
                    checked(
                        program
                            .args(["-v", "error"])
                            .args(before)
                            .arg("-i")
                            .arg(input)
                            .args(after)
                            .arg(&files)
                            .env_remove("COREAV_STRICT_SAFE")
                            .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
                    );
                    let shapes = checked(
                        Command::new(f.oracle.ffprobe())
                            .args(["-v", "error", "-of", "csv=p=0", "-show_entries"])
                            .arg("frame=width,height,pix_fmt,sample_aspect_ratio")
                            .arg(&files),
                    );
                    let shapes: Vec<(String, String)> = (String::from_utf8(shapes).unwrap())
                        .lines()
                        .map(|line| line.rsplit_once(',').unwrap())
                        .map(|(shape, aspect)| (shape.to_owned(), aspect.to_owned()))
                        .collect();
                    (
                        shapes,
                        f.decode(&format!("{name}/%03d.{extension}"), "rgb24"),
                    )
                };
                let ours = images(
                    Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"),
                    "ours",
                );
                let theirs = images(&mut Command::new(f.oracle.ffmpeg()), "theirs");
                assert_eq!(ours.0.len(), theirs.0.len(), "{label}");
                assert!(!ours.0.is_empty(), "{label}");
                for (ours, theirs) in ours.0.iter().zip(&theirs.0) {
                    assert_eq!(ours.0, theirs.0, "{label}");
                    // FFmpeg writes and reads the pixels per unit of a PNG file
                    // the other way round (ISO/IEC 15948, 11.3.5.3). CoreAV
                    // states none for a Matroska file with square ones.
                    if input.extension().is_some_and(|name| name == "mp4") {
                        let swapped = match theirs.1.split_once(':') {
                            Some((x, y)) => format!("{y}:{x}"),
                            None => theirs.1.clone(),
                        };
                        assert_eq!(ours.1, swapped, "{label}");
                    }
                }
                assert_eq!(ours.1.len(), theirs.1.len(), "{label}");
                let image = ours.1.len() / ours.0.len();
                for (ours, theirs) in ours.1.chunks(image).zip(theirs.1.chunks(image)) {
                    let sum: u64 = (ours.iter().zip(theirs))
                        .map(|(a, b)| u64::from(a.abs_diff(*b)))
                        .sum();
                    assert!(2 * sum < 3 * image as u64, "{label}: {sum} in {image}");
                }
            }
        }
    }
}

/// Grey pictures stay grey in PNG files, also scaled ones.
#[cfg(feature = "ffmpeg-fallback")]
#[test]
fn grey_images_are_scaled_whichever_decoder_runs() {
    let Some(f) = fixture("image-greys") else {
        return;
    };
    let grey = |size| (size, "gray");
    for (name, sizes) in [
        ("grows.mkv", ["64x48", "96x64"]),
        ("shrinks.mkv", ["320x240", "96x64"]),
    ] {
        let input = joined(&f, name, "libx265", &sizes.map(grey));
        let images = |program: &mut Command, prefix: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&input)
                    .arg(f.dir.join(format!("{prefix}-%03d.png")))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            );
            // Decoding the files together would scale them to the first size.
            let last = f.fields(&format!("{prefix}-020.png"))["streams"][0].clone();
            assert_eq!(last["pix_fmt"], "gray", "{name} {prefix}");
            let size = format!("{}x{}", last["width"], last["height"]);
            assert_eq!(size, sizes[0], "{name} {prefix}");
            f.decode(&format!("{prefix}-%03d.png"), "gray")
        };
        let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
        let ours = images(own.arg("ffmpeg"), "ours");
        let theirs = images(&mut Command::new(f.oracle.ffmpeg()), "theirs");
        assert_eq!(ours.len(), theirs.len(), "{name}");
        let most = ours.iter().zip(&theirs).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(most <= Some(2), "{name}: {most:?}");
    }
}

/// FFmpeg converts every picture to RGB by the matrix and range that its own
/// coded data states, whatever the container says.
#[test]
fn images_follow_the_colours_of_each_picture_whichever_decoder_runs() {
    let Some(f) = fixture("image-colours") else {
        return;
    };
    let mut codecs = vec![("libx264", "h264_metadata", "mp4")];
    // FFmpeg joins HEVC in MP4 under the first part's parameter sets.
    if cfg!(any(feature = "native-hevc", feature = "ffmpeg-fallback")) {
        codecs.push(("libx265", "hevc_metadata", "mkv"));
    }
    if cfg!(any(
        feature = "native-vp9",
        feature = "libvpx",
        feature = "ffmpeg-fallback"
    )) {
        codecs.push(("libvpx-vp9", "vp9_metadata", "mkv"));
    }
    if cfg!(any(
        feature = "native-av1",
        feature = "dav1d",
        feature = "ffmpeg-fallback"
    )) {
        codecs.push(("libsvtav1", "av1_metadata", "mkv"));
    }
    // Matrix coefficients and full range, or no description of them. FFmpeg
    // names the matrices of VP9.
    let orders = [
        vec![Some((1, 0)), Some((6, 0)), Some((1, 1))],
        vec![Some((1, 0)), Some((2, 0)), Some((1, 0))],
        vec![Some((6, 1)), Some((1, 0)), Some((6, 0))],
        vec![Some((6, 0)), Some((1, 0)), None],
        vec![None, Some((1, 0)), None],
        vec![Some((1, 0)), None, Some((6, 0))],
        // Only the container states the first range of H.264.
        vec![None, Some((1, 1)), None],
        // Only the container has the parameter sets of H.264 and HEVC.
        vec![Some((1, 0))],
    ];
    for (encoder, filter, extension) in codecs {
        for (order, colours) in orders.iter().enumerate() {
            for sizes in [["64x48"; 3], ["64x48", "96x64", "64x48"]] {
                let label = format!("{encoder}-{order}-{}", sizes[1]);
                let single = colours.len() == 1;
                let extension = if single { "mp4" } else { extension };
                let repeats = format!("repeat-headers={}", u8::from(!single));
                let mut list = String::new();
                for (part, (colour, size)) in colours.iter().zip(sizes).enumerate() {
                    let stated = colour.map(|(matrix, full): (usize, usize)| {
                        let range = ["tv", "pc"][full];
                        let stated = match filter {
                            "vp9_metadata" => {
                                let name = ["", "bt709", "unknown", "", "", "", "bt601"][matrix];
                                format!("color_space={name}:color_range={range}")
                            }
                            "av1_metadata" => {
                                format!("matrix_coefficients={matrix}:color_range={range}")
                            }
                            _ => {
                                format!("matrix_coefficients={matrix}:video_full_range_flag={full}")
                            }
                        };
                        format!("{filter}={stated}")
                    });
                    let name = format!("{part}-{label}.mkv");
                    checked(
                        Command::new(f.oracle.ffmpeg())
                            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                            .arg(format!("testsrc2=size={size}:rate=10:duration=0.3"))
                            // Without a delay in the decoder, in which FFmpeg gives a
                            // picture that states no matrix that of the next part.
                            .args(["-pix_fmt", "yuv420p", "-c:v", encoder, "-bf", "0"])
                            .args(["-g", "2"])
                            .args(["-x265-params", &repeats])
                            .args(["-threads", "1", "-bsf:v"])
                            .arg(stated.as_deref().unwrap_or("null"))
                            .arg(f.dir.join(&name)),
                    );
                    list += &format!("file '{name}'\n");
                }
                std::fs::write(f.dir.join("list"), list).unwrap();
                let input = f.dir.join(format!("{label}.{extension}"));
                checked(
                    Command::new(f.oracle.ffmpeg())
                        .args(["-v", "error", "-y", "-f", "concat", "-i"])
                        .arg(f.dir.join("list"))
                        .args(["-c", "copy", "-colorspace", "smpte240m"])
                        .arg(&input),
                );
                let convert =
                    |program: &mut Command, seek: &str, options: &[&str], output: &str| {
                        checked(
                            program
                                .args(["-v", "error", "-y", "-ss", seek, "-i"])
                                .arg(&input)
                                .args(options)
                                .arg(f.dir.join(output))
                                .env_remove("COREAV_STRICT_SAFE")
                                .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
                        );
                    };
                let own = || {
                    let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
                    own.arg("ffmpeg");
                    own
                };
                let pinned = || Command::new(f.oracle.ffmpeg());
                let rgb = ["-pix_fmt", "rgb24", "-f", "rawvideo"];
                let same_size = sizes[0] == sizes[1];
                // What came before the keyframe that a seek starts at doesn't count.
                for (seek, count) in [("0", 3 * colours.len()), ("0.6", 3)] {
                    if seek != "0" && (single || !same_size) {
                        continue;
                    }
                    let names = format!("{label}-{count}-%03d.png");
                    convert(&mut own(), seek, &[], &names);
                    let mut all = vec![("images", f.decode(&names, "rgb24"))];
                    // Raw video of several sizes isn't native.
                    if seek == "0" && same_size {
                        convert(&mut own(), seek, &rgb, "ours.rgb");
                        all.push(("raw", std::fs::read(f.dir.join("ours.rgb")).unwrap()));
                    }
                    convert(&mut pinned(), seek, &rgb, "theirs.rgb");
                    let theirs = std::fs::read(f.dir.join("theirs.rgb")).unwrap();
                    // Raw frames all get the first matrix and range.
                    for (muxer, header) in [("rawvideo", 0), ("yuv4mpegpipe", 6)] {
                        if !same_size {
                            break;
                        }
                        let raw = ["-f", muxer];
                        convert(&mut own(), seek, &raw, "ours.yuv");
                        convert(&mut pinned(), seek, &raw, "theirs.yuv");
                        let [ours, theirs] = ["ours.yuv", "theirs.yuv"]
                            .map(|name| std::fs::read(f.dir.join(name)).unwrap());
                        let frame = 64 * 48 * 3 / 2 + header;
                        // Only FFmpeg's header repeats the chroma place in `XYSCSS`.
                        let frames = [&ours, &theirs].map(|file| file.len() / frame);
                        assert_eq!(frames, [count; 2], "{label} {seek} {muxer}");
                        let pairs = ours.rchunks(frame).zip(theirs.rchunks(frame));
                        for (index, (ours, theirs)) in pairs.take(count).enumerate() {
                            let sum: u64 = (ours.iter().zip(theirs))
                                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                                .sum();
                            let near = 2 * sum < 3 * frame as u64;
                            assert!(near, "{label} {seek} {muxer} -{index}: {sum} in {frame}");
                        }
                    }
                    if order == 0 && same_size {
                        // The first frame written has another range than the target,
                        // and so has the only one when it is too short to be written.
                        for (length, frames) in [("1", 3), ("0.03", 0)] {
                            let start = if frames == 0 { "0.75" } else { "0.6" };
                            let late = ["-ss", start, "-t", length, "-f", "yuv4mpegpipe"];
                            convert(&mut own(), "0", &late, "ours.y4m");
                            convert(&mut pinned(), "0", &late, "theirs.y4m");
                            for name in ["ours.y4m", "theirs.y4m"] {
                                let file = std::fs::read(f.dir.join(name)).unwrap();
                                let end = file.iter().position(|byte| *byte == b'\n').unwrap();
                                let (line, rest) = file.split_at(end + 1);
                                assert!(line.ends_with(b"XCOLORRANGE=LIMITED\n"), "{label} {name}");
                                let frame = 64 * 48 * 3 / 2 + 6;
                                assert_eq!(rest.len(), frames * frame, "{label} {name}");
                            }
                        }
                    }
                    let image = 64 * 48 * 3;
                    assert_eq!(theirs.len(), count * image, "{label} {seek}");
                    for (kind, ours) in all {
                        assert_eq!(ours.len(), theirs.len(), "{label} {seek} {kind}");
                        let pairs = ours.chunks(image).zip(theirs.chunks(image));
                        for (index, (ours, theirs)) in pairs.enumerate() {
                            let sum: u64 = (ours.iter().zip(theirs))
                                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                                .sum();
                            let near = 2 * sum < 3 * image as u64;
                            assert!(near, "{label} {seek} {kind} {index}: {sum} in {image}");
                        }
                    }
                }
                let native_vp9 = cfg!(any(feature = "native-vp9", feature = "libvpx"));
                let by_ffmpeg = encoder == "libvpx-vp9" && !native_vp9
                    || encoder == "libx265" && !cfg!(feature = "native-hevc");
                if same_size && by_ffmpeg {
                    // FFmpeg as the decoder converts raw frames to the first colours.
                    let raw = ["-f", "rawvideo"];
                    convert(&mut own(), "0", &raw, "ours.yuv");
                    convert(&mut pinned(), "0", &raw, "theirs.yuv");
                    let [ours, theirs] =
                        ["ours.yuv", "theirs.yuv"].map(|n| std::fs::read(f.dir.join(n)).unwrap());
                    assert!(ours == theirs, "{label}: raw frames");
                }
            }
        }
    }
}

/// H.264 of 4:2:2 goes to FFmpeg as the decoder, which doesn't know the range
/// that only the container states.
#[cfg(feature = "ffmpeg-fallback")]
#[test]
fn raw_frames_start_from_the_range_of_the_container_whichever_decoder_runs() {
    let Some(f) = fixture("container-range") else {
        return;
    };
    let mut list = String::new();
    for (part, stated) in [
        "null",
        "h264_metadata=matrix_coefficients=1:video_full_range_flag=1",
    ]
    .iter()
    .enumerate()
    {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=64x48:rate=10:duration=1")
                .args(["-pix_fmt", "yuv422p", "-c:v", "libx264", "-bf", "0"])
                .args(["-threads", "1", "-bsf:v", stated])
                .arg(f.dir.join(format!("{part}.mkv"))),
        );
        list += &format!("file '{part}.mkv'\n");
    }
    std::fs::write(f.dir.join("list"), list).unwrap();
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "concat", "-i"])
            .arg(f.dir.join("list"))
            .args(["-c", "copy", "-color_range", "tv"])
            .arg(f.dir.join("input.mkv")),
    );
    let raw = |program: &mut Command, output: &str| {
        checked(
            program
                .args(["-v", "error", "-y", "-i"])
                .arg(f.dir.join("input.mkv"))
                .args(["-f", "rawvideo"])
                .arg(f.dir.join(output))
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
        );
        std::fs::read(f.dir.join(output)).unwrap()
    };
    let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
    let ours = raw(own.arg("ffmpeg"), "ours.yuv");
    let theirs = raw(&mut Command::new(f.oracle.ffmpeg()), "theirs.yuv");
    let frame = 64 * 48 * 2;
    assert_eq!([ours.len(), theirs.len()], [20 * frame; 2]);
    let pairs = ours.chunks(frame).zip(theirs.chunks(frame));
    for (index, (ours, theirs)) in pairs.enumerate() {
        let sum: u64 = (ours.iter().zip(theirs))
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        assert!(sum < frame as u64, "{index}: {sum} in {frame}");
    }
}

/// FFmpeg decodes the first seven packets of H.264 without reordered pictures
/// when it opens a file that doesn't index them, and pictures without a matrix
/// then have the last one found there. It misses a change from full to limited
/// range under one matrix, but not if the shape of a pixel changes too.
#[test]
fn raw_frames_follow_the_matrix_that_ffmpeg_opens_h264_with() {
    let Some(f) = fixture("opening-matrix") else {
        return;
    };
    let part = |name: &str, frames: &str, matrix: &str, range: &str, more: &[&str]| {
        let source =
            format!("testsrc2=size=64x48:rate=10,setparams=range={range}:colorspace={matrix}");
        let mut encode = Command::new(f.oracle.ffmpeg());
        encode.args(["-v", "error", "-y", "-f", "lavfi", "-i", &source]);
        encode.args(["-frames:v", frames, "-pix_fmt"]);
        if !more.contains(&"gray") {
            encode.args(["yuv420p", "-colorspace", matrix]);
        }
        encode.args(more).args(["-color_range", range]);
        encode.args(["-c:v", "libx264", "-g", "4", "-threads", "1"]);
        checked(encode.arg(f.dir.join(name)));
    };
    let in_order = ["-bf", "0"];
    for frames in ["1", "6", "7"] {
        let name = format!("first-{frames}.mkv");
        part(&name, frames, "unknown", "pc", &in_order);
    }
    part("reordered.mkv", "6", "unknown", "pc", &["-bf", "2"]);
    part("bt601.mkv", "2", "smpte170m", "pc", &in_order);
    part("bt709.mkv", "8", "bt709", "tv", &in_order);
    let wide = ["-bf", "0", "-vf", "setsar=4/3"];
    part("wide.mkv", "8", "bt709", "tv", &wide);
    part("grey.mkv", "8", "unknown", "pc", &["gray", "-bf", "0"]);
    // States a description without a matrix.
    let described = ["gray", "-bf", "0", "-color_primaries", "bt709"];
    part("grey-limited.mkv", "8", "unknown", "tv", &described);
    let fragments = ["-movflags", "frag_keyframe+empty_moov"];
    let container = ["-colorspace", "smpte240m"];
    // A part without a matrix, under a configuration record that states the one
    // of the part before it.
    std::fs::write(f.dir.join("list"), "file 'bt601.mkv'\nfile 'first-6.mkv'\n").unwrap();
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "concat", "-i"])
            .arg(f.dir.join("list"))
            .args(["-c", "copy"])
            .arg(f.dir.join("whole.mp4")),
    );
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-ss", "0.2", "-i"])
            .arg(f.dir.join("whole.mp4"))
            .args(["-c", "copy", "-f", "mp4"])
            .arg(f.dir.join("cut.mkv")),
    );
    let cases: [(&[&str], &str, &[&str], bool); 12] = [
        (&["cut", "bt709"], "mp4", &[], true),
        (&["first-1", "bt709"], "mkv", &[], false),
        (&["first-6", "bt709"], "mkv", &[], false),
        (&["first-7", "bt709"], "mkv", &[], true),
        (&["first-6", "bt709"], "mp4", &[], true),
        (&["first-6", "bt709"], "mp4", &fragments, false),
        (&["reordered", "bt709"], "mkv", &[], true),
        (&["first-6", "bt709"], "mkv", &container, true),
        (&["first-6", "wide"], "mkv", &[], true),
        (&["first-1", "bt601", "bt709"], "mkv", &[], true),
        (&["bt601", "bt601", "bt709"], "mkv", &[], true),
        (&["grey", "grey-limited"], "mkv", &[], false),
    ];
    for (case, (parts, extension, options, converts)) in cases.into_iter().enumerate() {
        let label = format!("{case} {parts:?} {extension}");
        let list: String = (parts.iter())
            .map(|part| format!("file '{part}.mkv'\n"))
            .collect();
        std::fs::write(f.dir.join("list"), list).unwrap();
        let input = f.dir.join(format!("{case}.{extension}"));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "concat", "-i"])
                .arg(f.dir.join("list"))
                .args(["-c", "copy"])
                .args(options)
                .arg(&input),
        );
        let raw = |program: &mut Command, input: &Path, output: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-i"])
                    .arg(input)
                    .args(["-f", "rawvideo"])
                    .arg(f.dir.join(output))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            );
            std::fs::read(f.dir.join(output)).unwrap()
        };
        let pinned = || Command::new(f.oracle.ffmpeg());
        let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
        let ours = raw(own.arg("ffmpeg"), &input, "ours.yuv");
        let theirs = raw(&mut pinned(), &input, "theirs.yuv");
        let last = f.dir.join(format!("{}.mkv", parts.last().unwrap()));
        let stored = raw(&mut pinned(), &last, "stored.yuv");
        let kept = theirs.ends_with(&stored);
        assert_eq!(kept, !converts, "{label}: FFmpeg");
        let frame = 64 * 48 * 3 / 2;
        assert_eq!(ours.len(), theirs.len(), "{label}");
        let pairs = ours.chunks(frame).zip(theirs.chunks(frame));
        for (index, (ours, theirs)) in pairs.enumerate() {
            let sum: u64 = (ours.iter().zip(theirs))
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            assert!(2 * sum < 3 * frame as u64, "{label} {index}: {sum}");
        }
    }
}

/// An encode has one matrix and range too: FFmpeg converts every frame to those
/// of the first one it decodes, and the output states them. `-ss` after `-i`
/// leaves frames out that count, and one before `-i` starts anew. FFmpeg is the
/// decoder of 4:4:4.
#[test]
fn encodes_follow_the_first_matrix_and_range_whichever_decoder_runs() {
    let Some(f) = fixture("encode-colours") else {
        return;
    };
    encodes_follow_the_first_colours(&f, "yuv420p");
    if cfg!(feature = "ffmpeg-fallback") {
        encodes_follow_the_first_colours(&f, "yuv444p");
    }
}

fn encodes_follow_the_first_colours(f: &Fixture, format: &str) {
    let part = |name: &str, colour: &str, more: &[&str]| {
        let source = format!("testsrc2=size=64x48:rate=10:duration=1,setparams={colour}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                .args(["-pix_fmt", format, "-c:v", "libx264", "-bf", "0"])
                .args(["-g", "5", "-threads", "1"])
                .args(more)
                .arg(f.dir.join(name)),
        );
    };
    let of = |matrix: &str, range: &str| {
        format!("range={range}:colorspace={matrix}:color_primaries={matrix}:color_trc={matrix}")
    };
    part("a.mkv", &of("bt709", "tv"), &[]);
    part("b.mkv", &of("smpte170m", "tv"), &[]);
    part("c.mkv", &of("smpte170m", "pc"), &["-color_range", "pc"]);
    let unknown = "range=unknown:colorspace=unknown";
    part("d.mkv", unknown, &[]);
    part(
        "full.mkv",
        "range=pc:colorspace=unknown",
        &["-color_range", "pc"],
    );
    part("short.mkv", unknown, &["-frames:v", "2"]);
    // Its parameter set allows B-frames, but the two pictures leave no room.
    let reordering = ["-frames:v", "2", "-g", "2", "-bf", "2"];
    part("reordering.mkv", unknown, &reordering);
    let (early, late) = (["-ss", "0.5"], ["-ss", "1.3"]);
    let unstated = "unknown unknown unknown unknown";
    // FFmpeg opens a file that isn't indexed with a matrix from its first
    // packets, but not where pictures may be reordered.
    // The parts, the options before and after the input, and what is stated.
    type Case<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str], &'a str);
    let cases: [Case<'_>; 18] = [
        (&["a", "b"], &[], &[], "tv bt709 bt709 bt709"),
        (&["b", "a"], &[], &[], "tv smpte170m smpte170m smpte170m"),
        (&["a", "c"], &[], &[], "tv bt709 bt709 bt709"),
        (&["a", "b", "a"], &[], &[], "tv bt709 bt709 bt709"),
        (&["d", "a"], &[], &[], unstated),
        (&["d", "c"], &[], &[], unstated),
        (&["short", "a"], &[], &[], "tv bt709 bt709 bt709"),
        (&["reordering", "a"], &[], &[], unstated),
        (&["a", "b"], &early, &[], "tv bt709 bt709 bt709"),
        (&["a", "b"], &late, &[], "tv smpte170m smpte170m smpte170m"),
        (&["a", "c"], &late, &[], "pc smpte170m smpte170m smpte170m"),
        (&["a", "b"], &[], &early, "tv bt709 bt709 bt709"),
        (
            &["full", "a", "full", "b"],
            &[],
            &["-ss", "2.3"],
            "pc bt709 bt709 bt709",
        ),
        (&["a", "b"], &[], &late, "tv bt709 smpte170m smpte170m"),
        (&["d", "c", "d"], &["-ss", "2.3"], &[], unstated),
        (&["cut", "a"], &[], &[], "tv smpte170m smpte170m smpte170m"),
        (&["plain-cut"], &[], &[], unstated),
        (&["a", "b", "a"], &[], &late, "tv bt709 smpte170m smpte170m"),
    ];
    // Files whose configuration record states the colours of a part that was cut
    // off. The container of the second one doesn't.
    let open = ["-colorspace", "unknown"];
    for (parts, whole, options, name) in [
        (&["a", "b"][..], "whole.mkv", &[][..], "cut.mkv"),
        (&["a", "d", "b"], "whole.mp4", &open, "plain-cut.mp4"),
    ] {
        join_parts(f, parts, &f.dir.join(whole));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-ss", "1", "-i"])
                .arg(f.dir.join(whole))
                .args(["-c", "copy"])
                .args(options)
                .arg(f.dir.join(name)),
        );
    }
    for (parts, before, after, expected) in cases {
        let label = format!("{format} {parts:?} {before:?} {after:?}");
        let indexed = !matches!(parts, ["short" | "reordering", ..]);
        let extension = if indexed { "mp4" } else { "mkv" };
        let input = f.dir.join(format!("{}.{extension}", parts.concat()));
        if parts != ["plain-cut"] {
            join_parts(f, parts, &input);
        }
        let [ours, theirs] = encodes_in_one_matrix(f, &input, [before, after], expected, &label);
        // FFmpeg as the decoder converts these frames itself.
        if format == "yuv444p" && (parts, after) == (&["a", "b"], &early) {
            assert!(ours == theirs, "{label}");
        }
        let frame = 64 * 48 * if format == "yuv444p" { 6 } else { 3 } / 2;
        differ_by_rounding(&ours, &theirs, frame, &label);
    }
}

/// FFV1 output has one matrix and range too. FFmpeg makes it limited range, where
/// CoreAV keeps the full range of the first part, as raw output does.
#[test]
fn ffv1_follows_the_first_matrix_and_range_whichever_decoder_runs() {
    let Some(f) = fixture("ffv1-colours") else {
        return;
    };
    for (name, matrix, primaries, range, frames) in [
        ("a.mkv", "bt709", "bt709", "tv", "10"),
        ("b.mkv", "smpte170m", "smpte170m", "tv", "10"),
        ("c.mkv", "smpte170m", "smpte170m", "pc", "10"),
        ("d.mkv", "unknown", "unknown", "unknown", "10"),
        ("short.mkv", "unknown", "unknown", "unknown", "2"),
        // Without primaries and transfer, FFmpeg writes no colour box to MP4.
        ("bare.mkv", "bt709", "unknown", "tv", "10"),
        ("barefull.mkv", "bt709", "unknown", "pc", "10"),
    ] {
        let source = "testsrc2=size=64x48:rate=10:duration=1";
        let of = format!("colorspace={matrix}:color_primaries={primaries}:color_trc={primaries}");
        let source = format!("{source},setparams=range={range}:{of}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                .args(["-pix_fmt", "yuv420p", "-color_range", range])
                .args(["-c:v", "libx264", "-bf", "0", "-g", "5", "-threads", "1"])
                .args(["-frames:v", frames])
                .arg(f.dir.join(name)),
        );
    }
    for (name, range) in [("ycgco.mkv", 0), ("full.mkv", 1)] {
        let stated = format!("matrix_coefficients=8:video_full_range_flag={range}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(f.dir.join("b.mkv"))
                .args(["-c", "copy"])
                .args(["-bsf:v", &format!("h264_metadata={stated}")])
                .arg(f.dir.join(name)),
        );
    }
    for (parts, extension, stated) in [
        (&["a", "b"][..], "mp4", "tv,bt709,bt709,bt709"),
        (&["a", "c", "a"], "mkv", "tv,bt709,bt709,bt709"),
        (&["b", "d", "a"], "mp4", "tv,smpte170m,smpte170m,smpte170m"),
        (&["d", "c"], "mkv", "tv,unknown,unknown,unknown"),
        (&["short", "a"], "mkv", "tv,bt709,bt709,bt709"),
        (&["c", "a"], "mkv", "pc,smpte170m,smpte170m,smpte170m"),
        (&["ycgco", "d"], "mkv", "tv,ycgco,smpte170m,smpte170m"),
    ] {
        let label = format!("{parts:?}");
        let input = f.dir.join(format!("input.{extension}"));
        join_parts(&f, parts, &input);
        let (colours, [ours, theirs]) = ffv1_of(&f, &input);
        assert_eq!(colours, stated, "{label}");
        let theirs = if stated.starts_with("pc") {
            stored(&f, &input)
        } else {
            theirs
        };
        differ_by_rounding(&ours, &theirs, 64 * 48 * 3 / 2, &label);
    }
    // Cuts whose pictures state nothing. The configuration can state the colours of
    // the part that is gone.
    for (first, extension, stated) in [
        ("bare", "mp4", "tv,unknown,unknown,unknown"),
        ("barefull", "mp4", "tv,unknown,unknown,unknown"),
        ("bare", "mkv", "tv,bt709,unknown,unknown"),
        ("a", "mp4", "tv,bt709,bt709,bt709"),
    ] {
        let joined = f.dir.join(format!("joined.{extension}"));
        let input = f.dir.join(format!("input.{extension}"));
        join_parts(&f, &[first, "d"], &joined);
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-ss", "1", "-i"])
                .arg(&joined)
                .args(["-c", "copy"])
                .arg(&input),
        );
        let (colours, [ours, theirs]) = ffv1_of(&f, &input);
        assert_eq!(colours, stated, "{first} {extension}");
        assert!(ours == theirs, "{first} {extension}");
        assert!(ours == stored(&f, &f.dir.join("d.mkv")), "{first}");
    }
    // FFmpeg fails too where a later matrix has no conversion, or its range changes.
    for parts in [
        ["a", "ycgco"],
        ["d", "ycgco"],
        ["ycgco", "full"],
        ["full", "ycgco"],
    ] {
        let input = f.dir.join("input.mkv");
        join_parts(&f, &parts, &input);
        let output = f.dir.join("refused.mkv");
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-v", "error", "-y", "-i"])
            .arg(&input)
            .args(["-c:v", "ffv1"])
            .arg(&output)
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FALLBACK", f.dir.join("must-not-run"))
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{parts:?}");
        assert!(!output.exists(), "{parts:?}");
    }
}

/// The colours that the FFV1 output of `input` states, and the samples of CoreAV's
/// and the pinned FFmpeg's.
fn ffv1_of(f: &Fixture, input: &Path) -> (String, [Vec<u8>; 2]) {
    let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
    own.arg("ffmpeg");
    let oracle = Command::new(f.oracle.ffmpeg());
    let samples = [(own, "ours.mkv"), (oracle, "theirs.mkv")].map(|(mut program, name)| {
        let output = f.dir.join(name);
        checked(
            program
                .args(["-v", "error", "-y", "-i"])
                .arg(input)
                .args(["-c:v", "ffv1"])
                .arg(&output)
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
        );
        stored(f, &output)
    });
    let entries = "stream=color_range,color_space,color_transfer,color_primaries";
    let listed = checked(
        Command::new(f.oracle.ffprobe())
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries", entries])
            .arg(f.dir.join("ours.mkv")),
    );
    (
        String::from_utf8(listed).unwrap().trim().to_owned(),
        samples,
    )
}

/// The samples of `input` as FFmpeg gives them in raw output.
fn stored(f: &Fixture, input: &Path) -> Vec<u8> {
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(input)
            .args(["-f", "rawvideo", "-"]),
    )
}

/// The AV1 decoders name the container's colours for every frame. After a cut,
/// those can be the colours of a part that is gone.
#[cfg(any(feature = "native-av1", feature = "dav1d"))]
#[test]
fn ffv1_of_av1_states_the_colours_of_its_samples_whichever_decoder_runs() {
    let Some(f) = fixture("ffv1-av1-colours") else {
        return;
    };
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x64:rate=10:duration=1")
            .args(["-pix_fmt", "yuv420p", "-c:v", "libsvtav1"])
            .args(["-preset", "12", "-g", "5"])
            .arg(f.dir.join("coded.mkv")),
    );
    // Matrix, primaries and range.
    for (name, matrix, primaries, range) in [
        ("a", 1, 1, "tv"),
        ("b", 6, 6, "tv"),
        ("full", 1, 1, "pc"),
        ("wide", 1, 9, "tv"),
    ] {
        let stated = format!("matrix_coefficients={matrix}:color_range={range}");
        let codes = format!("color_primaries={primaries}:transfer_characteristics={primaries}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(f.dir.join("coded.mkv"))
                .args(["-c", "copy", "-bsf:v"])
                .arg(format!("av1_metadata={stated}:{codes}"))
                .arg(f.dir.join(format!("{name}.mkv"))),
        );
    }
    let frames = |parts: &[&str]| -> Vec<u8> {
        (parts.iter())
            .flat_map(|part| stored(&f, &f.dir.join(format!("{part}.mkv"))))
            .collect()
    };
    for extension in ["mp4", "mkv"] {
        let joined = f.dir.join(format!("joined.{extension}"));
        let input = f.dir.join(format!("input.{extension}"));
        let copy = |before: &[&str], after: &[&str]| {
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y"])
                    .args(before)
                    .arg("-i")
                    .arg(&joined)
                    .args(["-c", "copy"])
                    .args(after)
                    .arg(&input),
            )
        };
        // FFmpeg makes full range limited. Other primaries alone leave the output
        // as it is for the container's.
        for (later, stated) in [
            ("b", "tv,smpte170m,smpte170m,smpte170m"),
            ("full", "pc,bt709,bt709,bt709"),
            ("wide", "tv,bt709,bt709,bt709"),
        ] {
            let label = format!("a cut to {later} in {extension}");
            join_parts(&f, &["a", later], &joined);
            copy(&["-ss", "1"], &[]);
            let (colours, [ours, _]) = ffv1_of(&f, &input);
            assert_eq!(colours, stated, "{label}");
            assert!(ours == frames(&[later]), "{label}");
        }
        join_parts(&f, &["coded", "b"], &joined);
        let stated = ["-colorspace", "-color_primaries", "-color_trc"];
        copy(&[], &stated.map(|option| [option, "bt709"]).concat());
        let (colours, [ours, theirs]) = ffv1_of(&f, &input);
        assert!(colours.starts_with("tv,bt709,"), "{colours} {extension}");
        differ_by_rounding(&ours, &theirs, 64 * 64 * 3 / 2, extension);
    }
}

/// A VP9 frame that states no matrix leaves it to the container, wherever it comes.
#[cfg(any(feature = "native-vp9", feature = "libvpx"))]
#[test]
fn ffv1_of_vp9_keeps_the_matrix_of_the_container_whichever_decoder_runs() {
    let Some(f) = fixture("ffv1-vp9-colours") else {
        return;
    };
    for (name, matrix) in [("none", "unknown"), ("a", "bt709"), ("b", "smpte170m")] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=64x64:rate=10:duration=1")
                .args(["-vf", &format!("setparams=colorspace={matrix}")])
                .args(["-pix_fmt", "yuv420p", "-c:v", "libvpx-vp9"])
                .args(["-deadline", "realtime", "-cpu-used", "8"])
                .arg(f.dir.join(format!("{name}.mkv"))),
        );
    }
    let encoded = |parts: &[&str], container: &str, extension: &str| {
        let joined = f.dir.join("joined.mkv");
        let input = f.dir.join("input").with_extension(extension);
        join_parts(&f, parts, &joined);
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&joined)
                .args(["-c", "copy", "-colorspace", container])
                .arg(&input),
        );
        ffv1_of(&f, &input)
    };
    // The parts hold the same samples, so a part without a matrix has to give what
    // the one that states the container's matrix gives.
    for (container, parts, same) in [
        ("bt709", &["none"][..], &["a"][..]),
        ("bt709", &["none", "a"], &["a", "a"]),
        ("bt709", &["none", "b"], &["a", "b"]),
        ("bt709", &["a", "none"], &["a", "a"]),
        ("bt709", &["b", "none", "a"], &["b", "a", "a"]),
        ("smpte170m", &["a", "none"], &["a", "b"]),
        ("unknown", &["a", "none"], &["a", "b"]),
    ] {
        for extension in ["mkv", "mp4"] {
            let (colours, [ours, _]) = encoded(parts, container, extension);
            let (mut stated, [all, theirs]) = encoded(same, container, extension);
            if extension == "mp4" && parts == ["none"] {
                stated = "tv,unknown,unknown,unknown".to_owned();
            }
            assert_eq!(colours, stated, "{container} {parts:?} {extension}");
            assert!(ours == all, "{container} {parts:?} {extension}");
            if same.iter().all(|part| *part == same[0]) {
                assert!(ours == theirs, "{container} {parts:?} {extension}");
            }
        }
    }
    // A matrix that has no conversion counts for nothing in the `vpcC` box.
    for container in ["ycgco", "bt2020c"] {
        let ours = encoded(&["none", "b"], container, "mp4");
        let without = encoded(&["none", "b"], "unknown", "mp4");
        assert!(ours == without, "{container}: {} {}", ours.0, without.0);
    }
}

/// FFmpeg counts a `-t` or `-to` before `-i` anew from the first picture of
/// another matrix or range on, unless it has ended before. Reordered pictures
/// that state no matrix or range already have the next ones when the keyframe that
/// states them is decoded.
#[test]
fn input_limits_count_anew_at_new_colours_whichever_decoder_runs() {
    let Some(f) = fixture("limit-colours") else {
        return;
    };
    for (name, matrix, primaries, range, reordered) in [
        ("a", "bt709", "bt709", "tv", "0"),
        ("b", "smpte170m", "smpte170m", "tv", "0"),
        ("full", "bt709", "bt709", "pc", "0"),
        ("primaries", "bt709", "smpte170m", "tv", "0"),
        ("held", "smpte170m", "smpte170m", "tv", "2"),
        ("open", "unknown", "bt709", "tv", "2"),
    ] {
        let source = "testsrc2=size=64x48:rate=10:duration=1";
        let of = format!("colorspace={matrix}:color_primaries={primaries}:color_trc={primaries}");
        let source = format!("{source},setparams=range={range}:{of}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                .args(["-pix_fmt", "yuv420p", "-color_range", range])
                .args(["-c:v", "libx264", "-bf", reordered, "-g", "5"])
                .args(["-threads", "1"])
                .arg(f.dir.join(format!("{name}.mkv"))),
        );
    }
    for (parts, extension, before, frames) in [
        (&["a", "b"][..], "mp4", &["-t", "1.3"][..], 20),
        (&["a", "b"], "mkv", &["-to", "1.3"], 20),
        (&["a", "b"], "mp4", &["-t", "0.7"], 7),
        // The limit ends between the last frame of a part and the first of the next.
        (&["a", "b", "a"], "mp4", &["-t", "0.95"], 30),
        (&["a", "b"], "mkv", &["-ss", "0.3", "-t", "0.8"], 15),
        (&["a", "b", "a"], "mp4", &["-t", "1.1"], 30),
        (&["a", "b", "a"], "mkv", &["-t", "1.1"], 30),
        (&["a", "b", "b"], "mp4", &["-t", "1.3"], 23),
        (&["a", "full"], "mkv", &["-t", "1.3"], 20),
        (&["full", "a"], "mp4", &["-t", "1.3"], 20),
        (&["a", "primaries"], "mp4", &["-t", "1.3"], 13),
        (&["held", "open", "a"], "mkv", &["-t", "0.95"], 28),
    ] {
        let input = f.dir.join(format!("input.{extension}"));
        join_parts(&f, parts, &input);
        let encode = &["-c:v", "libx264", "-preset", "ultrafast"][..];
        let mut outputs = vec![
            (&[][..], "frames.yuv"),
            (&[], "%02d.png"),
            (encode, "encode.mp4"),
        ];
        // From MP4, these go to the fallback.
        if extension == "mkv" {
            outputs.push((encode, "encode.mkv"));
        }
        for (after, name) in outputs {
            let [ours, theirs] = limited(&f, &input, before, after, name);
            let label = format!("{parts:?} {extension} {before:?} {name}");
            assert_eq!(ours, theirs, "{label}");
            if name == "frames.yuv" {
                assert_eq!(ours, frames, "{label}");
            }
        }
    }
}

/// The number of frames that CoreAV and the pinned FFmpeg write to `name`.
fn limited(f: &Fixture, input: &Path, before: &[&str], after: &[&str], name: &str) -> [usize; 2] {
    let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
    own.arg("ffmpeg");
    [own, Command::new(f.oracle.ffmpeg())].map(|mut program| {
        let dir = f.dir.join("frames");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        checked(
            program
                .args(["-v", "error"])
                .args(before)
                .arg("-i")
                .arg(input)
                .args(after)
                .arg(dir.join(name))
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                .env("COREAV_X264", f.dir.join("no-x264-program"))
                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
        );
        if name.contains('%') {
            return std::fs::read_dir(&dir).unwrap().count();
        }
        let output = dir.join(name);
        if name.ends_with("yuv") {
            let bytes = std::fs::metadata(output).unwrap().len();
            return usize::try_from(bytes).unwrap() / (64 * 48 * 3 / 2);
        }
        let listed = checked(
            Command::new(f.oracle.ffprobe())
                .args(["-v", "error", "-count_packets", "-of", "csv=p=0"])
                .args(["-show_entries", "stream=nb_read_packets"])
                .arg(output),
        );
        String::from_utf8(listed).unwrap().trim().parse().unwrap()
    })
}

/// Pictures that state no matrix or range have what FFmpeg found when it opened
/// the file, and the change counts for the first picture after it only, not for
/// another one of its time. Where the limit would reach pictures of another size,
/// which only images can follow, it counts on.
#[test]
fn input_limits_count_from_the_colours_that_ffmpeg_opens_with_whichever_decoder_runs() {
    let Some(f) = fixture("limit-opened") else {
        return;
    };
    for (name, size, matrix, range, format, reordered, frames) in [
        ("a", "64x48", "smpte170m", "tv", "yuv420p", "0", "10"),
        ("b", "64x48", "bt709", "tv", "yuv420p", "0", "10"),
        ("wide", "96x48", "bt709", "tv", "yuv420p", "0", "10"),
        ("all", "64x48", "bt709", "pc", "yuv420p", "0", "10"),
        ("bare", "64x48", "unknown", "unknown", "yuv420p", "0", "10"),
        ("far", "64x48", "bt709", "pc", "yuv420p", "2", "10"),
        ("named", "64x48", "unknown", "tv", "yuv420p", "2", "10"),
        ("held", "64x48", "smpte170m", "tv", "yuv420p", "2", "10"),
        ("next", "64x48", "bt709", "tv", "yuv420p", "2", "10"),
        ("plain", "64x48", "unknown", "unknown", "yuv420p", "2", "10"),
        ("short", "64x48", "unknown", "unknown", "yuv420p", "0", "3"),
    ] {
        // With primaries, the stream names the matrix too.
        let primaries = if name == "named" { "bt709" } else { matrix };
        let of = format!("range={range}:colorspace={matrix}:color_primaries={primaries}");
        let source = format!("testsrc2=size={size}:rate=10,setparams={of}:color_trc={matrix}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                .args([
                    "-frames:v",
                    frames,
                    "-pix_fmt",
                    format,
                    "-color_range",
                    range,
                ])
                .args(["-c:v", "libx264", "-bf", reordered, "-g", "5"])
                .args(["-threads", "1"])
                .arg(f.dir.join(format!("{name}.mkv"))),
        );
    }
    let fragments = &["-movflags", "frag_keyframe+empty_moov"][..];
    let limited_box = &["-color_range", "tv"][..];
    for (list, extension, flags, before, outputs, expected) in [
        (
            &["short", "a"][..],
            "mp4",
            fragments,
            &["-t", "0.5"][..],
            "rpe",
            [5, 5],
        ),
        (
            &["a", "bare", "a"],
            "mov",
            &[],
            &["-ss", "1", "-t", "1.05"],
            "rpe",
            [11, 11],
        ),
        (
            &["a", "bare", "a"],
            "mkv",
            &[],
            &["-ss", "1", "-t", "1.05"],
            "rpe",
            [11, 11],
        ),
        // A range that the container states counts before that of the first packets.
        (
            &["all", "bare", "all"],
            "mkv",
            limited_box,
            &["-ss", "1.2", "-t", "0.95"],
            "rpe",
            [18, 18],
        ),
        (
            &["all", "bare", "all"],
            "mov",
            limited_box,
            &["-ss", "1.2", "-t", "0.95"],
            "rpe",
            [10, 10],
        ),
        (
            &["far", "plain", "far"],
            "mkv",
            limited_box,
            &["-ss", "1.2", "-t", "0.95"],
            "rpe",
            [18, 18],
        ),
        (
            &["far", "plain", "far"],
            "mov",
            limited_box,
            &["-ss", "1.2", "-t", "0.95"],
            "rpe",
            [10, 10],
        ),
        // A matrix that is named as unspecified is another one.
        (
            &["far", "named", "next"],
            "mp4",
            &[],
            &["-t", "0.95"],
            "rpe",
            [28, 28],
        ),
        // The last picture of one part has the time of the next one's first, or a later one.
        (
            &["held 0.9", "next"],
            "mkv",
            &[],
            &["-t", "0.85"],
            "rp",
            [9, 9],
        ),
        (
            &["held 0.7", "next"],
            "mkv",
            &[],
            &["-t", "0.85"],
            "rp",
            [9, 9],
        ),
        // An encode can't take the pictures of one part after later ones of another.
        (
            &["next", "held 0.72", "next"],
            "mkv",
            &[],
            &["-t", "0.95"],
            "e",
            [10, 28],
        ),
        (
            &["next", "held 0.72", "held"],
            "mkv",
            &[],
            &["-ss", "0.2", "-t", "0.78"],
            "e",
            [8, 16],
        ),
        (
            &["next", "held 0.72", "next"],
            "mkv",
            &[],
            &["-t", "0.95"],
            "rp",
            [29, 29],
        ),
        (
            &["held 0.72", "next"],
            "mkv",
            &[],
            &["-t", "0.78"],
            "e",
            [9, 8],
        ),
        (
            &["a", "b", "wide"],
            "mkv",
            &[],
            &["-ss", "0.2", "-t", "0.85"],
            "rpe",
            [17, 17],
        ),
        (&["a", "b", "wide"], "mkv", &[], &["-t", "1"], "p", [30, 30]),
        (&["a", "wide"], "mp4", &[], &["-t", "1"], "e", [10, 20]),
        (&["a", "b", "wide"], "mkv", &[], &["-t", "1"], "e", [20, 30]),
        // Raw output decodes one picture past the end.
        (&["a", "b", "wide"], "mkv", &[], &["-t", "1"], "r", [10, 30]),
    ] {
        let input = f.dir.join(format!("input.{extension}"));
        let lines = list.iter().map(|part| match part.split_once(' ') {
            Some((part, lasts)) => format!("file '{part}.mkv'\nduration {lasts}\n"),
            None => format!("file '{part}.mkv'\n"),
        });
        join_listed(&f, &lines.collect::<String>(), flags, &input);
        for output in outputs.chars() {
            let (after, name) = match output {
                'r' => (&[][..], "frames.yuv"),
                'p' => (&[][..], "%02d.png"),
                _ => (
                    &["-c:v", "libx264", "-preset", "ultrafast"][..],
                    "encode.mp4",
                ),
            };
            let counted = limited(&f, &input, before, after, name);
            assert_eq!(counted, expected, "{list:?} {extension} {before:?} {name}");
        }
    }
    // FFmpeg drops a first frame that starts before the edit list does.
    let (joined, cut) = (f.dir.join("joined.mp4"), f.dir.join("cut.mp4"));
    join_parts(&f, &["a", "b"], &joined);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-ss", "0.05", "-i"])
            .arg(&joined)
            .args(["-c", "copy"])
            .arg(&cut),
    );
    for name in ["frames.yuv", "%02d.png"] {
        assert_eq!(
            limited(&f, &cut, &["-t", "0.85"], &[], name),
            [18, 18],
            "{name}"
        );
    }
}

/// Before the first stated colours, FFmpeg has those that it found when it opened
/// the file, which depends on every track, so the first ones stated never start the
/// limit anew. Later changes do.
#[test]
fn input_limits_take_the_first_stated_colours_as_known_whichever_decoder_runs() {
    let Some(f) = fixture("limit-first") else {
        return;
    };
    let fallback = cfg!(feature = "ffmpeg-fallback");
    let x264 = ["-c:v", "libx264", "-threads", "1", "-bf"];
    let x265 = "log-level=none:repeat-headers=1:pools=none:frame-threads=1";
    // Whether FFmpeg decodes the first pictures when it opens the file.
    for (codec, options, ahead, decoded) in [
        ("h264", [&x264[..], &["0"]].concat(), true, true),
        ("reordered h264", [&x264[..], &["2"]].concat(), false, true),
        (
            "av1",
            [
                &["-c:v", "libsvtav1", "-preset", "12"][..],
                &["-svtav1-params", "lp=1"],
            ]
            .concat(),
            true,
            fallback || cfg!(any(feature = "native-av1", feature = "dav1d")),
        ),
        (
            "vp9",
            [
                &["-c:v", "libvpx-vp9", "-deadline", "realtime"][..],
                &["-cpu-used", "8"],
            ]
            .concat(),
            false,
            fallback || cfg!(any(feature = "native-vp9", feature = "libvpx")),
        ),
        (
            "hevc",
            vec!["-c:v", "libx265", "-x265-params", x265],
            false,
            fallback || cfg!(feature = "native-hevc"),
        ),
    ] {
        if !decoded {
            continue;
        }
        for (name, frames, matrix, range) in [
            ("open", 6, "unknown", "unknown"),
            ("long", 50, "unknown", "unknown"),
            ("ranged", 50, "unknown", "tv"),
            ("a", 20, "smpte170m", "tv"),
            ("b", 20, "bt709", "tv"),
            ("full", 20, "bt709", "pc"),
        ] {
            // With primaries, H.264 states the range too.
            let primaries = if name == "ranged" { "bt709" } else { matrix };
            let of = format!("colorspace={matrix}:color_primaries={primaries}:color_trc={matrix}");
            let source = format!("testsrc2=size=64x48:rate=10,setparams=range={range}:{of}");
            checked(
                Command::new(f.oracle.ffmpeg())
                    .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                    .args(["-frames:v", &frames.to_string(), "-pix_fmt", "yuv420p"])
                    .args(["-color_range", range])
                    .args(&options)
                    .args(["-g", "50"])
                    .arg(f.dir.join(format!("{name}.mkv"))),
            );
        }
        let fragments = &["-movflags", "frag_keyframe+empty_moov"][..];
        // These always state a range, and a new one counts.
        let ranged = matches!(codec, "av1" | "vp9" | "hevc");
        for (parts, flags, late_sound, before, ours, known) in [
            (
                &["open", "a"][..],
                fragments,
                false,
                &["-t", "0.95"][..],
                10,
                ahead,
            ),
            (&["open", "a"], &[], true, &["-t", "0.95"], 10, ahead),
            (
                &["open", "a", "b"],
                fragments,
                false,
                &["-t", "2.65"],
                46,
                true,
            ),
            (
                &["ranged", "full"],
                fragments,
                false,
                &["-t", "5.25"],
                70,
                true,
            ),
            (
                &["open", "full"],
                fragments,
                false,
                &["-t", "0.95"][..],
                if ranged { 16 } else { 10 },
                ahead || ranged,
            ),
            // H.264 and AV1 keep the matrix here, VP9 and HEVC have none, and HEVC has
            // the next one in the last pictures.
            (
                &["a", "open", "full"],
                fragments,
                false,
                &["-ss", "1.5", "-t", "0.45"],
                match codec {
                    "hevc" => 16,
                    "vp9" => 10,
                    _ => 5,
                },
                true,
            ),
            // FFmpeg never looks that far, and counts anew.
            (&["long", "a"], fragments, false, &["-t", "5.25"], 53, false),
        ] {
            // A second copy would state the colours that FFmpeg finds.
            let input = f.dir.join("input.mp4");
            let list = parts.iter().map(|part| format!("file '{part}.mkv'\n"));
            std::fs::write(f.dir.join("list"), list.collect::<String>()).unwrap();
            let mut copy = Command::new(f.oracle.ffmpeg());
            copy.args(["-v", "error", "-y", "-f", "concat", "-i"])
                .arg(f.dir.join("list"));
            if late_sound {
                copy.args(["-itsoffset", "2", "-f", "lavfi", "-i"]);
                copy.args(["sine=r=48000:d=1", "-c:a", "aac"]);
            }
            checked(copy.args(["-c:v", "copy"]).args(flags).arg(&input));
            for name in ["frames.yuv", "%02d.png"] {
                let [counted, theirs] = limited(&f, &input, before, &[], name);
                let label = format!("{codec} {parts:?} {late_sound} {name}: FFmpeg {theirs}");
                assert_eq!(counted, ours, "{label}");
                assert_eq!(counted == theirs, known, "{label}");
            }
        }
    }
}

/// Writes the Matroska files `parts` one after the other, as they are coded.
fn join_parts(f: &Fixture, parts: &[&str], output: &Path) {
    let list: String = (parts.iter())
        .map(|part| format!("file '{part}.mkv'\n"))
        .collect();
    join_listed(f, &list, &[], output);
}

/// Writes the files of a `list` for FFmpeg's concat demuxer one after the other.
fn join_listed(f: &Fixture, list: &str, flags: &[&str], output: &Path) {
    std::fs::write(f.dir.join("list"), list).unwrap();
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-f", "concat", "-i"])
            .arg(f.dir.join("list"))
            .args(["-c", "copy"])
            .args(flags)
            .arg(output),
    );
}

/// The samples of CoreAV's and the pinned FFmpeg's encode of `input`, whatever
/// colours they state, which have to be the `expected` ones.
fn encodes_in_one_matrix(
    f: &Fixture,
    input: &Path,
    [before, after]: [&[&str]; 2],
    expected: &str,
    label: &str,
) -> [Vec<u8>; 2] {
    let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
    own.arg("ffmpeg");
    let pinned = Command::new(f.oracle.ffmpeg());
    [(own, "ours.mp4"), (pinned, "theirs.mp4")].map(|(mut program, name)| {
        let output = f.dir.join(name);
        checked(
            program
                .args(["-v", "error", "-y"])
                .args(before)
                .arg("-i")
                .arg(input)
                .args(after)
                .args(["-c:v", "libx264", "-crf", "1"])
                .arg(&output)
                .env_remove("COREAV_STRICT_SAFE")
                .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                .env("COREAV_X264", f.dir.join("no-x264-program"))
                .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
        );
        let entries = "stream=color_range,color_space,color_primaries,color_transfer";
        let listed = checked(
            Command::new(f.oracle.ffprobe())
                .args(["-v", "error", "-of", "default=nk=1:nw=1"])
                .args(["-show_entries", entries])
                .arg(&output),
        );
        let listed = String::from_utf8(listed).unwrap().replace('\n', " ");
        assert_eq!(listed.trim(), expected, "{label}: {name}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-vf", "setparams=range=tv:colorspace=bt709"])
                .args(["-f", "rawvideo", "-"]),
        )
    })
}

/// Every frame differs by less than 1.5 on average.
fn differ_by_rounding(ours: &[u8], theirs: &[u8], frame: usize, label: &str) {
    assert_eq!(ours.len(), theirs.len(), "{label}");
    let pairs = ours.chunks(frame).zip(theirs.chunks(frame));
    for (index, (ours, theirs)) in pairs.enumerate() {
        let sum: u64 = (ours.iter().zip(theirs))
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        assert!(2 * sum < 3 * frame as u64, "{label} {index}: {sum}");
    }
}

/// `-ss` before `-i` can start at a keyframe without a parameter set of its
/// own, as one that starts an open group of pictures. FFmpeg then goes by the
/// configuration record, also where that states other colours than the file's
/// first keyframe, and by the shape of a pixel in it. At one whose parameter set
/// states no colours it goes by those of the file's first keyframe. After a
/// keyframe of an intra refresh it gives no picture before they are right, which
/// here is where the second part starts.
#[test]
fn seeks_start_in_the_colours_that_ffmpeg_starts_in_whichever_decoder_runs() {
    let Some(f) = fixture("seek-colours") else {
        return;
    };
    let stated = |name: &str, [matrix, other]: [&str; 2], range: &str, x264: &str| {
        let source = "testsrc2=size=64x48:rate=10:duration=3";
        let of = format!("colorspace={matrix}:color_primaries={other}:color_trc={other}");
        let source = format!("{source},setparams=range={range}:{of}");
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
                .args(["-pix_fmt", "yuv420p", "-color_range", range])
                .args(["-c:v", "libx264", "-bf", "2", "-g", "10"])
                .args(["-threads", "1", "-x264-params", x264])
                .arg(f.dir.join(name)),
        );
    };
    let part = |name: &str, matrix: &str, range: &str, x264: &str| {
        stated(name, [matrix; 2], range, x264);
    };
    let open = "open-gop=1:scenecut=0";
    // FFmpeg writes no `colr` box for these.
    stated("a-matrix.mkv", ["bt709", "unknown"], "tv", open);
    stated("b-matrix.mkv", ["smpte170m", "unknown"], "tv", open);
    part("a.mkv", "bt709", "tv", open);
    part("b.mkv", "smpte170m", "tv", open);
    part("d.mkv", "unknown", "unknown", open);
    part("full.mkv", "bt709", "pc", open);
    let eight = "open-gop=1:scenecut=0:keyint=8";
    part("eight-a.mkv", "bt709", "tv", eight);
    part("eight-b.mkv", "smpte170m", "tv", eight);
    part("refresh-d.mkv", "unknown", "unknown", "intra-refresh=1");
    part("refresh-c.mkv", "smpte170m", "pc", "intra-refresh=1");
    // A refresh takes longer than the rest of the part after its last keyframe.
    let late = "intra-refresh=1:keyint=14";
    part("late-d.mkv", "unknown", "unknown", late);
    part("late-c.mkv", "smpte170m", "pc", late);
    part("late-full.mkv", "bt709", "pc", late);
    part("late-a.mkv", "bt709", "tv", late);
    let whole = f.dir.join("whole.mp4");
    join_parts(&f, &["a", "d", "b"], &whole);
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-ss", "3.05", "-i"])
            .arg(&whole)
            .args(["-c", "copy"])
            .arg(f.dir.join("cut.mp4")),
    );
    let clip = |name: &str, start: &str| {
        checked(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .arg("clip")
                .arg(&whole)
                .arg(f.dir.join(name))
                .args(["--start", start, "--audio", "none"]),
        );
    };
    join_parts(&f, &["a", "b"], &whole);
    clip("clip.mp4", "3.05");
    join_parts(&f, &["a-matrix", "b-matrix", "d"], &whole);
    clip("silent.mp4", "3.05");
    // The first part ends with a group of pictures that isn't whole.
    join_parts(&f, &["eight-a", "eight-b"], &whole);
    clip("eight.mp4", "2.05");
    join_parts(&f, &["full", "a"], &f.dir.join("range.mp4"));
    let refresh = ["refresh-d", "refresh-c"];
    join_parts(&f, &refresh, &f.dir.join("refresh.mkv"));
    // FFmpeg misses the change of range here too.
    let late = [["late-d", "late-c"], ["late-full", "late-a"]];
    join_parts(&f, &late[0], &f.dir.join("late.mkv"));
    join_parts(&f, &late[1], &f.dir.join("late-range.mkv"));
    // Whether an encode of the file is native, and what it states.
    for (name, seek, stated) in [
        ("cut.mp4", "1.5", None),
        ("clip.mp4", "0.5", Some("tv smpte170m smpte170m smpte170m")),
        ("clip.mp4", "1.5", Some("tv bt709 bt709 bt709")),
        ("silent.mp4", "3.5", Some("tv smpte170m unknown unknown")),
        ("silent.mp4", "4.5", Some("tv bt709 unknown unknown")),
        ("eight.mp4", "1.8", Some("tv smpte170m smpte170m smpte170m")),
        ("range.mp4", "1.5", Some("pc bt709 bt709 bt709")),
        ("refresh.mkv", "3", Some("tv smpte170m smpte170m smpte170m")),
        ("late.mkv", "3.05", Some("pc smpte170m smpte170m smpte170m")),
        ("late-range.mkv", "3.05", Some("pc bt709 bt709 bt709")),
    ] {
        let label = format!("{name} {seek}");
        let (input, before) = (f.dir.join(name), ["-ss", seek]);
        let raw = |program: &mut Command| {
            checked(
                program
                    .args(["-v", "error", "-ss", seek, "-i"])
                    .arg(&input)
                    .args(["-f", "rawvideo", "-"])
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            )
        };
        let ours = raw(Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffmpeg"));
        let theirs = raw(&mut Command::new(f.oracle.ffmpeg()));
        differ_by_rounding(&ours, &theirs, 64 * 48 * 3 / 2, &label);
        if let Some(stated) = stated {
            let [ours, theirs] = encodes_in_one_matrix(&f, &input, [&before, &[]], stated, &label);
            differ_by_rounding(&ours, &theirs, 64 * 48 * 3 / 2, &label);
        }
    }
}

/// x265 can repeat its parameter sets at every keyframe. After a copy to
/// MPEG-TS its message about the encoder comes twice, before the picture.
#[cfg(any(feature = "native-hevc", feature = "ffmpeg-fallback"))]
#[test]
fn raw_frames_follow_colours_stated_far_before_the_picture_whichever_decoder_runs() {
    let Some(f) = fixture("far-colours") else {
        return;
    };
    for (part, matrix) in ["bt709", "smpte170m"].into_iter().enumerate() {
        let source = "testsrc2=size=64x48:rate=10:duration=1";
        let filter = format!("setparams=range=tv:colorspace={matrix}");
        let encoded = f.dir.join(format!("{part}.mp4"));
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", source])
                .args(["-vf", &filter, "-colorspace", matrix])
                .args(["-pix_fmt", "yuv420p", "-c:v", "libx265", "-threads", "1"])
                .args(["-x265-params", "log-level=0:repeat-headers=1:keyint=5"])
                .arg(&encoded),
        );
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-y", "-i"])
                .arg(&encoded)
                .args(["-c", "copy"])
                .arg(f.dir.join(format!("{part}.ts"))),
        );
    }
    let [first, second] = ["0.ts", "1.ts"].map(|name| f.dir.join(name));
    let input = f.dir.join("input.mkv");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-y", "-i"])
            .arg(format!("concat:{}|{}", first.display(), second.display()))
            .args(["-c", "copy"])
            .arg(&input),
    );
    for seek in ["0", "0.7", "1.2"] {
        let raw = |program: &mut Command, output: &str| {
            checked(
                program
                    .args(["-v", "error", "-y", "-ss", seek, "-i"])
                    .arg(&input)
                    .args(["-f", "rawvideo"])
                    .arg(f.dir.join(output))
                    .env_remove("COREAV_STRICT_SAFE")
                    .env("COREAV_FFMPEG", f.oracle.ffmpeg())
                    .env("COREAV_FALLBACK", f.dir.join("must-not-run")),
            );
            std::fs::read(f.dir.join(output)).unwrap()
        };
        let mut own = Command::new(env!("CARGO_BIN_EXE_coreav"));
        let ours = raw(own.arg("ffmpeg"), "ours.yuv");
        let theirs = raw(&mut Command::new(f.oracle.ffmpeg()), "theirs.yuv");
        let frame = 64 * 48 * 3 / 2;
        assert_eq!(ours.len(), theirs.len(), "{seek}");
        assert!(ours.len() > 7 * frame, "{seek}");
        let pairs = ours.chunks(frame).zip(theirs.chunks(frame));
        for (index, (ours, theirs)) in pairs.enumerate() {
            let sum: u64 = (ours.iter().zip(theirs))
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            assert!(2 * sum < 3 * frame as u64, "{seek} {index}: {sum}");
        }
    }
}

/// FFmpeg as the decoder keeps writing the first pixel format, whatever it
/// says about a frame, so what follows can't be read. Before the first image,
/// samples of a high bit depth go to FFmpeg.
#[test]
#[cfg(all(
    feature = "ffmpeg-fallback",
    not(any(feature = "native-vp9", feature = "libvpx")),
    not(any(feature = "native-av1", feature = "dav1d"))
))]
fn a_new_pixel_format_ends_images_whichever_decoder_runs() {
    let Some(f) = fixture("image-formats") else {
        return;
    };
    let parts = [("64x48", "yuv444p"), ("96x64", "yuv420p")];
    let chroma = joined(&f, "formats.webm", "libvpx-vp9", &parts);
    let parts = [("64x48", "yuv420p"), ("96x64", "yuv420p10le")];
    let depth = joined(&f, "depths.mp4", "libsvtav1", &parts);
    let cases = [
        (&chroma, "0", 1),
        (&chroma, "1.4", 1),
        (&depth, "0", 1),
        (&depth, "1.4", 4),
    ];
    for (input, seek, expected) in cases {
        let mut child = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-v", "error", "-y", "-i"])
            .arg(input)
            .args(["-ss", seek])
            .arg(f.dir.join("%03d.bmp"))
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FFMPEG", f.oracle.ffmpeg())
            .env("COREAV_FALLBACK", f.dir.join("must-not-run"))
            .spawn()
            .unwrap();
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(60) {
                child.kill().unwrap();
                panic!("{input:?} {seek}: waits for a frame that doesn't come");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(expected), "{input:?} {seek}");
    }
}

/// Everything else FFmpeg can write to such a pipe still comes from it.
#[test]
fn image_pipes_outside_the_native_set_reach_the_pinned_ffmpeg() {
    let Some(f) = fixture("image2pipe-fallback") else {
        return;
    };
    let whole = std::fs::read(&f.input).unwrap();
    let still = f.dir.join("still.png");
    let damaged = f.dir.join("damaged.mp4");
    let unknown = f.dir.join("unknown.gif");
    for path in [&still, &unknown] {
        checked(
            Command::new(f.oracle.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&f.input)
                .args(["-frames:v", "1"])
                .arg(path),
        );
    }
    // The first picture is cut to nothing readable; its boxes stay whole.
    let data = whole.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    let mut bytes = whole;
    bytes[data..data + 900].fill(0xff);
    std::fs::write(&damaged, bytes).unwrap();
    let audio = f.dir.join("audio.m4a");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .args(["anullsrc=r=48000:cl=mono:d=1", "-c:a", "aac"])
            .arg(&audio),
    );
    let png = &["-c:v", "png"][..];
    for (input, codec) in [
        (&f.input, &[][..]),
        (&f.input, &["-c:v", "rawvideo"]),
        (&f.input, &["-c:v", "png", "-update", "0"]),
        (&f.input, &["-c:v", "png", "-vn"]),
        (&f.input, &["-c:v", "png", "-ss", "100"]),
        (&f.input, &["-c:v", "bmp", "-map", "0:v:1"]),
        (&audio, &[]),
        (&audio, &["-c:v", "rawvideo"]),
        (&audio, &["-c:v", "copy"]),
        (&audio, png),
        (&still, png),
        (&unknown, png),
        (&damaged, png),
    ] {
        let run = |command: &mut Command| {
            let output = command
                .args(["-v", "error", "-i"])
                .arg(input)
                .args(codec)
                .args(["-f", "image2pipe", "-"])
                .output()
                .unwrap();
            (output.status.code(), output.stdout)
        };
        let reference = run(&mut Command::new(f.oracle.ffmpeg()));
        let handed = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
            .arg("ffmpeg")
            .env_remove("COREAV_STRICT_SAFE")
            .env("COREAV_FALLBACK", f.oracle.ffmpeg()));
        assert!(handed == reference, "{} {codec:?}", input.display());
    }
}
