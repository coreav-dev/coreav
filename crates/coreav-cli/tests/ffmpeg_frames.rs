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
            .arg(if name == "-" {
                PathBuf::from("-")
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
    assert_eq!(f.success(&["-f", "rawvideo"], "-"), reference);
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
        (vec!["-pix_fmt", "rgb24"], "conversion.yuv"),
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

#[test]
fn y4m_refuses_autorotation_that_would_misstate_chroma_siting() {
    let Some(mut f) = fixture("rotation") else {
        return;
    };
    let input = f.dir.join("turned.mp4");
    checked(
        Command::new(f.oracle.ffmpeg())
            .args(["-v", "error", "-display_rotation:v:0", "180", "-i"])
            .arg(&f.input)
            .args(["-c", "copy"])
            .arg(&input),
    );
    f.input = input;
    assert_eq!(f.coreav(&[], "turned.y4m").status.code(), Some(4));
    assert!(!f.dir.join("turned.y4m").exists());
    checked(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg", "-noautorotate", "-i"])
            .arg(&f.input)
            .arg(f.dir.join("unturned.y4m")),
    );
    assert_eq!(
        f.decode("unturned.y4m", "yuv420p"),
        f.decode("input.mp4", "yuv420p")
    );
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
    use std::os::unix::fs::PermissionsExt as _;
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
    let marker = f.dir.join("fallback-ran");
    let fallback = f.dir.join("ffmpeg");
    std::fs::write(
        &fallback,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(f.dir.join("kept"), b"kept").unwrap();
    std::os::unix::fs::symlink("kept", f.dir.join(format!("{frames}.png"))).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i"])
        .arg(&input)
        .arg(f.dir.join("%d.png"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .env("COREAV_FALLBACK", &fallback)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(f.dir.join(format!("{}.png", frames - 1)).exists());
    assert!(!marker.exists());
    assert_eq!(std::fs::read(f.dir.join("kept")).unwrap(), b"kept");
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
