//! `coreav transcode` end to end (`docs/design/transcode.md`): usage and
//! rejected files always; with the pinned FFmpeg
//! (`/opt/coreav-oracle-bin`, or `COREAV_FFMPEG`), the pinned x264
//! (`/opt/coreav-oracle-bin/x264`, or `COREAV_X264`) and the fixtures of
//! `scripts/gen-fixtures.sh` (`COREAV_FIXTURES`, else
//! `/opt/coreav-fixtures`), transcodes of the fixtures with both encoders,
//! each summary validated against `docs/schema/transcode-v1.schema.json`,
//! and the output checked against `ffprobe` of the source: the frame count
//! and every frame's time from the first, the audio packets' data and
//! times, and a clean decode. Fixture and optional encoder selection may
//! skip; real FFmpeg work requires the shared qualified pair.
#![cfg(feature = "transcode")]
#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

#[allow(dead_code)]
mod schema;

#[path = "support/bounded.rs"]
mod bounded;
#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod iso_movies;

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const TRANSCODE_SCHEMA: &str = include_str!("../../../docs/schema/transcode-v1.schema.json");

/// What `COREAV_FALLBACK` names for the `coreav ffmpeg` commands: no
/// program, so that a command `coreav ffmpeg` refuses stays refused (exit
/// status 4) instead of running FFmpeg in its place, while the pinned FFmpeg
/// still decodes and encodes, which strict-safe mode would refuse too
/// (`docs/design/compat-cli.md`, "Fallback to FFmpeg").
const NO_FALLBACK: &str = "/nonexistent/coreav-fallback";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_coreav")
}

/// A new, empty directory for one test.
fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("transcode-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The pinned FFmpeg and its ffprobe.
fn ffmpeg() -> Option<(PathBuf, PathBuf)> {
    let pair = test_oracle::require();
    Some((pair.ffmpeg().to_path_buf(), pair.ffprobe().to_path_buf()))
}

/// The pinned x264.
fn x264() -> Option<PathBuf> {
    let path = std::env::var_os("COREAV_X264")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/coreav-oracle-bin/x264"));
    path.is_file().then_some(path)
}

fn fixtures() -> Option<PathBuf> {
    let dir = std::env::var_os("COREAV_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/coreav-fixtures"));
    dir.join("basic.mp4").is_file().then_some(dir)
}

/// The programs and fixtures the fixture tests need, or why they skip.
struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    x264: PathBuf,
    fixtures: PathBuf,
}

/// Whether a missing program or fixture fails the test instead of skipping
/// it: in CI, or with `COREAV_REQUIRE_FFMPEG` set.
fn required() -> bool {
    std::env::var_os("CI").is_some() || std::env::var_os("COREAV_REQUIRE_FFMPEG").is_some()
}

/// Skips, or fails when the tools are [`required`].
fn missing(why: &str) -> Option<Tools> {
    assert!(!required(), "{why}");
    eprintln!("skipping: {why}");
    None
}

fn tools() -> Option<Tools> {
    let Some((ffmpeg, ffprobe)) = ffmpeg() else {
        return missing("no pinned ffmpeg and ffprobe (set COREAV_FFMPEG)");
    };
    let Some(x264) = x264() else {
        return missing("no pinned x264 (set COREAV_X264)");
    };
    let Some(fixtures) = fixtures() else {
        return missing("no fixtures (set COREAV_FIXTURES)");
    };
    Some(Tools {
        ffmpeg,
        ffprobe,
        x264,
        fixtures,
    })
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn transcode(tools: Option<&Tools>, args: &[&str]) -> Run {
    let mut command = Command::new(bin());
    command.arg("transcode").args(args);
    if let Some(tools) = tools {
        // The fallback decoder's FFmpeg.
        command.env("COREAV_FFMPEG", &tools.ffmpeg);
    }
    let out = bounded::output(&mut command, None, std::time::Duration::from_secs(90)).unwrap();
    Run {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

/// The encoder arguments of each program.
fn encoders(tools: &Tools) -> Vec<(&'static str, Vec<String>)> {
    vec![
        (
            "x264",
            vec![
                "--encoder".into(),
                "x264".into(),
                "--x264".into(),
                tools.x264.to_str().unwrap().into(),
            ],
        ),
        (
            "ffmpeg",
            vec![
                "--encoder".into(),
                "ffmpeg".into(),
                "--ffmpeg".into(),
                tools.ffmpeg.to_str().unwrap().into(),
            ],
        ),
    ]
}

fn probe_json(tools: &Tools, args: &[&str], path: &Path) -> Value {
    let out = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "ffprobe {args:?} {}", path.display());
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The video frames' times (`best_effort_timestamp`, in the stream's time
/// base) of the first video stream, and that time base.
fn frame_times(tools: &Tools, path: &Path) -> (Vec<i64>, String) {
    let frames = probe_json(
        tools,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp:stream=time_base",
        ],
        path,
    );
    let times = frames["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["best_effort_timestamp"].as_i64().unwrap())
        .collect();
    let base = probe_json(
        tools,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base",
        ],
        path,
    );
    (
        times,
        base["streams"][0]["time_base"]
            .as_str()
            .unwrap()
            .to_string(),
    )
}

/// Each audio stream's packets: (pts, duration, MD5 of the data).
fn audio_packets(tools: &Tools, path: &Path) -> Vec<(Option<i64>, Option<i64>, String)> {
    let packets = probe_json(
        tools,
        &[
            "-select_streams",
            "a",
            "-show_packets",
            "-show_data_hash",
            "MD5",
            "-show_entries",
            "packet=stream_index,pts,duration,data_hash",
        ],
        path,
    );
    packets["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["pts"].as_i64(),
                p["duration"].as_i64(),
                p["data_hash"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// `ffmpeg -v error -i OUT -map 0:v -f null -` exits 0 and prints nothing
/// (bar B1).
fn decodes_cleanly(tools: &Tools, path: &Path) {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v", "-f", "null", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", path.display());
    assert!(
        out.stderr.is_empty(),
        "{}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// No spool or temporary file is left in `dir`.
fn nothing_left(dir: &Path) {
    let left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// Seconds per tick of an `ffprobe` time base, `N/D`.
fn seconds(base: &str) -> f64 {
    let (n, d) = base.split_once('/').unwrap();
    n.parse::<f64>().unwrap() / d.parse::<f64>().unwrap()
}

fn relative(times: &[i64]) -> Vec<i64> {
    times.iter().map(|t| t - times[0]).collect()
}

#[test]
fn usage_and_rejected_files() {
    let dir = dir("usage");
    let junk = dir.join("junk.bin");
    std::fs::write(&junk, b"RIFF\x24\x00\x00\x00AVI LIST").unwrap();
    let out = dir.join("out.mp4");
    let junk_s = junk.to_str().unwrap();
    let out_s = out.to_str().unwrap();
    let run = transcode(None, &[junk_s, out_s]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(run.stdout.is_empty());
    let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
    assert_eq!(error["schema"], "coreav.error/1");
    assert_eq!(error["kind"], "unsupported_container");
    assert!(!out.exists());
    nothing_left(&dir);
    for bad in [
        &["--scale", "0:120"][..],
        &["--scale", "-3:120"],
        &["--scale", "320"],
        &["--crf", "52"],
        &["--crf", "20", "--bitrate", "500"],
        &["--bitrate", "0"],
        &["--preset", "quick"],
        &["--audio", "mp3"],
        &["--encoder", "x265"],
        &["--threads", "0"],
        &["--audio-bitrate", "64"],
        &["--audio", "opus", "--audio-bitrate", "5"],
        &["--audio", "opus", "--audio-bitrate", "511"],
        &["--audio", "aac", "--audio-bitrate", "15"],
        &["--audio", "aac", "--audio-bitrate", "513"],
        &["--audio", "none", "--audio-bitrate", "64"],
    ] {
        let mut args = vec![junk_s, out_s];
        args.extend_from_slice(bad);
        let run = transcode(None, &args);
        assert_eq!(run.code, 2, "{bad:?}: {}", run.stderr);
    }
    // Without the libopus feature, Opus audio is refused before the input
    // is read.
    let run = transcode(None, &[junk_s, out_s, "--audio", "opus"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
    if cfg!(feature = "libopus") {
        assert_eq!(error["kind"], "unsupported_container");
    } else {
        assert_eq!(error["kind"], "unsupported_feature");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("libopus feature")
        );
    }
    assert!(!out.exists());
    // The output may not be the input, standard output, or an existing
    // file without --force.
    assert_eq!(transcode(None, &[junk_s, junk_s]).code, 2);
    assert_eq!(transcode(None, &[junk_s, "-"]).code, 2);
    std::fs::write(&out, b"keep").unwrap();
    assert_eq!(transcode(None, &[junk_s, out_s]).code, 2);
    assert_eq!(std::fs::read(&out).unwrap(), b"keep");
    // The help says what the command is.
    let help = Command::new(bin())
        .args(["transcode", "--help"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("xperimental"));
}

/// The fixtures every decoder build decodes (H.264), and those that need
/// the fallback or dav1d.
fn cases() -> Vec<&'static str> {
    let mut cases = vec![
        // B-frames (has_b_frames 2), with AAC.
        "basic.mp4",
        // Variable frame rate: 24 frames 40 ms apart, then 120 ms.
        "vfr.mp4",
        // A display matrix, kept.
        "rotate_ccw90.mp4",
        // An empty edit before the video.
        "edit_list.mp4",
        // An open GOP.
        "clip_open_gop.mp4",
        "basic.mov",
    ];
    if cfg!(feature = "ffmpeg-fallback") {
        cases.push("hevc_hvc1.mp4");
    }
    if cfg!(any(feature = "ffmpeg-fallback", feature = "libvpx")) {
        // VP9 and Opus in WebM.
        cases.push("browser.webm");
    }
    if cfg!(any(feature = "ffmpeg-fallback", feature = "dav1d")) {
        cases.push("av1.mp4");
    }
    cases
}

#[test]
fn fixtures_keep_their_frames_times_and_audio() {
    let Some(tools) = tools() else { return };
    let schema: Value = serde_json::from_str(TRANSCODE_SCHEMA).unwrap();
    let dir = dir("fixtures");
    for name in cases() {
        let source = tools.fixtures.join(name);
        let (source_times, source_base) = frame_times(&tools, &source);
        let source_audio = audio_packets(&tools, &source);
        let remuxed = dir.join(format!("{name}-remux.mp4"));
        let status = Command::new(bin())
            .arg("remux")
            .arg(&source)
            .arg(&remuxed)
            .arg("--force")
            .output()
            .unwrap();
        assert!(status.status.success(), "remux {name}");
        let remuxed_audio = audio_packets(&tools, &remuxed);
        for (encoder, args) in encoders(&tools) {
            let out = dir.join(format!("{name}-{encoder}.mp4"));
            let mut all = vec![
                source.to_str().unwrap(),
                out.to_str().unwrap(),
                "--preset",
                "veryfast",
            ];
            all.extend(args.iter().map(String::as_str));
            let run = transcode(Some(&tools), &all);
            assert_eq!(run.code, 0, "{name} {encoder}: {}", run.stderr);
            let summary: Value = serde_json::from_str(&run.stdout).unwrap();
            schema::validate(&summary, &schema, &schema, "$")
                .unwrap_or_else(|e| panic!("{name} {encoder}: {e}\n{summary:#}"));
            assert_eq!(summary["video"]["encoder"], encoder);
            // The default policy's order: CoreAV's own H.264 decoder first.
            if cfg!(feature = "native-h264") && summary["video"]["codec"] == "h264" {
                assert_eq!(summary["video"]["backend"], "native", "{name}");
            }
            let (times, base) = frame_times(&tools, &out);
            assert_eq!(
                summary["video"]["frames"].as_u64().unwrap(),
                source_times.len() as u64,
                "{name} {encoder}"
            );
            assert_eq!(times.len(), source_times.len(), "{name} {encoder}");
            // MP4 sources keep their time base, so the times are exact;
            // others within half a tick of the source's (bar B2).
            if base == source_base {
                assert_eq!(
                    relative(&times),
                    relative(&source_times),
                    "{name} {encoder}"
                );
            } else {
                let (s, o) = (seconds(&source_base), seconds(&base));
                for (a, b) in relative(&source_times).iter().zip(relative(&times)) {
                    let diff = (*a as f64 * s - b as f64 * o).abs();
                    assert!(diff <= s / 2.0 + 1e-9, "{name} {encoder}: {a} {b}");
                }
            }
            // The audio: the source's packets, timed as `coreav remux`
            // times them (bar B3).
            let audio = audio_packets(&tools, &out);
            let data = |p: &[(Option<i64>, Option<i64>, String)]| -> Vec<String> {
                p.iter().map(|x| x.2.clone()).collect()
            };
            assert_eq!(data(&audio), data(&source_audio), "{name} {encoder}");
            assert_eq!(audio, remuxed_audio, "{name} {encoder}");
            let streams = probe_json(
                &tools,
                &["-show_entries", "stream=codec_name,profile"],
                &out,
            );
            assert_eq!(streams["streams"][0]["codec_name"], "h264", "{name}");
            decodes_cleanly(&tools, &out);
            nothing_left(&dir);
        }
    }
}

/// B-frames in an MP4 without composition offsets (raw H.264 that FFmpeg
/// wrote to MP4 with stream copy): the samples' times are their decode
/// times, so the frames come out of the decoder with times out of order.
/// Every presented frame is encoded, given the presented times in
/// increasing order, where dropping each frame whose time is not above
/// the last one's would drop half of them.
#[test]
fn times_in_decode_order_keep_every_frame() {
    let Some(tools) = tools() else { return };
    let dir = dir("decode-order");
    let source = tools.fixtures.join("size_inband_sps.mp4");
    let (source_times, _) = frame_times(&tools, &source);
    // The presented samples' times: the media edit starts at 0.
    let packets = probe_json(
        &tools,
        &["-select_streams", "v:0", "-show_entries", "packet=pts,dts"],
        &source,
    );
    let mut expected: Vec<i64> = packets["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            assert_eq!(p["pts"], p["dts"], "the fixture has composition offsets");
            p["pts"].as_i64().unwrap()
        })
        .filter(|t| *t >= 0)
        .collect();
    expected.sort_unstable();
    assert_eq!(expected.len(), source_times.len());
    for (encoder, args) in encoders(&tools) {
        let out = dir.join(format!("{encoder}.mp4"));
        let mut all = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--preset",
            "ultrafast",
        ];
        all.extend(args.iter().map(String::as_str));
        let run = transcode(Some(&tools), &all);
        assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(summary["video"]["dropped_frames"], 0, "{encoder}");
        let (times, _) = frame_times(&tools, &out);
        assert_eq!(relative(&times), relative(&expected), "{encoder}");
        decodes_cleanly(&tools, &out);
    }
}

/// WebM blocks whose millisecond times repeat (bursts of three frames
/// 40 ms apart, at 0, 0, 0, 40, 40, 40, ... ms): every frame is encoded,
/// each repeat one tick after the frame before, where dropping each frame
/// whose time is not above the last one's dropped two thirds of them.
#[test]
fn repeated_webm_times_keep_every_frame() {
    // VP8 decodes through libvpx, else the fallback.
    if !cfg!(any(feature = "ffmpeg-fallback", feature = "libvpx")) {
        return;
    }
    let backend = if cfg!(feature = "libvpx") {
        "libvpx"
    } else {
        "ffmpeg"
    };
    let Some(tools) = tools() else { return };
    let dir = dir("repeated-times");
    let source = dir.join("repeated-source.webm");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=64x48:rate=30,settb=1/10000,setpts=floor(N/3)*400+mod(N\\,3)")
        .args(["-frames:v", "12", "-fps_mode", "passthrough"])
        .args(["-enc_time_base:v", "1/10000"])
        .args(["-c:v", "libvpx", "-pix_fmt", "yuv420p"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let (source_times, base) = frame_times(&tools, &source);
    assert_eq!(base, "1/1000");
    assert_eq!(
        source_times,
        [0, 0, 0, 40, 40, 40, 80, 80, 80, 120, 120, 120]
    );
    for (encoder, args) in encoders(&tools) {
        let out = dir.join(format!("{encoder}.mp4"));
        let mut all = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--preset",
            "ultrafast",
        ];
        all.extend(args.iter().map(String::as_str));
        let run = transcode(Some(&tools), &all);
        assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(summary["video"]["frames"], 12, "{encoder}");
        assert_eq!(summary["video"]["dropped_frames"], 0, "{encoder}");
        assert_eq!(summary["video"]["backend"], backend, "{encoder}");
        let (times, base) = frame_times(&tools, &out);
        assert_eq!(base, "1/1000", "{encoder}");
        assert_eq!(
            relative(&times),
            [0, 1, 2, 40, 41, 42, 80, 81, 82, 120, 121, 122],
            "{encoder}"
        );
        decodes_cleanly(&tools, &out);
    }
    nothing_left(&dir);
}

#[test]
fn rotation_is_kept() {
    let Some(tools) = tools() else { return };
    let dir = dir("rotation");
    let out = dir.join("out.mp4");
    let source = tools.fixtures.join("rotate_ccw90.mp4");
    let encoder = encoders(&tools).remove(1).1;
    let mut args = vec![source.to_str().unwrap(), out.to_str().unwrap()];
    args.extend(encoder.iter().map(String::as_str));
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let rotation = |path: &Path| {
        probe_json(
            &tools,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream_side_data=rotation",
            ],
            path,
        )["streams"][0]["side_data_list"][0]["rotation"]
            .clone()
    };
    assert_eq!(rotation(&out), rotation(&source));
    assert_eq!(rotation(&out), 90);
}

#[test]
fn scale_bitrate_and_no_audio() {
    let Some(tools) = tools() else { return };
    let dir = dir("options");
    let source = tools.fixtures.join("basic.mp4");
    let (source_times, _) = frame_times(&tools, &source);
    for (encoder, args) in encoders(&tools) {
        // -2:120 of 320x240: 160x120, square pixels.
        let out = dir.join(format!("scaled-{encoder}.mp4"));
        let mut all = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--scale",
            "-2:120",
            "--bitrate",
            "300",
            "--audio",
            "none",
        ];
        all.extend(args.iter().map(String::as_str));
        let run = transcode(Some(&tools), &all);
        assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(summary["video"]["width"], 160);
        assert_eq!(summary["video"]["height"], 120);
        assert_eq!(summary["video"]["sample_aspect"], Value::Null);
        assert_eq!(summary["audio"], serde_json::json!([]));
        assert_eq!(summary["dropped"][0]["stream_index"], 1);
        assert_eq!(summary["dropped"][0]["reason"], "not_selected");
        let streams = probe_json(
            &tools,
            &["-show_entries", "stream=codec_type,width,height"],
            &out,
        );
        let streams = streams["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 1, "{encoder}: video only");
        assert_eq!(streams[0]["width"], 160);
        assert_eq!(streams[0]["height"], 120);
        let (times, _) = frame_times(&tools, &out);
        assert_eq!(relative(&times), relative(&source_times));
        decodes_cleanly(&tools, &out);
    }
    // A size that changes the shape of the pixel grid: the sample aspect
    // ratio keeps the display aspect ratio, as FFmpeg's scale filter does.
    let out = dir.join("stretched.mp4");
    let encoder = encoders(&tools).remove(0).1;
    let mut all = vec![
        source.to_str().unwrap(),
        out.to_str().unwrap(),
        "--scale",
        "-2:122",
    ];
    all.extend(encoder.iter().map(String::as_str));
    let run = transcode(Some(&tools), &all);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let summary: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary["video"]["width"], 162);
    assert_eq!(summary["video"]["sample_aspect"], "244:243");
    let streams = probe_json(
        &tools,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=sample_aspect_ratio",
        ],
        &out,
    );
    assert_eq!(streams["streams"][0]["sample_aspect_ratio"], "244:243");
    // An odd size for 4:2:0 is refused before the encoder starts.
    let odd = dir.join("odd.mp4");
    let mut all = vec![
        source.to_str().unwrap(),
        odd.to_str().unwrap(),
        "--scale",
        "-1:121",
    ];
    all.extend(encoder.iter().map(String::as_str));
    let run = transcode(Some(&tools), &all);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
    assert_eq!(error["kind"], "unsupported_feature");
    assert!(!odd.exists());
    nothing_left(&dir);
}

#[test]
fn unscaled_encoding_preserves_declared_sar_without_changing_scale() {
    let pair = test_oracle::require();
    let x264 = x264().expect("the pinned x264 program is required");
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let owner = Fixture(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("transcode-declared-sar-{}", std::process::id())),
    );
    std::fs::create_dir(&owner.0).unwrap();
    let tools = Tools {
        ffmpeg: pair.ffmpeg().to_path_buf(),
        ffprobe: pair.ffprobe().to_path_buf(),
        x264,
        fixtures: owner.0.clone(),
    };
    let capture = |command: &mut Command| {
        bounded::output(command, None, std::time::Duration::from_secs(90)).unwrap()
    };
    let pasp = |path: &Path| {
        let bytes = std::fs::read(path).unwrap();
        let movie = coreav_isobmff::probe(
            coreav_isobmff::SliceSource::new(&bytes),
            &coreav_isobmff::Limits::default(),
            &coreav_isobmff::Allowlist::default(),
        )
        .unwrap();
        assert_eq!(movie.tracks.len(), 1);
        movie.tracks[0].description.pixel_aspect
    };
    let exact = |output: &Path, reference: &Path| {
        let compare = capture(Command::new("python3")
            .args(["-I", "-c", "import os,pathlib,sys; sys.path.insert(0,sys.argv[1]); import decoded_output; verdict,reason=decoded_output.compare(pathlib.Path(sys.argv[2]),pathlib.Path(sys.argv[3]),sys.argv[4],sys.argv[5],dict(os.environ),pathlib.Path(sys.argv[6]),registered_codecs=('h264',)); print(verdict,reason); assert verdict=='verified',reason"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/compat-corpus"))
            .arg(output)
            .arg(reference)
            .arg(&tools.ffmpeg)
            .arg(&tools.ffprobe)
            .arg(&owner.0));
        assert!(
            compare.status.success(),
            "{}: {} {}",
            output.display(),
            String::from_utf8_lossy(&compare.stdout),
            String::from_utf8_lossy(&compare.stderr)
        );
    };
    let mut encoded_outputs = 0;
    let mut strict_refusals = 0;
    for (name, declaration, ratio) in [
        ("square", "1", Some((1, 1))),
        ("nonsquare", "4/3", Some((4, 3))),
        ("absent", "0", None),
    ] {
        let source = owner.0.join(format!("{name}.mp4"));
        let made = capture(
            Command::new(&tools.ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=size=96x64:rate=10,setsar={declaration}"))
                .args([
                    "-frames:v",
                    "7",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-an",
                ])
                .arg(&source),
        );
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        assert_eq!(pasp(&source), ratio);
        let reference = owner.0.join(format!("{name}-reference.mp4"));
        let made = capture(
            Command::new(&tools.ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&source)
                .args(["-an", "-c:v", "libx264"])
                .arg(&reference),
        );
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        for (encoder, encoder_args) in encoders(&tools) {
            for scale in [None, Some("96:64"), Some("64:32")] {
                let output = owner.0.join(format!(
                    "{name}-{encoder}-{}.mp4",
                    scale.unwrap_or("unscaled").replace(':', "x")
                ));
                let mut args = vec![
                    source.to_str().unwrap().to_owned(),
                    output.to_str().unwrap().to_owned(),
                    "--audio".into(),
                    "none".into(),
                ];
                args.extend(encoder_args.clone());
                if let Some(scale) = scale {
                    args.extend(["--scale".into(), scale.into()]);
                }
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                let run = transcode(Some(&tools), &args);
                assert_eq!(run.code, 0, "{name}/{encoder}/{scale:?}: {}", run.stderr);
                let summary: Value = serde_json::from_str(&run.stdout).unwrap();
                let expected = match scale {
                    None => ratio,
                    Some("96:64") => ratio.filter(|(n, d)| n != d),
                    Some(_) if ratio == Some((4, 3)) => None,
                    Some(_) => Some((3, 4)),
                };
                let text = expected.map(|(n, d)| format!("{n}:{d}"));
                assert_eq!(summary["video"]["sample_aspect"], serde_json::json!(text));
                assert_eq!(summary["video"]["frames"], 7);
                assert_eq!(pasp(&output), expected);
                let extracted = capture(
                    Command::new(&tools.ffmpeg)
                        .args(["-v", "error", "-i"])
                        .arg(&output)
                        .args(["-map", "0:v:0", "-c:v", "copy", "-an", "-f", "h264", "-"]),
                );
                assert!(extracted.status.success());
                let mut annexb = coreav_transcode::annexb::AnnexBReader::new(Default::default());
                annexb.push(&extracted.stdout).unwrap();
                annexb.finish().unwrap();
                assert_eq!(
                    annexb.config().unwrap().sample_aspect_ratio,
                    if encoder == "ffmpeg" {
                        Some((1, 1))
                    } else {
                        expected
                            .map(|(n, d)| (u16::try_from(n).unwrap(), u16::try_from(d).unwrap()))
                    },
                    "{name}/{encoder}/{scale:?}"
                );
                if scale.is_none() && ratio.is_some() {
                    exact(&output, &reference);
                }
                encoded_outputs += 1;
            }
        }
        for strict in [false, true] {
            let output = owner.0.join(format!("{name}-compat-{strict}.mp4"));
            let mut command = Command::new(bin());
            if strict {
                command.arg("--strict-safe");
            }
            let run = capture(
                command
                    .args(["ffmpeg", "-i"])
                    .arg(&source)
                    .arg("-an")
                    .arg(&output)
                    .env("COREAV_FFMPEG", &tools.ffmpeg)
                    .env("COREAV_X264", &tools.x264)
                    .env("COREAV_FALLBACK", NO_FALLBACK),
            );
            if strict && !coreav_worker::enforces_memory_limit() {
                assert_eq!(run.status.code(), Some(4));
                assert!(run.stdout.is_empty());
                assert_eq!(run.stderr, b"coreav ffmpeg: strict-safe: no enforceable memory limit for the sandbox on this platform, so it starts no sandboxed decoder or encoder, or run without --strict-safe and COREAV_STRICT_SAFE\n");
                assert!(!output.exists());
                strict_refusals += 1;
                continue;
            }
            if strict && !cfg!(feature = "native-h264") {
                assert_eq!(run.status.code(), Some(4));
                assert!(!output.exists());
                strict_refusals += 1;
                continue;
            }
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
            assert!(run.stdout.is_empty());
            assert_eq!(pasp(&output), ratio);
            if ratio.is_some() {
                exact(&output, &reference);
            }
            encoded_outputs += 1;
        }
    }
    assert_eq!(encoded_outputs + strict_refusals, 24);
    assert_eq!(
        strict_refusals,
        if cfg!(feature = "native-h264") && coreav_worker::enforces_memory_limit() {
            0
        } else {
            3
        }
    );
    eprintln!(
        "SAR matrix: {encoded_outputs} encoded outputs, {strict_refusals} strict-safe refusals"
    );
}

#[test]
fn an_edit_list_that_trims_the_start() {
    let Some(tools) = tools() else { return };
    let dir = dir("trimmed");
    // `ffmpeg -ss` with stream copy keeps the frames from the keyframe
    // before 0.3 s and an edit list that starts at 0.38 s.
    let source = dir.join("trimmed-source.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-y", "-ss", "0.3", "-i"])
        .arg(tools.fixtures.join("basic.mp4"))
        .args(["-c", "copy"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let (source_times, _) = frame_times(&tools, &source);
    let source_audio = audio_packets(&tools, &source);
    let out = dir.join("out.mp4");
    let encoder = encoders(&tools).remove(1).1;
    let mut args = vec![source.to_str().unwrap(), out.to_str().unwrap()];
    args.extend(encoder.iter().map(String::as_str));
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (times, _) = frame_times(&tools, &out);
    assert_eq!(relative(&times), relative(&source_times));
    assert_eq!(audio_packets(&tools, &out), source_audio);
    // The first video frame and the first audio packet are where the
    // source has them.
    let first = |path: &Path, stream: &str, show: &str, list: &str, field: &str| {
        let entries = format!("{}={field}", &list[..list.len() - 1]);
        let v = probe_json(
            &tools,
            &["-select_streams", stream, show, "-show_entries", &entries],
            path,
        );
        v[list][0][field].clone()
    };
    for (stream, show, list, field) in [
        (
            "v:0",
            "-show_frames",
            "frames",
            "best_effort_timestamp_time",
        ),
        ("a:0", "-show_packets", "packets", "pts_time"),
    ] {
        assert_eq!(
            first(&out, stream, show, list, field),
            first(&source, stream, show, list, field),
            "{stream}"
        );
    }
    decodes_cleanly(&tools, &out);
    nothing_left(&dir);
}

/// MD5 of `ffmpeg -i PATH -map 0:v ARGS -`: the video as decoded frames
/// (`-f framemd5`, the hashes only) or as its H.264 stream.
fn video_md5(tools: &Tools, path: &Path, args: &[&str]) -> String {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v"])
        .args(args)
        .arg("-")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", path.display());
    let text = if args.contains(&"framemd5") {
        // Only the frames' hashes: the header names the time base.
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.rsplit(',').next().unwrap().trim().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes()
    } else {
        out.stdout
    };
    // A short, stable digest for the messages (not cryptographic).
    format!(
        "{:x}",
        text.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        })
    )
}

/// A variable-rate source: the encoder gets the frames' own times, as
/// libx264 gets them from `ffmpeg -c:v libx264` on the source itself, so
/// the encode is the baseline's: the same H.264 stream with the ffmpeg
/// encoder, the same decoded frames with x264 (whose headers differ).
#[test]
fn variable_rate_sources_encode_as_ffmpeg_does() {
    encodes_as_ffmpeg_does("vfr.mp4");
}

/// A source of one frame: no times to find a rate from, so FFmpeg is told
/// the source's (`coreav-transcode`'s `rawmkv`), as it finds it in the
/// source itself, and the encode is the baseline's.
#[test]
fn a_single_frame_encodes_as_ffmpeg_does() {
    encodes_as_ffmpeg_does("codec_h264_one_frame.mp4");
}

fn encodes_as_ffmpeg_does(name: &str) {
    let Some(tools) = tools() else { return };
    let dir = dir(name);
    let source = tools.fixtures.join(name);
    let baseline = dir.join("baseline.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-y", "-noautorotate", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:0",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-fps_mode",
            "passthrough",
        ])
        .arg(&baseline)
        .status()
        .unwrap();
    assert!(status.success());
    let stream = ["-c", "copy", "-f", "h264"];
    let frames = ["-f", "framemd5"];
    for (encoder, args) in encoders(&tools) {
        let out = dir.join(format!("{encoder}.mp4"));
        let mut all = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--preset",
            "veryfast",
        ];
        all.extend(args.iter().map(String::as_str));
        let run = transcode(Some(&tools), &all);
        assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
        assert_eq!(
            video_md5(&tools, &out, &frames),
            video_md5(&tools, &baseline, &frames),
            "{encoder}: the decoded frames"
        );
        if encoder == "ffmpeg" {
            assert_eq!(
                video_md5(&tools, &out, &stream),
                video_md5(&tools, &baseline, &stream),
                "the H.264 stream"
            );
        }
        decodes_cleanly(&tools, &out);
        nothing_left(&dir);
    }
}

/// x264's settings string (`options: ...` of its SEI message) in the H.264
/// stream of `path`.
fn x264_options(tools: &Tools, path: &Path) -> String {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v", "-c", "copy", "-f", "h264", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", path.display());
    let start = out
        .stdout
        .windows(9)
        .position(|w| w == b"options: ")
        .unwrap_or_else(|| panic!("no x264 settings string in {}", path.display()));
    out.stdout[start..]
        .iter()
        .take_while(|b| (b' '..=b'~').contains(*b))
        .map(|b| char::from(*b))
        .collect()
}

/// Sources below 25 frames a second: x264 then takes a minimum GOP length
/// below its default 25, from the rate FFmpeg finds for the stream
/// (`r_frame_rate`), and both encoders must be given the baseline's. In
/// the Matroska file the frames are 50 ms apart and `DefaultDuration`
/// says 100 ms, which FFmpeg takes; in the MP4 file the rate is the
/// frames' own.
#[test]
fn the_minimum_gop_follows_the_rate_ffmpeg_finds() {
    let Some(tools) = tools() else { return };
    let dir = dir("min-keyint");
    let ffmpeg = |args: &[&str]| {
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    };
    let made = |rate: u32, path: &Path| {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=64x48:rate={rate}"),
            "-frames:v",
            "30",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ]);
    };
    let ten = dir.join("ten.mkv");
    made(10, &ten);
    let declared = dir.join("declared.mkv");
    ffmpeg(&[
        "-i",
        ten.to_str().unwrap(),
        "-c",
        "copy",
        "-bsf:v",
        "setts=ts=TS/2",
        declared.to_str().unwrap(),
    ]);
    let five = dir.join("five.mp4");
    made(5, &five);
    let fragmented = dir.join("fragmented.mp4");
    ffmpeg(&[
        "-i",
        five.to_str().unwrap(),
        "-c",
        "copy",
        "-movflags",
        "empty_moov+frag_keyframe",
        "-frag_duration",
        "200000",
        fragmented.to_str().unwrap(),
    ]);
    let skipped = dir.join("unlisted-track.mkv");
    ffmpeg(&[
        "-i",
        five.to_str().unwrap(),
        "-map",
        "0:v",
        "-map",
        "0:v",
        "-c",
        "copy",
        // Random IDs can hold the bytes searched for below.
        "-fflags",
        "+bitexact",
        skipped.to_str().unwrap(),
    ]);
    let mut bytes = std::fs::read(&skipped).unwrap();
    let track_type = bytes.windows(3).position(|w| w == [0x83, 0x81, 1]).unwrap();
    bytes[track_type + 2] = 3;
    std::fs::write(&skipped, bytes).unwrap();
    for (source, rate, keyint_min) in [
        (&declared, "10/1", 10),
        (&five, "5/1", 5),
        (&fragmented, "5/1", 5),
        (&skipped, "5/1", 5),
    ] {
        let probed = probe_json(&tools, &["-show_entries", "stream=r_frame_rate"], source);
        assert_eq!(probed["streams"][0]["r_frame_rate"], rate);
        let own = Command::new(bin())
            .args([
                "ffprobe",
                "-v",
                "error",
                "-show_entries",
                "stream=r_frame_rate",
                "-of",
                "json",
            ])
            .arg(source)
            .output()
            .unwrap();
        assert!(own.status.success());
        let own: Value = serde_json::from_slice(&own.stdout).unwrap();
        assert_eq!(own["streams"][0]["r_frame_rate"], rate);
        let baseline = dir.join("baseline.mp4");
        ffmpeg(&[
            "-noautorotate",
            "-i",
            source.to_str().unwrap(),
            "-map",
            "0:0",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-fps_mode",
            "passthrough",
            baseline.to_str().unwrap(),
        ]);
        let expected = x264_options(&tools, &baseline);
        assert!(
            expected.contains(&format!(" keyint_min={keyint_min} ")),
            "{expected}"
        );
        for (encoder, args) in encoders(&tools) {
            let out = source.with_extension(format!("{encoder}.mp4"));
            let mut all = vec![
                source.to_str().unwrap(),
                out.to_str().unwrap(),
                "--preset",
                "veryfast",
            ];
            all.extend(args.iter().map(String::as_str));
            let run = transcode(Some(&tools), &all);
            assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
            if source == &skipped {
                let summary: Value = serde_json::from_str(&run.stdout).unwrap();
                assert_eq!(summary["video"]["stream_index"], 1);
            }
            assert_eq!(
                x264_options(&tools, &out),
                expected,
                "{encoder}: {}",
                source.display()
            );
        }
    }
    nothing_left(&dir);
}

#[test]
fn unsnapped_h264_times_keep_the_vui_rate() {
    let Some(tools) = tools() else { return };
    let dir = dir("vui-rate");
    let source = dir.join("source.mp4");
    let irregular = dir.join("irregular.mp4");
    for args in [
        vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=5",
            "-frames:v",
            "30",
            "-c:v",
            "libx264",
            source.to_str().unwrap(),
        ],
        vec![
            "-i",
            source.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:v",
            "setts=ts=N*N*500+N*17",
            irregular.to_str().unwrap(),
        ],
    ] {
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let own = Command::new(bin())
        .args([
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "stream=r_frame_rate",
            "-of",
            "json",
        ])
        .arg(&irregular)
        .output()
        .unwrap();
    assert!(own.status.success());
    let own: Value = serde_json::from_slice(&own.stdout).unwrap();
    assert_eq!(own["streams"][0]["r_frame_rate"], "10/1");
    for (encoder, args) in encoders(&tools) {
        let out = dir.join(format!("{encoder}.mp4"));
        let mut all = vec![irregular.to_str().unwrap(), out.to_str().unwrap()];
        all.extend(args.iter().map(String::as_str));
        let run = transcode(Some(&tools), &all);
        assert_eq!(run.code, 0, "{encoder}: {}", run.stderr);
        assert!(x264_options(&tools, &out).contains(" keyint_min=10 "));
    }
    nothing_left(&dir);
}

/// A stand-in encoder: a `/bin/sh` script given as the x264 program. A
/// child process writes it, so this process never holds it open for
/// writing: a child another test forks would inherit that descriptor until
/// its exec, and running the script meanwhile fails with ETXTBSY.
#[cfg(unix)]
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(format!("{name}.sh"));
    let out = bounded::output(
        Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .env("PATH", "/usr/bin:/bin"),
        Some(format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{body}\n").into_bytes()),
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    path
}

#[cfg(unix)]
#[test]
fn hostile_encoders_end_in_an_error_and_leave_nothing() {
    let Some(tools) = tools() else { return };
    let dir = dir("hostile");
    let scripts = dir.join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    // One real picture of the right size: fewer pictures than frames.
    let one = scripts.join("one.h264");
    let picture = bounded::output(
        Command::new(&tools.ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-f",
                "h264",
            ])
            .arg(&one),
        None,
        std::time::Duration::from_secs(60),
    )
    .unwrap();
    assert!(
        picture.status.success(),
        "{}",
        String::from_utf8_lossy(&picture.stderr)
    );
    let cases = [
        (
            "garbage",
            "cat > /dev/null\nprintf 'this is not H.264 at all'".to_owned(),
        ),
        ("nothing", "cat > /dev/null".to_owned()),
        (
            "too_few",
            format!("cat > /dev/null\ncat '{}'", one.display()),
        ),
        (
            "fails",
            "cat > /dev/null\necho 'broken' >&2\nexit 3".to_owned(),
        ),
        ("exits_early", "head -c 1000 > /dev/null\nexit 0".to_owned()),
    ];
    let source = tools.fixtures.join("basic.mp4");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    for (name, body) in cases {
        let program = script(&scripts, name, &body);
        let out = out_dir.join(format!("{name}.mp4"));
        let run = transcode(
            Some(&tools),
            &[
                source.to_str().unwrap(),
                out.to_str().unwrap(),
                "--encoder",
                "x264",
                "--x264",
                program.to_str().unwrap(),
                "--timeout",
                "60",
            ],
        );
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        assert!(run.stdout.is_empty(), "{name}");
        let error: Value = serde_json::from_str(run.stderr.trim())
            .unwrap_or_else(|e| panic!("{name}: {e}: {}", run.stderr));
        assert_eq!(error["schema"], "coreav.error/1", "{name}");
        assert_eq!(error["kind"], "decode", "{name}: {error}");
        assert!(
            error["message"].as_str().unwrap().starts_with("encoding:"),
            "{name}: {error}"
        );
        assert!(!out.exists(), "{name}");
        nothing_left(&out_dir);
    }
    // An encoder that never ends is stopped at the deadline.
    let program = script(&scripts, "hangs", "cat > /dev/null\nsleep 600");
    let out = out_dir.join("hangs.mp4");
    let start = std::time::Instant::now();
    let run = transcode(
        Some(&tools),
        &[
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--encoder",
            "x264",
            "--x264",
            program.to_str().unwrap(),
            "--timeout",
            "3",
        ],
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(run.code, 1, "{}", run.stderr);
    let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
    assert_eq!(error["kind"], "limit", "{error}");
    assert_eq!(error["limit"], "timeout", "{error}");
    assert!(!out.exists());
    nothing_left(&out_dir);
    // No encoder program at all.
    let run = transcode(
        Some(&tools),
        &[
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--encoder",
            "x264",
            "--x264",
            "/nonexistent/x264",
        ],
    );
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(!out.exists());
    nothing_left(&out_dir);
}

#[test]
#[cfg(feature = "native-h264")]
fn ffmpeg_default_video_encoder_applies_options() {
    let (ffmpeg, ffprobe) = ffmpeg().unwrap();
    let Some(x264) = x264() else {
        assert!(!required(), "no pinned x264 (set COREAV_X264)");
        eprintln!("skipping: no pinned x264 (set COREAV_X264)");
        return;
    };
    let dir = dir("ffmpeg-default-video-options");
    let successful = |command: &mut Command| {
        let result = bounded::output(command, None, std::time::Duration::from_secs(30)).unwrap();
        assert!(result.status.success(), "{result:?}");
        result.stdout
    };
    let tools = Tools {
        ffmpeg,
        ffprobe,
        x264,
        fixtures: dir.clone(),
    };
    let source = dir.join("source.mp4");
    let generated = Command::new(&tools.ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=0.8",
            "-an",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-bf",
            "0",
        ])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    for (case, options, width, height) in [
        ("size", vec!["-s", "64x48"], 64, 48),
        (
            "faststart",
            vec!["-movflags", "faststart", "-pix_fmt", "yuv420p"],
            64,
            48,
        ),
        ("crop", vec!["-vf", "crop=32:24:0:0"], 32, 24),
        ("crop-offset", vec!["-filter:v", "crop=32:24:16:8"], 32, 24),
        ("quality", vec!["-crf", "19", "-preset", "fast"], 64, 48),
        ("passthrough", vec!["-fps_mode", "passthrough"], 64, 48),
    ] {
        let implicit = dir.join(format!("{case}-implicit.mp4"));
        let explicit = dir.join(format!("{case}-explicit.mp4"));
        for (path, codec) in [(&implicit, false), (&explicit, true)] {
            let mut command = Command::new(bin());
            command.arg("ffmpeg").arg("-i").arg(&source);
            if codec {
                command.args(["-c:v", "libx264"]);
            }
            let result = command
                .args(if codec && case == "size" {
                    &[]
                } else {
                    options.as_slice()
                })
                .args(["-threads", "1"])
                .arg(path)
                .env("COREAV_X264", &tools.x264)
                .env("COREAV_FFMPEG", NO_FALLBACK)
                .env("COREAV_FALLBACK", NO_FALLBACK)
                .env("COREAV_STRICT_SAFE", "0")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{case}, explicit={codec}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        assert_eq!(
            std::fs::read(&implicit).unwrap(),
            std::fs::read(&explicit).unwrap(),
            "{case}"
        );
        let probe = probe_json(&tools, &["-show_streams", "-count_frames"], &implicit);
        assert_eq!(probe["streams"][0]["codec_name"], "h264");
        assert_eq!(probe["streams"][0]["width"], width);
        assert_eq!(probe["streams"][0]["height"], height);
        assert_eq!(probe["streams"][0]["nb_read_frames"], "8");
        decodes_cleanly(&tools, &implicit);
        let reference = dir.join(format!("{case}-reference.mp4"));
        successful(
            Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&source)
                .args(&options)
                .args(["-threads", "1"])
                .arg(&reference),
        );
        let decoded = |path: &Path| {
            successful(
                Command::new(&tools.ffmpeg)
                    .args(["-v", "error", "-i"])
                    .arg(path)
                    .args(["-map", "0:v:0", "-f", "framemd5", "-"]),
            )
        };
        assert_eq!(decoded(&implicit), decoded(&reference), "{case}");
        let fields = [
            "-count_frames",
            "-show_entries",
            "stream=codec_name,width,height,sample_aspect_ratio,nb_read_frames",
        ];
        assert_eq!(
            probe_json(&tools, &fields, &implicit),
            probe_json(&tools, &fields, &reference),
            "{case}"
        );
    }
    for options in [
        vec!["-vf", "scale=32:24"],
        vec!["-filter:v", "scale=32:24"],
        vec!["-s", "32x24"],
        vec!["-b:v", "100k"],
        vec![
            "-vf",
            "scale=32:24",
            "-movflags",
            "faststart",
            "-pix_fmt",
            "yuv420p",
        ],
        vec!["-c", "copy", "-vf", "scale=32:24"],
        vec!["-c:v", "copy", "-crf", "19"],
        vec!["-c:v", "libx264", "-c", "copy", "-s", "32x24"],
        vec!["-c:v:1", "libx264", "-c:v:0", "copy", "-preset", "fast"],
        vec!["-vf", "fps=5"],
        vec!["-vf", "hflip"],
        vec!["-pix_fmt", "yuv444p"],
    ] {
        let output = dir.join("refused.mp4");
        std::fs::write(&output, b"existing output").unwrap();
        let result = Command::new(bin())
            .arg("ffmpeg")
            .arg("-y")
            .arg("-i")
            .arg(&source)
            .args(&options)
            .arg(&output)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", NO_FALLBACK)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .env("COREAV_STRICT_SAFE", "0")
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(4),
            "{options:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
    }
    for options in [
        vec!["-vf", "scale=32:24"],
        vec!["-filter:v", "scale=32:24"],
        vec!["-s", "32x24"],
        vec!["-b:v", "100k"],
    ] {
        let expected = dir.join("fallback-reference.mp4");
        successful(
            Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-v", "error", "-y", "-i"])
                .arg(&source)
                .args(&options)
                .args(["-threads", "1"])
                .arg(&expected),
        );
        let output = dir.join("fallback.mp4");
        let log = dir.join("fallback.log");
        std::fs::write(&output, b"existing output").unwrap();
        let result = Command::new(bin())
            .args(["ffmpeg", "-y", "-i"])
            .arg(&source)
            .args(&options)
            .args(["-threads", "1"])
            .arg(&output)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", NO_FALLBACK)
            .env("COREAV_FALLBACK", &tools.ffmpeg)
            .env("COREAV_FALLBACK_LOG", &log)
            .env("COREAV_STRICT_SAFE", "0")
            .output()
            .unwrap();
        assert!(result.status.success(), "{options:?}: {result:?}");
        assert!(!std::fs::read(&log).unwrap().is_empty());
        assert_eq!(
            std::fs::read(output).unwrap(),
            std::fs::read(expected).unwrap(),
            "{options:?}"
        );
    }
    nothing_left(&dir);
}

/// `coreav ffmpeg` with `-c:v libx264` (`docs/design/transcode.md`,
/// "Through `coreav ffmpeg`"): the video's encode with copied audio, or
/// default AAC when this build decodes the source; unsupported commands
/// refuse at exit status 4 with nothing written.
#[test]
fn ffmpeg_libx264_commands_run_the_pipeline() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libx264");
    let run = |words: &str, source: &str, out: &Path| {
        let mut command = Command::new(bin());
        command
            .arg("ffmpeg")
            .args(words.split(' ').map(|w| match w {
                "IN" => tools.fixtures.join(source).into_os_string(),
                "OUT" => out.as_os_str().to_owned(),
                _ => w.into(),
            }))
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK);
        let out = command.output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let out = dir.join("out.mp4");
    let (code, stderr) = run(
        "-i IN -c:v libx264 -preset veryfast -crf 23 -c:a copy OUT",
        "basic.mp4",
        &out,
    );
    assert_eq!(code, 0, "{stderr}");
    let streams = probe_json(
        &tools,
        &["-show_entries", "stream=codec_type,codec_name"],
        &out,
    );
    let kinds: Vec<(&str, &str)> = streams["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["codec_type"].as_str().unwrap(),
                s["codec_name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(kinds, [("video", "h264"), ("audio", "aac")]);
    assert_eq!(
        audio_packets(&tools, &out),
        audio_packets(&tools, &tools.fixtures.join("basic.mp4"))
    );
    decodes_cleanly(&tools, &out);
    std::fs::remove_file(&out).unwrap();
    for (words, source, expected) in [
        (
            "-i IN -c:v libx264 OUT",
            "rotate_ccw90.mp4",
            if cfg!(feature = "aac") { 0 } else { 4 },
        ),
        ("-i IN -an -c:v libx264 OUT", "vfr.mp4", 0),
        ("-i IN -an -c:v libx264 -fps_mode vfr OUT", "vfr.mp4", 0),
        ("-i IN -c:v libx264 OUT", "browser.webm", 0),
        ("-i IN -an -c:v libx264 OUT", "edit_list.mp4", 0),
        ("-i IN -an -c:v libx264 OUT", "size_inband_sps.mp4", 4),
        ("-i IN -an -c:v libx264 OUT", "timecode.mov", 4),
        ("-i IN -c:v libx264 -pix_fmt yuv444p OUT", "basic.mp4", 4),
        ("-i IN -c:v libx264 -vf hflip OUT", "basic.mp4", 4),
        (
            "-i IN -c:v libx264 OUT",
            "basic.mp4",
            if cfg!(feature = "aac") { 0 } else { 4 },
        ),
        ("-i IN -c copy -crf 20 OUT", "basic.mp4", 4),
    ] {
        let (code, stderr) = run(words, source, &out);
        assert_eq!(code, expected, "{words} on {source}: {stderr}");
        if expected == 4 {
            assert!(!out.exists(), "{words} on {source}");
        } else {
            let mut streams = vec![("video", "h264"), ("audio", "aac")];
            streams.truncate(if words.contains(" -an ") { 1 } else { 2 });
            let streams = streams
                .iter()
                .map(|(kind, name)| serde_json::json!({"codec_type": kind, "codec_name": name}));
            assert_eq!(
                probe_json(
                    &tools,
                    &["-show_entries", "stream=codec_type,codec_name"],
                    &out
                )["streams"],
                serde_json::Value::Array(streams.collect()),
            );
            decodes_cleanly(&tools, &out);
            std::fs::remove_file(&out).unwrap();
        }
    }
    let (code, stderr) = run("-i IN -an -c:v libx264 OUT", "chapters.mov", &out);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        probe_json(
            &tools,
            &["-show_entries", "stream=codec_type,codec_tag_string"],
            &out
        )["streams"],
        serde_json::json!([
            {"codec_type": "video", "codec_tag_string": "avc1"},
            {"codec_type": "data", "codec_tag_string": "text"},
        ]),
    );
    std::fs::remove_file(&out).unwrap();
    let (code, stderr) = run(
        "-noautorotate -i IN -an -c:v libx264 -preset ultrafast OUT",
        "rotate_ccw90.mp4",
        &out,
    );
    assert_eq!(code, 0, "{stderr}");
    let (code, stderr) = run(
        "-i IN -an -c:v libx264 -preset ultrafast -fps_mode passthrough OUT",
        "vfr.mp4",
        &dir.join("vfr.mp4"),
    );
    assert_eq!(code, 0, "{stderr}");
    nothing_left(&dir);
}

/// `coreav ffmpeg -c:v libx264` keeps a cover picture only where the
/// selection copies it, as the pinned `ffmpeg` does: on `basic.mp4` with a
/// JPEG cover picture, both list the same streams and the same cover
/// picture bytes. A selection that would encode the cover picture is
/// refused; `ffmpeg` fails on it.
#[test]
fn ffmpeg_libx264_keeps_a_cover_picture_only_when_it_is_copied() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libx264-cover");
    let ffmpeg = |args: &[&str]| {
        Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    };
    let basic = tools.fixtures.join("basic.mp4");
    assert!(ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=32x32",
        "-frames:v",
        "1",
        "cover.jpg"
    ]));
    assert!(ffmpeg(&[
        "-i",
        basic.to_str().unwrap(),
        "-i",
        "cover.jpg",
        "-map",
        "0:v",
        "-map",
        "0:a",
        "-map",
        "1",
        "-c",
        "copy",
        "-disposition:v:1",
        "attached_pic",
        "in.mp4"
    ]));
    let coreav = |words: &[&str], out: &str| {
        let out = Command::new(bin())
            .arg("ffmpeg")
            .args(["-y", "-i", "in.mp4"])
            .args(words)
            .arg(out)
            .current_dir(&dir)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // Each stream's type, codec and attached-picture flag, and the MD5 of
    // each attached picture's one packet.
    let listing = |name: &str| {
        let path = dir.join(name);
        let streams = probe_json(
            &tools,
            &[
                "-show_entries",
                "stream=codec_type,codec_name:stream_disposition=attached_pic",
            ],
            &path,
        );
        let packets = probe_json(
            &tools,
            &[
                "-show_data_hash",
                "MD5",
                "-show_entries",
                "packet=stream_index,data_hash",
            ],
            &path,
        );
        streams["streams"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, s)| {
                let picture = s["disposition"]["attached_pic"] == 1;
                let hash = packets["packets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| picture && p["stream_index"] == index)
                    .map(|p| p["data_hash"].as_str().unwrap().to_owned());
                (
                    s["codec_type"].as_str().unwrap().to_owned(),
                    s["codec_name"].as_str().unwrap().to_owned(),
                    picture,
                    hash,
                )
            })
            .collect::<Vec<_>>()
    };
    let cover = listing("in.mp4").into_iter().find(|s| s.2).unwrap();
    let encode = ["-c:v", "libx264", "-preset", "ultrafast"];
    let cases: [(&[&str], bool); 3] = [
        (&["-c:a", "copy"], false),
        (&["-map", "0:v:0", "-map", "0:a", "-c:a", "copy"], false),
        (&["-map", "0", "-c:v:1", "copy", "-c:a", "copy"], true),
    ];
    for (words, kept) in cases {
        let words: Vec<&str> = encode.iter().chain(words).copied().collect();
        let (code, stderr) = coreav(&words, "coreav.mp4");
        assert_eq!(code, 0, "{words:?}: {stderr}");
        let mut args = vec!["-i", "in.mp4"];
        args.extend_from_slice(&words);
        args.push("ffmpeg.mp4");
        assert!(ffmpeg(&args), "{words:?}");
        let listed = listing("coreav.mp4");
        assert_eq!(listed, listing("ffmpeg.mp4"), "{words:?}");
        assert_eq!(
            listed.iter().find(|s| s.2) == Some(&cover),
            kept,
            "{words:?}"
        );
        assert_eq!(listed.len(), if kept { 3 } else { 2 }, "{words:?}");
    }
    let words: Vec<&str> = encode
        .iter()
        .chain(&["-map", "0", "-c:a", "copy"])
        .copied()
        .collect();
    std::fs::remove_file(dir.join("coreav.mp4")).unwrap();
    let (code, stderr) = coreav(&words, "coreav.mp4");
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("encoding a cover picture"), "{stderr}");
    assert!(!dir.join("coreav.mp4").exists());
    let mut args = vec!["-i", "in.mp4"];
    args.extend_from_slice(&words);
    args.push("ffmpeg-encoded.mp4");
    assert!(!ffmpeg(&args));
}

/// A track matrix that is not a quarter turn (−45°): `ffmpeg` turns the
/// pixels unless `-noautorotate`, so `coreav ffmpeg` refuses it without
/// that option, and with it writes the matrix `ffmpeg` writes.
#[test]
fn ffmpeg_libx264_refuses_a_matrix_ffmpeg_would_apply() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libx264-matrix");
    let ffmpeg = |args: &[&str]| {
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg {args:?}");
    };
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (source, turned) = (path("source.mp4"), path("turned.mp4"));
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=s=64x48:d=1:r=25",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        &source,
    ]);
    ffmpeg(&[
        "-display_rotation",
        "-45",
        "-i",
        &source,
        "-c",
        "copy",
        &turned,
    ]);
    let coreav = |args: &[&str]| {
        let out = Command::new(bin())
            .arg("ffmpeg")
            .args(args)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let out = path("out.mp4");
    let (code, stderr) = coreav(&["-i", &turned, "-c:v", "libx264", &out]);
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("-noautorotate"), "{stderr}");
    assert!(!Path::new(&out).exists());
    let (code, stderr) = coreav(&["-noautorotate", "-i", &turned, "-c:v", "libx264", &out]);
    assert_eq!(code, 0, "{stderr}");
    let baseline = path("baseline.mp4");
    ffmpeg(&["-noautorotate", "-i", &turned, "-c:v", "libx264", &baseline]);
    let matrix = |file: &str| {
        probe_json(
            &tools,
            &["-select_streams", "v", "-show_entries", "stream_side_data"],
            Path::new(file),
        )["streams"][0]["side_data_list"]
            .clone()
    };
    assert_eq!(matrix(&out), matrix(&baseline));
    assert_eq!(matrix(&out)[0]["rotation"], -45);
    nothing_left(&dir);
}

/// Sources the pipeline would encode with another result than `ffmpeg`,
/// or fail on only after the encode, are refused before it: copied PCM
/// audio (MOV and Matroska), copied FLAC audio from MP4 (a codec the MP4
/// writer's allowlist leaves out), repeated frame times without
/// `-fps_mode passthrough`, an H.264 left crop, and a concat list.
#[test]
fn ffmpeg_libx264_refuses_before_encoding() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libx264-refusals");
    let ffmpeg = |args: &[&str]| {
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg {args:?}");
    };
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let video = ["-f", "lavfi", "-i", "testsrc=s=64x48:d=1:r=25"];
    let pcm = [
        "-f",
        "lavfi",
        "-i",
        "sine=d=1",
        "-c:v",
        "libx264",
        "-c:a",
        "pcm_s16le",
    ];
    let (mov, mkv, repeated) = (path("pcm.mov"), path("pcm.mkv"), path("repeated.mkv"));
    ffmpeg(&[&video[..], &pcm[..], &[mov.as_str()]].concat());
    ffmpeg(&[&video[..], &pcm[..], &[mkv.as_str()]].concat());
    let flac = path("flac.mp4");
    ffmpeg(
        &[
            &video[..],
            &[
                "-f", "lavfi", "-i", "sine=d=1", "-c:v", "libx264", "-c:a", "flac",
            ],
            &[flac.as_str()],
        ]
        .concat(),
    );
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=s=64x48:r=25,settb=1/1000,setpts=max(N-1\\,0)*40",
        "-frames:v",
        "10",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "libx264",
        "-bf",
        "0",
        &repeated,
    ]);
    let (times, _) = frame_times(&tools, Path::new(&repeated));
    assert_eq!(relative(&times)[..4], [0, 0, 40, 80]);
    let crop = tools.fixtures.join("size_left_crop.mp4");
    let out = path("out.mp4");
    for (source, why) in [
        (mov.as_str(), "copying audio the MP4 writer does not take"),
        (mkv.as_str(), "copying audio the MP4 writer does not take"),
        (flac.as_str(), "copying audio the MP4 writer does not take"),
        (repeated.as_str(), "not evenly spaced"),
        (crop.to_str().unwrap(), "cropped at its left or top edge"),
    ] {
        let run = Command::new(bin())
            .args([
                "ffmpeg", "-i", source, "-c:v", "libx264", "-c:a", "copy", &out,
            ])
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(4), "{source}: {stderr}");
        assert!(stderr.contains(why), "{source}: {stderr}");
        assert!(!Path::new(&out).exists(), "{source}");
    }
    let list = path("list.txt");
    std::fs::write(&list, format!("file '{mov}'\nfile '{mov}'\n")).unwrap();
    let run = Command::new(bin())
        .args(["ffmpeg", "-f", "concat", "-safe", "0", "-i", &list])
        .args(["-c:v", "libx264", "-c:a", "copy", &out])
        .env("COREAV_X264", &tools.x264)
        .env("COREAV_FALLBACK", NO_FALLBACK)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(4), "{stderr}");
    assert!(
        stderr.contains("encoding the files of a concat list"),
        "{stderr}"
    );
    assert!(!Path::new(&out).exists());
    nothing_left(&dir);
}

/// An HEVC stream whose conformance window leaves no picture is not valid
/// HEVC (ITU-T H.265 7.4.3.2.1): `coreav transcode`, `coreav thumbnail`
/// and `coreav ffmpeg` reject it as an invalid structure before decoding,
/// and write nothing.
#[test]
fn an_hevc_window_that_leaves_no_picture_is_rejected() {
    let Some(tools) = tools() else { return };
    let dir = dir("hevc-window");
    let out = dir.join("out.mp4");
    let out_s = out.to_str().unwrap();
    for name in ["size_hevc_window.mp4", "size_hevc_mixed_window.mp4"] {
        let source = tools.fixtures.join(name);
        let source_s = source.to_str().unwrap();
        let run = transcode(Some(&tools), &[source_s, out_s]);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
        assert_eq!(error["kind"], "invalid_structure", "{name}");
        assert!(!out.exists(), "{name}");
        let image = dir.join("out.png");
        let run = Command::new(bin())
            .args(["thumbnail", source_s, "-o"])
            .arg(&image)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(1), "{name}");
        let error: Value = serde_json::from_slice(&run.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_structure", "{name}");
        assert!(!image.exists(), "{name}");
        if !cfg!(feature = "ffmpeg-fallback") {
            // No decoder of this build takes HEVC: `coreav ffmpeg` refuses
            // the stream before the transcode reads it.
            continue;
        }
        let run = Command::new(bin())
            .args(["ffmpeg", "-i", source_s, "-c:v", "libx264", out_s])
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_STRICT_SAFE", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(1), "{name}: {stderr}");
        assert!(stderr.contains("invalid structure"), "{name}: {stderr}");
        assert!(!out.exists(), "{name}");
    }
    nothing_left(&dir);
}

/// In a build whose decoders do not take the source's video (here HEVC,
/// with the native H.264 decoder alone), the command is refused with exit
/// status 4, so the fallback hands it to FFmpeg.
#[test]
fn ffmpeg_libx264_refuses_video_no_decoder_takes() {
    if cfg!(feature = "ffmpeg-fallback") || cfg!(feature = "dav1d") {
        return;
    }
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libx264-no-decoder");
    let out = dir.join("out.mp4");
    let source = tools.fixtures.join("hevc_hvc1.mp4");
    let run = Command::new(bin())
        .args([
            "ffmpeg",
            "-i",
            source.to_str().unwrap(),
            "-an",
            "-c:v",
            "libx264",
        ])
        .arg(&out)
        .env("COREAV_X264", &tools.x264)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(4), "{stderr}");
    assert!(stderr.contains("no decoder for hevc"), "{stderr}");
    assert!(!out.exists());
    nothing_left(&dir);
}

/// A source of `name` made by the pinned FFmpeg: two seconds of H.264
/// (no B-frames) and a 440 Hz sine encoded with `audio`.
fn made(tools: &Tools, dir: &Path, name: &str, audio: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=160x120:rate=25:duration=2")
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2:sample_rate=48000",
        ])
        .args(["-c:v", "libx264", "-bf", "0", "-pix_fmt", "yuv420p"])
        .args(audio)
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "{name}");
    path
}

#[test]
fn ffmpeg_default_codecs_match_the_oracle() {
    let Some(tools) = tools() else { return };
    for muxer in ["mp4", "ipod"] {
        let help = Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-h", &format!("muxer={muxer}")])
            .output()
            .unwrap();
        assert!(help.status.success());
        let help = String::from_utf8(help.stdout).unwrap();
        assert!(help.contains("Default video codec: h264"), "{help}");
        assert!(help.contains("Default audio codec: aac"), "{help}");
    }
    let dir = dir("ffmpeg-default-codecs");
    let flac = made(&tools, &dir, "flac.mp4", &["-c:a", "flac"]);
    let basic = tools.fixtures.join("basic.mp4");
    let mut cases = vec![
        ("video-only", &basic, vec!["-an"]),
        ("audio-copy", &basic, vec!["-c:a", "copy"]),
        ("both-default", &flac, vec![]),
        ("video-default", &flac, vec!["-c:a", "aac"]),
        ("audio-default", &flac, vec!["-c:v", "libx264"]),
        ("last-copy", &basic, vec!["-c:v", "libx264", "-c", "copy"]),
    ];
    if cfg!(feature = "aac") {
        cases.push(("aac-source-default", &basic, vec!["-c:v", "libx264"]));
    }
    for (name, source, flags) in cases {
        let output = dir.join(format!("{name}.mp4"));
        let oracle = dir.join(format!("{name}-oracle.mp4"));
        let log = dir.join(format!("{name}-fallback.log"));
        let actual = Command::new(bin())
            .args(["ffmpeg", "-i"])
            .arg(source)
            .args(&flags)
            .arg(&output)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .env("COREAV_FALLBACK_LOG", &log)
            .output()
            .unwrap();
        assert!(
            actual.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert!(
            !log.exists() || std::fs::read(&log).unwrap().is_empty(),
            "{name}: fell back"
        );
        let expected = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
            .arg("-i")
            .arg(source)
            .args(&flags)
            .arg(&oracle)
            .output()
            .unwrap();
        assert!(
            expected.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&expected.stderr)
        );
        let fields = [
            "-show_entries",
            "stream=codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels",
        ];
        assert_eq!(
            probe_json(&tools, &fields, &output),
            probe_json(&tools, &fields, &oracle),
            "{name}"
        );
        assert_eq!(
            video_md5(&tools, &output, &["-f", "framemd5"]),
            video_md5(&tools, &oracle, &["-f", "framemd5"]),
            "{name}"
        );
        if name == "audio-copy" || name == "last-copy" {
            assert_eq!(
                audio_packets(&tools, &output),
                audio_packets(&tools, &oracle),
                "{name}"
            );
        } else if !flags.contains(&"-an") {
            let (actual, errors) = decoded_audio(&tools, &output);
            let (expected, oracle_errors) = decoded_audio(&tools, &oracle);
            assert!(errors.is_empty() && oracle_errors.is_empty(), "{name}");
            assert!(!actual.is_empty(), "{name}");
            assert_eq!(actual.len(), expected.len(), "{name}");
        }
        decodes_cleanly(&tools, &output);
    }
    nothing_left(&dir);
}

#[test]
fn ffmpeg_libx264_crop_matches_the_oracle() {
    let pair = test_oracle::require();
    let x264 = x264().expect("the pinned x264 program is required");
    let dir = dir("literal-crop");
    let capture = |command: &mut Command| {
        bounded::output(command, None, std::time::Duration::from_secs(90)).unwrap()
    };
    let successful = |command: &mut Command| {
        let result = capture(command);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    let source = dir.join("generated.mp4");
    successful(
        Command::new(pair.ffmpeg())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=10:duration=2",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&source),
    );
    let flags = [
        "-an",
        "-c:v",
        "libx264",
        "-f",
        "mp4",
        "-movflags",
        "+faststart",
        "-pix_fmt",
        "yuv420p",
    ];
    for (name, crop) in [
        ("origin", "crop=32:24:0:0"),
        ("offset", "crop=32:24:16:8"),
        ("aspect", "crop=32:16:16:8"),
        ("identity", "crop=64:48:0:0"),
    ] {
        let reference = dir.join(format!("{name}-reference.mp4"));
        successful(
            Command::new(pair.ffmpeg())
                .args(["-v", "error", "-i"])
                .arg(&source)
                .args(flags)
                .args(["-vf", crop])
                .arg(&reference),
        );
        let frames = |path: &Path, format: &str| {
            successful(
                Command::new(pair.ffmpeg())
                    .args(["-v", "error", "-i"])
                    .arg(path)
                    .args(["-map", "0:v:0", "-f", format, "-"]),
            )
        };
        let expected_md5 = frames(&reference, "framemd5");
        assert_eq!(
            String::from_utf8_lossy(&expected_md5)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .count(),
            20
        );
        let probe = |path: &Path| -> Value {
            serde_json::from_slice(&successful(Command::new(pair.ffprobe())
                .args(["-v", "error", "-count_frames", "-show_entries", "stream=codec_name,profile,width,height,pix_fmt,sample_aspect_ratio,nb_read_frames,time_base,avg_frame_rate,duration", "-of", "json"])
                .arg(path))).unwrap()
        };
        let expected_probe = probe(&reference);
        for strict in [false, true] {
            if strict && !cfg!(feature = "native-h264") {
                continue;
            }
            let output = dir.join(format!("{name}-{strict}.mp4"));
            let log = dir.join(format!("{name}-{strict}-fallback.log"));
            let mut command = Command::new(bin());
            if strict {
                command.arg("--strict-safe");
            }
            let actual = capture(
                command
                    .args(["ffmpeg", "-i"])
                    .arg(&source)
                    .args(flags)
                    .args(["-vf", crop])
                    .arg(&output)
                    .env("COREAV_FFMPEG", pair.ffmpeg())
                    .env("COREAV_X264", &x264)
                    .env("COREAV_FALLBACK", NO_FALLBACK)
                    .env("COREAV_FALLBACK_LOG", &log),
            );
            if strict && !coreav_worker::enforces_memory_limit() {
                assert_eq!(actual.status.code(), Some(4));
                assert_eq!(actual.stderr, b"coreav ffmpeg: strict-safe: no enforceable memory limit for the sandbox on this platform, so it starts no sandboxed decoder or encoder, or run without --strict-safe and COREAV_STRICT_SAFE\n");
                assert!(actual.stdout.is_empty());
                assert!(!output.exists());
                continue;
            }
            assert!(
                actual.status.success(),
                "{name}/{strict}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert!(
                !log.exists() || std::fs::read(&log).unwrap().is_empty(),
                "fell back"
            );
            assert_eq!(probe(&output), expected_probe, "{name}/{strict}");
            assert_eq!(frames(&output, "framemd5"), expected_md5, "{name}/{strict}");
            assert_eq!(
                frames(&output, "rawvideo"),
                frames(&reference, "rawvideo"),
                "{name}/{strict}"
            );
        }
    }
    for (name, crop, why) in [
        (
            "outside-width",
            "crop=66:24:0:0",
            "does not fit the 64x48 frames",
        ),
        (
            "outside-height",
            "crop=32:50:0:0",
            "does not fit the 64x48 frames",
        ),
        (
            "outside-x",
            "crop=32:24:34:0",
            "does not fit the 64x48 frames",
        ),
        (
            "outside-y",
            "crop=32:24:0:26",
            "does not fit the 64x48 frames",
        ),
        (
            "expression",
            "crop=iw/2:24:0:0",
            "only crop=W:H:X:Y in even pixels",
        ),
        (
            "chain",
            "crop=32:24:0:0,scale=16:16",
            "only crop=W:H:X:Y in even pixels",
        ),
        ("odd", "crop=31:24:0:0", "only crop=W:H:X:Y in even pixels"),
    ] {
        let output = dir.join(format!("{name}.mp4"));
        let log = dir.join(format!("{name}-fallback.log"));
        for exists in [false, true] {
            if exists {
                std::fs::write(&output, b"keep destination").unwrap();
            }
            let actual = capture(
                Command::new(bin())
                    .args(["ffmpeg", "-y", "-i"])
                    .arg(&source)
                    .args(flags)
                    .args(["-vf", crop])
                    .arg(&output)
                    .env("COREAV_FFMPEG", pair.ffmpeg())
                    .env("COREAV_X264", &x264)
                    .env("COREAV_FALLBACK", NO_FALLBACK)
                    .env("COREAV_FALLBACK_LOG", &log),
            );
            assert_eq!(
                actual.status.code(),
                Some(4),
                "{name}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert!(
                String::from_utf8_lossy(&actual.stderr).contains(why),
                "{name}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert!(actual.stdout.is_empty());
            if exists {
                assert_eq!(std::fs::read(&output).unwrap(), b"keep destination");
            } else {
                assert!(!output.exists());
            }
        }
    }
    let other_format = dir.join("yuv420p10-source.mp4");
    successful(
        Command::new(pair.ffmpeg())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=10:duration=0.3",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p10le",
            ])
            .arg(&other_format),
    );
    for requested in [None, Some("yuv420p")] {
        let output = dir.join("format-refused.mp4");
        let mut command = Command::new(bin());
        command.args(["ffmpeg", "-i"]).arg(&other_format).args([
            "-an",
            "-c:v",
            "libx264",
            "-vf",
            "crop=32:24:0:0",
        ]);
        if let Some(format) = requested {
            command.args(["-pix_fmt", format]);
        }
        let result = capture(
            command
                .arg(&output)
                .env("COREAV_FFMPEG", pair.ffmpeg())
                .env("COREAV_X264", &x264)
                .env("COREAV_FALLBACK", NO_FALLBACK),
        );
        assert_eq!(result.status.code(), Some(4));
        let why = if cfg!(feature = "native-h264") && !cfg!(feature = "ffmpeg-fallback") {
            "native: 10-bit H.264 is outside this decoder"
        } else if requested.is_some() {
            "the frames decode to another pixel format"
        } else {
            "cropping needs planar 8-bit 4:2:0 frames"
        };
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(why),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!output.exists());
    }
    for (name, declaration, expected) in [
        ("square", "1", Some((1, 1))),
        ("nonsquare", "2", Some((2, 1))),
        ("absent", "0", None),
    ] {
        let source = dir.join(format!("{name}-source.mp4"));
        let output = dir.join(format!("{name}-cropped.mp4"));
        successful(
            Command::new(pair.ffmpeg())
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg(format!(
                    "testsrc2=size=64x48:rate=10:duration=0.3,setsar={declaration}"
                ))
                .args(["-an", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
                .arg(&source),
        );
        successful(
            Command::new(bin())
                .args(["ffmpeg", "-i"])
                .arg(&source)
                .args(flags)
                .args(["-vf", "crop=32:16:16:8"])
                .arg(&output)
                .env("COREAV_FFMPEG", pair.ffmpeg())
                .env("COREAV_X264", &x264)
                .env("COREAV_FALLBACK", NO_FALLBACK),
        );
        for path in [&source, &output] {
            let bytes = std::fs::read(path).unwrap();
            let movie = coreav_isobmff::probe(
                coreav_isobmff::SliceSource::new(&bytes),
                &Default::default(),
                &Default::default(),
            )
            .unwrap();
            assert_eq!(
                movie.tracks[0].description.pixel_aspect,
                expected,
                "{name}: {}",
                path.display()
            );
        }
    }
    assert!(!std::fs::read_dir(&dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".coreav-")
    }));
    eprintln!("literal crop: every decoded frame and timestamp matches the oracle");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Every field of the parameter sets of an H.264 file.
fn header_fields(tools: &Tools, file: &Path) -> Vec<String> {
    let mut command = Command::new(&tools.ffmpeg);
    command.args(["-v", "trace", "-i"]).arg(file);
    command.args(["-map", "0:v", "-c", "copy", "-frames:v", "1"]);
    command.args(["-bsf:v", "trace_headers", "-f", "null", "-"]);
    let output = bounded::output(&mut command, None, std::time::Duration::from_secs(90)).unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    let lines = text.lines().filter(|line| line.contains("trace_headers @"));
    let lines = lines.map(|line| line.split_once("] ").unwrap().1.to_owned());
    let sets = lines.skip_while(|line| line != "Sequence Parameter Set");
    let sets: Vec<_> = sets
        .take_while(|line| !line.starts_with("Packet:"))
        .collect();
    for field in ["Picture Parameter Set", "fixed_frame_rate_flag"] {
        assert!(sets.iter().any(|line| line.contains(field)), "{sets:?}");
    }
    sets
}

/// x264 is told a rate for raw frames, and then states a fixed one, which
/// FFmpeg never does.
#[test]
fn raw_rgb_encodes_state_the_pinned_ffmpegs_header_fields() {
    let Some(tools) = tools() else { return };
    let dir = dir("raw-rgb-headers");
    std::fs::write(dir.join("frames.rgb"), vec![90; 64 * 48 * 3 * 5]).unwrap();
    for (rate, options) in [
        ("30000/1001", &[][..]),
        ("7.3", &["-crf", "0", "-preset", "ultrafast"]),
        ("60", &["-crf", "30", "-g", "2"]),
        ("25", &["-b:v", "200k"]),
    ] {
        let encode = |command: &mut Command, output: &str| {
            command.current_dir(&dir).args(["-y", "-f", "rawvideo"]);
            command.args(["-pix_fmt", "rgb24", "-s", "64x48", "-r", rate]);
            command.args(["-i", "frames.rgb", "-c:v", "libx264", "-pix_fmt", "yuv420p"]);
            command.args(options).arg(output);
            let output = bounded::output(command, None, std::time::Duration::from_secs(90));
            let output = output.unwrap();
            assert!(output.status.success(), "{command:?}: {output:?}");
        };
        encode(&mut Command::new(&tools.ffmpeg), "ffmpeg.mp4");
        let expected = header_fields(&tools, &dir.join("ffmpeg.mp4"));
        for encoder in [tools.x264.clone(), dir.join("no-x264-program")] {
            let mut command = Command::new(bin());
            command
                .arg("ffmpeg")
                .env("COREAV_FFMPEG", &tools.ffmpeg)
                .env("COREAV_X264", &encoder)
                .env("COREAV_FALLBACK", NO_FALLBACK);
            encode(&mut command, "coreav.mp4");
            assert_eq!(
                header_fields(&tools, &dir.join("coreav.mp4")),
                expected,
                "{rate} {options:?} with {}",
                encoder.display()
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// FFmpeg's decoder conceals damage and goes on, so the encode succeeds: what
/// the decoder reported is printed at the levels where FFmpeg prints it, a few
/// lines at most, and changes nothing else. With as much damage as in the
/// second file, FFmpeg's own pictures vary from run to run. FFmpeg can write an
/// error without the decoder's name, into a line of `showinfo`, in some runs all
/// of them. So each run is held to what its own FFmpeg wrote.
#[cfg(all(unix, feature = "ffmpeg-fallback", not(feature = "native-h264")))]
#[test]
fn ffmpeg_prints_what_the_decoder_reports_of_a_damaged_source() {
    let Some((ffmpeg, ffprobe)) = ffmpeg() else {
        return;
    };
    let dir = dir("decode-errors");
    // The pinned FFmpeg, with each line that a decode writes to standard error
    // copied into a pipe behind the process's number. It may write no file.
    let copies = dir.join("copies");
    let pipe = Command::new("mkfifo").arg(&copies).status().unwrap();
    assert!(pipe.success());
    let quoted = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"));
    let copying = script(
        &dir,
        "ffmpeg",
        &format!(
            "case \"$*\" in *showinfo*) ;; *) exec {0} \"$@\";; esac\n\
             log={1}.$$\nmkfifo \"$log\"\n\
             while IFS= read -r line; do\n\
             printf '%s\\n' \"$line\" >&2; printf '%s %s\\n' $$ \"$line\" >&3\n\
             done < \"$log\" 3> {1} &\n\
             exec {0} \"$@\" 2> \"$log\"",
            quoted(&ffmpeg),
            quoted(&copies)
        ),
    );
    let run = |command: &mut Command| {
        let out = bounded::output(command, None, std::time::Duration::from_secs(90)).unwrap();
        assert!(out.status.success(), "{command:?}: {out:?}");
        (out.stdout, String::from_utf8(out.stderr).unwrap())
    };
    let whole = dir.join("whole.mp4");
    let mut command = Command::new(&ffmpeg);
    command.args(["-v", "error", "-y", "-f", "lavfi", "-i"]);
    command.args([
        "testsrc2=size=160x120:rate=10:duration=3",
        "-c:v",
        "libx264",
    ]);
    run(command.args(["-bf", "0", "-g", "5"]).arg(&whole));
    let mut command = Command::new(&ffprobe);
    command.args(["-v", "error", "-show_entries", "packet=pos,size"]);
    let (packets, _) = run(command.args(["-of", "csv=p=0"]).arg(&whole));
    let packets: Vec<(usize, usize)> = String::from_utf8(packets)
        .unwrap()
        .lines()
        .map(|line| line.trim_end_matches(',').split_once(',').unwrap())
        .map(|(size, at)| (size.parse().unwrap(), at.parse().unwrap()))
        .collect();
    let broken = |name: &str, places: &[usize]| {
        let mut bytes = std::fs::read(&whole).unwrap();
        for (size, at) in places.iter().map(|place| packets[*place]) {
            bytes[at + 5..at + size].fill(0xff);
        }
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let one = broken("one.mp4", &[12]);
    let many = broken("many.mp4", &[1, 5, 6, 10, 12, 15, 17, 20, 23, 25]);
    let output = dir.join("out.mp4");
    let reported = "coreav ffmpeg: warning: the video decoder reported";
    // Runs `command`, which prints nothing or what its FFmpeg wrote, up to five
    // errors and the number of the rest, and returns the number of all.
    let named = std::cell::Cell::new(0);
    let check = |command: &mut Command, printed: bool| {
        command
            .env("COREAV_FFMPEG", &copying)
            .env("COREAV_FALLBACK", NO_FALLBACK);
        let path = copies.clone();
        let reader = std::thread::spawn(move || std::fs::read(path).unwrap());
        let open = std::fs::File::options().write(true).open(&copies).unwrap();
        let (_, messages) = run(command);
        drop(open);
        let copied = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
        // One decode runs after the other, in the order of the outputs.
        let mut decodes: Vec<(&str, Vec<&str>)> = Vec::new();
        for (process, line) in copied.lines().map(|line| line.split_once(' ').unwrap()) {
            if decodes.last().is_none_or(|(last, _)| *last != process) {
                assert!(decodes.iter().all(|(known, _)| *known != process));
                decodes.push((process, Vec::new()));
            }
            decodes.last_mut().unwrap().1.extend(decoder_error(line));
        }
        assert!(!decodes.is_empty(), "{command:?}");
        if !printed {
            assert_eq!(messages, "", "{command:?}");
            return 0;
        }
        // Five errors of each decode are known by their text, the rest by number.
        let mut shown: Vec<&str> = Vec::new();
        let mut total = 0;
        for (_, errors) in &decodes {
            let mut same = shown.clone();
            let mut different = shown.len();
            for error in errors.iter().take(5) {
                if let Some(at) = same.iter().position(|known| known == error) {
                    same.swap_remove(at);
                    continue;
                }
                different += 1;
                if shown.len() < 5 {
                    shown.push(error);
                }
            }
            total = total.max(errors.len()).max(different);
        }
        let lines = shown.iter();
        let mut expected: String = lines
            .map(|error| format!("{reported}: [h264] {error}\n"))
            .collect();
        match total - shown.len() {
            0 => {}
            1 => expected += &format!("{reported} 1 more error\n"),
            more => expected += &format!("{reported} {more} more errors\n"),
        }
        assert_eq!(messages, expected, "{command:?}: {decodes:?}");
        named.set(named.get() + total);
        total
    };
    let encode = |input: &Path, level: &[&str], printed: bool| {
        let mut command = Command::new(bin());
        command.arg("ffmpeg").args(level).args(["-y", "-i"]);
        command.arg(input).args(["-c:v", "libx264"]).arg(&output);
        let total = check(&mut command, printed);
        (std::fs::read(&output).unwrap(), total)
    };
    assert_eq!(encode(&whole, &[], true).1, 0);
    for (input, many) in [(&one, false), (&many, true)] {
        let (bytes, total) = encode(input, &[], true);
        assert_eq!(total > 5, many, "{total}");
        for (level, printed) in [
            ("quiet", false),
            ("fatal", false),
            ("15", false),
            ("16", true),
            ("error", true),
            ("warning", true),
        ] {
            let (same, _) = encode(input, &["-v", level], printed);
            assert!(many || same == bytes, "{level}");
        }
    }
    // A value of flags alone keeps the level before it.
    for (levels, printed) in [
        (["-v", "quiet", "-v", "+repeat"], false),
        (["-loglevel", "fatal", "-loglevel", "+level"], false),
        (["-v", "quiet", "-v", "repeat+error"], true),
    ] {
        encode(&one, &levels, printed);
    }
    for (level, printed) in [("error", true), ("fatal", false)] {
        let mut command = Command::new(bin());
        command.args(["ffmpeg", "-v", level, "-y", "-i"]).arg(&one);
        command.args(["-update", "1"]).arg(dir.join("last.png"));
        check(&mut command, printed);
    }
    let mut command = Command::new(bin());
    command
        .args(["transcode", "--force"])
        .arg(&one)
        .arg(&output);
    assert_eq!(run(command.env("COREAV_FFMPEG", &ffmpeg)).1, "");
    let mut command = Command::new(bin());
    command
        .args(["ffmpeg", "-v", "error", "-y", "-i"])
        .arg(&one);
    command.args(["-c:v", "libx264", "-f", "hls"]);
    check(command.arg(dir.join("out.m3u8")), true);
    // The limit is the command's, and what every output reports counts once.
    for input in [&one, &many] {
        let mut command = Command::new(bin());
        command.args(["ffmpeg", "-v", "error", "-y", "-i"]);
        command.arg(input);
        for name in ["1.mp4", "2.mp4", "3.mp4", "4.mp4"] {
            command.args(["-c:v", "libx264"]).arg(dir.join(name));
        }
        check(&mut command, true);
    }
    assert!(named.get() > 0);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The decode worker and its FFmpeg end with `coreav`, however that ends, also
/// while FFmpeg answers nothing more and the worker waits for its next frame.
#[cfg(all(unix, feature = "ffmpeg-fallback", not(feature = "native-h264")))]
#[test]
fn a_killed_command_leaves_no_decode_worker() {
    let Some((ffmpeg, _)) = ffmpeg() else {
        return;
    };
    let dir = dir("killed");
    let source = dir.join("source.mp4");
    let mut command = Command::new(&ffmpeg);
    command.args(["-v", "error", "-f", "lavfi", "-i"]);
    command.args(["testsrc2=size=64x48:duration=1", "-c:v", "libx264"]);
    let limit = std::time::Duration::from_secs(90);
    let made = bounded::output(command.arg(&source), None, limit).unwrap();
    assert!(made.status.success(), "{made:?}");
    // An FFmpeg that decodes nothing: it starts another process, reads its
    // input to the end, names both and the worker, and waits.
    let started = dir.join("started");
    let pipe = Command::new("mkfifo").arg(&started).status().unwrap();
    assert!(pipe.success());
    let quoted = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"));
    let stalled = script(
        &dir,
        "ffmpeg",
        &format!(
            "case \"$*\" in *showinfo*) ;; *) exec {} \"$@\";; esac\n\
             sleep 300 &\ncat > /dev/null\necho $$ $! $PPID > {}\nexec sleep 300",
            quoted(&ffmpeg),
            quoted(&started)
        ),
    );
    let alive = |process: &str| {
        let mut command = Command::new("ps");
        command.args(["-o", "stat=", "-p", process]);
        let out = bounded::output(&mut command, None, limit).unwrap();
        let state = String::from_utf8(out.stdout).unwrap();
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    };
    for signal in ["KILL", "TERM", "INT"] {
        let mut coreav = Command::new(bin())
            .args(["ffmpeg", "-v", "error", "-y", "-i"])
            .arg(&source)
            .args(["-c:v", "libx264"])
            .arg(dir.join("out.mp4"))
            .env("COREAV_FFMPEG", &stalled)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (named, names) = std::sync::mpsc::channel();
        let pipe = started.clone();
        std::thread::spawn(move || named.send(std::fs::read_to_string(pipe)));
        let processes = names.recv_timeout(limit).unwrap().unwrap();
        let processes: Vec<&str> = processes.split_whitespace().collect();
        assert_eq!(processes.len(), 3, "{signal}: {processes:?}");
        assert!(processes.iter().all(|p| alive(p)), "{signal}");
        let mut kill = Command::new("kill");
        kill.args(["-s", signal, &coreav.id().to_string()]);
        assert!(kill.status().unwrap().success(), "{signal}");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while coreav.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // A shell starts a command in the background with SIGINT ignored, and
        // `coreav` leaves it so.
        let ended = coreav.try_wait().unwrap().is_some();
        if !ended {
            coreav.kill().unwrap();
            coreav.wait().unwrap();
        }
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while processes.iter().any(|p| alive(p)) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let left: Vec<&&str> = processes.iter().filter(|p| alive(p)).collect();
        for process in &left {
            let _ = Command::new("kill").args(["-s", "KILL", process]).status();
        }
        assert!(left.is_empty(), "{signal}: {left:?} of {processes:?}");
        assert!(ended, "{signal} did not end coreav; is it ignored here?");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The error that `line` of FFmpeg's log states under the name of its H.264 decoder.
#[cfg(all(unix, feature = "ffmpeg-fallback", not(feature = "native-h264")))]
fn decoder_error(line: &str) -> Option<&str> {
    let (contexts, error) = line.split_once("] [error] ")?;
    let of_the_decoder = contexts.starts_with('[')
        && contexts
            .split('[')
            .any(|name| name.starts_with("h264 @ ") || name.starts_with("dec:h264 @ "));
    of_the_decoder.then_some(error.trim())
}

/// Either encoder program is told the source's rate and spends `-b:v` as
/// FFmpeg does, so the pictures and the header fields are the same. The presets
/// are those without MB-tree, with which the x264 program and libx264 can code a
/// short stream differently on some machines.
#[cfg(any(feature = "native-h264", feature = "ffmpeg-fallback"))]
#[test]
fn ffmpeg_bit_rates_give_the_pinned_ffmpegs_pictures() {
    let Some(tools) = tools() else { return };
    let dir = dir("bit-rates");
    let run = |command: &mut Command| {
        bounded::output(command, None, std::time::Duration::from_secs(90)).unwrap()
    };
    let successful = |command: &mut Command| {
        let output = run(command);
        assert!(output.status.success(), "{command:?}: {output:?}");
        output.stdout
    };
    let pictures = |file: &Path| {
        let mut command = Command::new(&tools.ffmpeg);
        command.args(["-v", "error", "-i"]).arg(file);
        successful(command.args(["-map", "0:v", "-f", "framemd5", "-"]))
    };
    for (rate, options) in [
        ("30000/1001", &["-b:v", "300k", "-preset", "superfast"][..]),
        ("7.3", &["-b:v", "80k", "-preset", "ultrafast"]),
        ("50", &["-b:v", "1500k", "-g", "20", "-preset", "superfast"]),
        ("7.3", &["-crf", "28", "-preset", "superfast"]),
        ("60", &["-preset", "ultrafast"]),
        ("50", &["-frames:v", "1", "-preset", "superfast"]),
    ] {
        let source = dir.join("source.mp4");
        let filter = format!("testsrc2=size=320x240:rate={rate}:duration=3");
        let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
        let mut command = Command::new(&tools.ffmpeg);
        command.args(["-v", "error", "-y", "-f", "lavfi", "-i", &filter]);
        successful(command.args(coded).arg(&source));
        let arguments = |command: &mut Command, output: &Path| {
            command
                .args(["-y", "-i"])
                .arg(&source)
                .args(["-c:v", "libx264"]);
            command.args(options).arg(output);
        };
        let reference = dir.join("ffmpeg.mp4");
        let mut command = Command::new(&tools.ffmpeg);
        arguments(command.args(["-v", "error"]), &reference);
        successful(&mut command);
        let expected = pictures(&reference);
        for encoder in [tools.x264.clone(), dir.join("no-x264-program")] {
            let output = dir.join("coreav.mp4");
            let mut command = Command::new(bin());
            command
                .arg("ffmpeg")
                .env("COREAV_FFMPEG", &tools.ffmpeg)
                .env("COREAV_X264", &encoder)
                .env("COREAV_FALLBACK", NO_FALLBACK);
            arguments(&mut command, &output);
            successful(&mut command);
            assert!(
                pictures(&output) == expected,
                "{rate} {options:?} with {}",
                encoder.display()
            );
            let headers = |file| header_fields(&tools, file);
            assert_eq!(headers(&output), headers(&reference), "{rate} {options:?}");
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The source's rate is told only where it brings an encode closer to FFmpeg's.
/// FFmpeg finds the rate of uneven frames itself, here another one than
/// `coreav ffprobe` states. And with a first frame before the start, which
/// FFmpeg leaves out, x264 keeps the times. Above 210 frames a second it also
/// keeps them where a long last frame makes FFmpeg state the average rate, and
/// the level is then the same. Above 60 a late frame makes FFmpeg find another
/// rate, so both encoder programs keep the times. At 60 it brings the pictures
/// to FFmpeg's.
#[cfg(any(feature = "native-h264", feature = "ffmpeg-fallback"))]
#[test]
fn uneven_frames_are_told_a_rate_only_where_it_helps() {
    let Some(tools) = tools() else { return };
    let dir = dir("uneven-rates");
    let successful = |command: &mut Command| {
        let limit = std::time::Duration::from_secs(90);
        let output = bounded::output(command, None, limit).unwrap();
        assert!(output.status.success(), "{command:?}: {output:?}");
        output.stdout
    };
    let encodes_to = |kind: &str, times: &str, frames: &str, options: &[&str], encoder: &Path| {
        let source = dir.join("source.mp4");
        let [reference, output] =
            ["ffmpeg", "coreav"].map(|name| dir.join(name).with_extension(kind));
        let filter = format!("settb=1/90000,setpts='{times}'");
        let mut command = Command::new(&tools.ffmpeg);
        command.args(["-v", "error", "-y", "-f", "lavfi", "-i"]);
        command
            .args(["testsrc2=size=322x182:rate=12.5"])
            .args(["-frames:v", frames]);
        command.args(["-vf", &filter, "-fps_mode", "passthrough"]);
        command.args(["-enc_time_base", "1/90000"]);
        command.args(["-video_track_timescale", "90000", "-pix_fmt", "yuv420p"]);
        command.args(["-c:v", "libx264", "-preset", "veryfast", "-bf", "0"]);
        successful(command.arg(&source));
        for (command, file) in [
            (
                Command::new(&tools.ffmpeg).args(["-v", "error"]),
                &reference,
            ),
            (
                Command::new(bin())
                    .arg("ffmpeg")
                    .env("COREAV_FFMPEG", &tools.ffmpeg)
                    .env("COREAV_X264", encoder)
                    .env("COREAV_FALLBACK", NO_FALLBACK),
                &output,
            ),
        ] {
            command.args(["-y", "-i"]).arg(&source);
            if kind == "mp4" {
                command.args(["-fps_mode", "passthrough"]);
            }
            command.args(["-c:v", "libx264"]);
            successful(command.args(options).arg(file));
        }
        let facts = |file: &Path| {
            let mut command = Command::new(&tools.ffmpeg);
            command.args(["-v", "error", "-i"]).arg(file);
            command.args(["-map", "0:v", "-fps_mode", "passthrough"]);
            let pictures = successful(command.args(["-f", "framemd5", "-"]));
            (header_fields(&tools, file), pictures)
        };
        (facts(&output), facts(&reference))
    };
    let encodes = |times: &str, frames: &str, options: &[&str], encoder: &Path| {
        encodes_to("mp4", times, frames, options, encoder)
    };
    let early = "PTS-0.2*90000/12.5*eq(N,2)";
    let options = ["-crf", "28", "-preset", "slow"];
    let (found, expected) = encodes(early, "3", &options, &dir.join("no-x264-program"));
    assert!(found == expected, "{:?} {:?}", found.0, expected.0);
    let before = "PTS-0.2*90000/12.5*eq(N,0)";
    let options = ["-crf", "18", "-preset", "superfast"];
    let (found, expected) = encodes(before, "12", &options, &tools.x264);
    assert_ne!(found.0, expected.0);
    let level = |fields: &[String]| {
        let mut lines = fields.iter().filter(|line| line.contains("level_idc"));
        lines.next().unwrap().clone()
    };
    let (found, expected) = encodes("N*90000/240", "4", &[], &tools.x264);
    assert_ne!(found.0, expected.0);
    assert_eq!(level(&found.0), level(&expected.0));
    let (found, expected) = encodes_to("m3u8", "N*375", "4", &[], &tools.x264);
    assert_eq!(level(&found.0), level(&expected.0));
    let late = "N*300+100*eq(N,23)";
    let (found, expected) = encodes(late, "24", &[], &dir.join("no-x264-program"));
    assert_eq!(level(&found.0), level(&expected.0));
    let no_x264 = dir.join("no-x264-program");
    let late = ("N*1000+100*eq(N,23)", "24", &["-crf", "28"][..]);
    let late_at_60 = ("N*1500+150*eq(N,59)", "60", &["-preset", "superfast"][..]);
    for ((times, frames, options), encoder) in [
        (late, &tools.x264),
        (late, &no_x264),
        (late_at_60, &tools.x264),
    ] {
        let (found, expected) = encodes(times, frames, options, encoder);
        let [found, expected] = [found.1, expected.1].map(|listing| {
            let text = String::from_utf8(listing).unwrap();
            let frames = text.lines().filter(|line| !line.starts_with('#'));
            let hash = |line: &str| line.rsplit(',').next().unwrap().to_owned();
            frames.map(hash).collect::<Vec<_>>()
        });
        assert!(found == expected, "{times} {}", encoder.display());
    }
    let (found, expected) = encodes("round(N*90000/11)", "5", &[], &tools.x264);
    assert!(found == expected, "{:?} {:?}", found.0, expected.0);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An `-s` with the size that the container states cuts the frames of an encode
/// to it, in every pixel format that a decoder of the build gives. An odd size
/// leaves the frames of another decoder than the native one whole. Raw video
/// and images go to FFmpeg, which scales them.
#[cfg(any(feature = "native-h264", feature = "ffmpeg-fallback"))]
#[test]
fn ffmpeg_cuts_every_pixel_format_to_the_container_size() {
    let Some(tools) = tools() else { return };
    let dir = dir("container-size");
    let run = |command: &mut Command| {
        bounded::output(command, None, std::time::Duration::from_secs(90)).unwrap()
    };
    let successful = |command: &mut Command| {
        let result = run(command);
        assert!(result.status.success(), "{result:?}");
    };
    let formats = [
        "yuv420p",
        "gray",
        "yuv422p",
        "yuv444p",
        "yuv420p10le",
        "yuv422p10le",
        "yuv444p10le",
        "gray10le",
    ];
    let native = cfg!(feature = "ffmpeg-fallback").then_some(formats.len());
    for format in &formats[..native.unwrap_or(2)] {
        let whole = dir.join(format!("{format}.mp4"));
        successful(
            Command::new(&tools.ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=192x152:rate=25:duration=0.2")
                .args(["-c:v", "libx264", "-pix_fmt", format])
                .arg(&whole),
        );
        let entry = std::fs::read(&whole).unwrap();
        let at = entry.windows(4).position(|kind| kind == b"stsd").unwrap() + 16;
        for (width, height) in [(192u16, 144u16), (180, 144), (191, 144)] {
            let source = dir.join(format!("{format}-{width}.mp4"));
            let mut bytes = entry.clone();
            bytes[at + 28..at + 30].copy_from_slice(&width.to_be_bytes());
            bytes[at + 30..at + 32].copy_from_slice(&height.to_be_bytes());
            std::fs::write(&source, bytes).unwrap();
            let size = format!("{width}x{height}");
            let encode = |output: &Path, fallback: &Path| {
                run(Command::new(bin())
                    .args(["ffmpeg", "-y", "-i"])
                    .arg(&source)
                    .args(["-s", &size])
                    .arg(output)
                    .env("COREAV_FFMPEG", &tools.ffmpeg)
                    .env("COREAV_FALLBACK", fallback))
            };
            let sized = |output: &Path| encode(output, Path::new(NO_FALLBACK));
            let native = cfg!(feature = "native-h264") && ["yuv420p", "gray"].contains(format);
            let (raw, expected) = (dir.join("sized.yuv"), dir.join("expected.yuv"));
            let _ = std::fs::remove_file(&raw);
            for output in [&raw, &dir.join("sized.png")] {
                let result = sized(output);
                assert_eq!(result.status.code(), Some(4), "{format}: {result:?}");
                assert!(!output.exists(), "{format} {width}");
            }
            let result = encode(&raw, &tools.ffmpeg);
            assert!(result.status.success(), "{format} {width}: {result:?}");
            successful(
                Command::new(&tools.ffmpeg)
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&source)
                    .args(["-s", &size])
                    .arg(&expected),
            );
            assert!(
                std::fs::read(&raw).unwrap() == std::fs::read(&expected).unwrap(),
                "{format} {width}: other pixels"
            );
            for name in ["sized.mp4", "sized.m3u8"] {
                let output = dir.join(name);
                let result = sized(&output);
                if width % 2 != 0 && native {
                    assert_eq!(result.status.code(), Some(4), "{format}: {result:?}");
                    continue;
                }
                assert!(result.status.success(), "{format} {width}: {result:?}");
                let expected = if width % 2 == 0 {
                    (width, height)
                } else {
                    (192, 152)
                };
                let shown = probe_json(&tools, &["-show_entries", "stream=width,height"], &output);
                let stream = &shown["streams"][0];
                assert_eq!(
                    (stream["width"].as_u64(), stream["height"].as_u64()),
                    (Some(expected.0.into()), Some(expected.1.into())),
                    "{format} {name}"
                );
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The audio of `path` as `ffmpeg` decodes it: 16-bit samples at 48 kHz,
/// with the edit list applied; and what it printed.
fn decoded_audio(tools: &Tools, path: &Path) -> (Vec<u8>, String) {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error"])
        .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
        .arg("-i")
        .arg(path)
        .args(["-map", "0:a", "-ar", "48000", "-f", "s16le", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", path.display());
    (
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(unix)]
#[test]
fn ffmpeg_audio_only_encodes_match_the_oracle_timeline() {
    let Some(tools) = tools() else { return };
    let dir = dir("audio-only");
    for (source_name, codec) in [
        ("flac.mp4", "flac"),
        ("mp3.mkv", "libmp3lame"),
        ("opus.mkv", "libopus"),
        ("aac.mp4", "aac"),
    ] {
        let source = made(&tools, &dir, source_name, &["-c:a", codec, "-c:v", "mpeg4"]);
        for (name, encoder, selection, rate) in [
            ("aac.mp4", "aac", &["-vn"][..], Some("96k")),
            ("aac.m4a", "aac", &["-map", "a"][..], None),
            ("opus.mp4", "libopus", &["-map", "0:a:0"][..], Some("96k")),
        ] {
            if encoder == "libopus" && !cfg!(feature = "libopus") {
                continue;
            }
            let output = dir.join(format!("{source_name}-{name}"));
            let oracle = dir.join(format!("oracle-{source_name}-{name}"));
            let mut args = vec!["-i", source.to_str().unwrap()];
            args.extend_from_slice(selection);
            args.extend(["-c:a", encoder]);
            args.extend(rate.iter().flat_map(|rate| ["-b:a", *rate]));
            let mut command = Command::new(bin());
            command
                .arg("ffmpeg")
                .args(&args)
                .arg(&output)
                .env("COREAV_FFMPEG", &tools.ffmpeg)
                .env("COREAV_FALLBACK", NO_FALLBACK);
            let run =
                bounded::output(&mut command, None, std::time::Duration::from_secs(90)).unwrap();
            let stderr = String::from_utf8_lossy(&run.stderr);
            if codec == "aac" && !cfg!(feature = "aac") {
                assert_eq!(run.status.code(), Some(4), "{source_name} {name}: {stderr}");
                assert!(!output.exists());
                continue;
            }
            assert!(run.status.success(), "{source_name} {name}: {stderr}");
            let run = Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-v", "error"])
                .args(&args)
                .arg(&oracle)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
            let entries = [
                "-show_entries",
                "stream=codec_name,profile,sample_rate,channels,channel_layout,time_base,start_pts,duration_ts:format=nb_streams,start_time,duration",
            ];
            let actual = probe_json(&tools, &entries, &output);
            let expected = probe_json(&tools, &entries, &oracle);
            assert_eq!(actual, expected, "{source_name} {name}");
            let (pcm, errors) = decoded_audio(&tools, &output);
            assert!(errors.is_empty(), "{source_name} {name}: {errors}");
            assert!(!pcm.is_empty(), "{source_name} {name}");
        }
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_avi_mp3_keeps_the_previous_complete_file_bytes() {
    struct Samples(Vec<u8>);
    impl coreav_audio::Sink for Samples {
        fn start(&mut self, _: &coreav_audio::OutputFormat) -> Result<(), coreav_audio::Error> {
            Ok(())
        }
        fn write(&mut self, bytes: &[u8]) -> Result<(), coreav_audio::Error> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }
    }
    let Some(tools) = tools() else { return };
    let dir = dir("avi-mp3-byte-identity");
    for rate in [8000u32, 16000, 48000] {
        let frame_samples = if rate >= 32000 { 1152 } else { 576 };
        for channels in [1u16, 2] {
            for residue in [1, 46, 47] {
                let count = 8 * frame_samples + residue;
                let source = dir.join(format!("{rate}-{channels}-{count}.mp4"));
                let generated = Command::new(&tools.ffmpeg)
                    .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
                    .arg(format!("sine=sample_rate={rate}:duration=2"))
                    .args([
                        "-af",
                        &format!("atrim=end_sample={count}"),
                        "-ac",
                        &channels.to_string(),
                        "-c:a",
                        "flac",
                    ])
                    .arg(&source)
                    .output()
                    .unwrap();
                assert!(
                    generated.status.success(),
                    "{}",
                    String::from_utf8_lossy(&generated.stderr)
                );
                let mut samples = Samples(Vec::new());
                let summary = coreav_audio::decode(
                    coreav_isobmff::FileSource::open(&source).unwrap(),
                    &coreav_audio::Options {
                        format: coreav_audio::SampleFormat::F32,
                        ..Default::default()
                    },
                    &coreav_audio::Limits::default(),
                    &mut samples,
                )
                .unwrap();
                assert_eq!(summary.samples, u64::from(count));
                assert!(summary.warnings.is_empty());
                for bitrate in [None, Some(128000u32)] {
                    let name = format!("{rate}-{channels}-{count}-{bitrate:?}");
                    let mut old = Command::new(&tools.ffmpeg);
                    old.args([
                        "-nostdin",
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "f32le",
                        "-ar",
                        &rate.to_string(),
                        "-ac",
                        &channels.to_string(),
                    ])
                    .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
                    .args([
                        "-i",
                        "pipe:0",
                        "-map",
                        "0:a:0",
                        "-c:a",
                        "libmp3lame",
                    ]);
                    if let Some(bitrate) = bitrate {
                        old.args(["-b:a", &bitrate.to_string()]);
                    }
                    old.args(["-f", "mp3", "pipe:1"]);
                    let old = bounded::output(
                        &mut old,
                        Some(samples.0.clone()),
                        std::time::Duration::from_secs(20),
                    )
                    .unwrap();
                    assert!(
                        old.status.success(),
                        "{name}: {}",
                        String::from_utf8_lossy(&old.stderr)
                    );
                    let raw = dir.join(format!("{name}.mp3"));
                    std::fs::write(&raw, &old.stdout).unwrap();
                    let listing = probe_json(
                        &tools,
                        &["-show_packets", "-show_entries", "packet=pos,size"],
                        &raw,
                    );
                    let frames: Vec<_> = listing["packets"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|packet| {
                            let start = packet["pos"].as_str().unwrap().parse::<usize>().unwrap();
                            let size = packet["size"].as_str().unwrap().parse::<usize>().unwrap();
                            &old.stdout[start..start + size]
                        })
                        .collect();
                    let bytes: usize = frames.iter().map(|frame| frame.len()).sum();
                    let tracks = [coreav_avi::Track::Mp3 {
                        rate,
                        channels,
                        frame_samples,
                        bytes_per_second: (bytes as u64 * u64::from(rate)
                            / (frames.len() as u64 * u64::from(frame_samples)))
                            as u32,
                    }];
                    let packets: Vec<_> = frames
                        .iter()
                        .enumerate()
                        .map(|(n, frame)| coreav_avi::Packet {
                            track: 0,
                            time: n as u64,
                            duration: 1,
                            size: frame.len() as u32,
                            keyframe: true,
                        })
                        .collect();
                    let mut expected = Vec::new();
                    coreav_avi::plan(&tracks, &packets, &coreav_avi::Limits::default())
                        .unwrap()
                        .write(&mut expected, |n, out| out.write_all(frames[n]))
                        .unwrap();
                    for explicit in [false, true] {
                        let output = dir.join(format!("{name}-{explicit}.avi"));
                        let mut actual = Command::new(bin());
                        actual.args(["ffmpeg", "-i"]).arg(&source).arg("-vn");
                        if explicit || bitrate.is_some() {
                            actual.args(["-c:a", "libmp3lame"]);
                        }
                        if let Some(bitrate) = bitrate {
                            actual.args(["-b:a", &bitrate.to_string()]);
                        }
                        let run = actual
                            .arg(&output)
                            .env("COREAV_FFMPEG", &tools.ffmpeg)
                            .env("COREAV_FALLBACK", NO_FALLBACK)
                            .env("COREAV_STRICT_SAFE", "0")
                            .output()
                            .unwrap();
                        assert!(
                            run.status.success(),
                            "{name}: {}",
                            String::from_utf8_lossy(&run.stderr)
                        );
                        let actual = std::fs::read(output).unwrap();
                        assert!(
                            actual == expected,
                            "{name} explicit={explicit}: AVI bytes changed ({} versus {})",
                            actual.len(),
                            expected.len()
                        );
                    }
                }
            }
        }
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_strict_safe_authorizes_resolved_audio_before_discovery() {
    let Some(tools) = tools() else { return };
    let dir = dir("audio-only-strict-policy");
    let source = made(&tools, &dir, "source.mp4", &["-c:a", "flac"]);
    for flag in [true, false] {
        for (name, options, extension) in [
            ("implicit-aac-m4a", vec![], "m4a"),
            ("implicit-aac-mp4", vec![], "mp4"),
            ("explicit-aac", vec!["-c:a", "aac"], "m4a"),
            ("implicit-mp3", vec![], "mp3"),
            ("explicit-mp3", vec!["-c:a", "libmp3lame"], "mp3"),
            ("implicit-avi-mp3", vec![], "avi"),
            ("explicit-avi-mp3", vec!["-c:a", "libmp3lame"], "avi"),
        ] {
            let marker = dir.join(format!("{name}-{flag}.called"));
            let renamed = script(
                &dir,
                &format!("encoder-{name}-{flag}"),
                &format!(
                    "printf '%s\\n' invoked > '{}'\nexec '{}' \"$@\"",
                    marker.display(),
                    tools.ffmpeg.display()
                ),
            );
            let output = dir.join(format!("{name}-{flag}.{extension}"));
            let mut command = Command::new(bin());
            if flag {
                command.arg("--strict-safe");
            }
            let run = command
                .args(["ffmpeg", "-i"])
                .arg(&source)
                .arg("-vn")
                .args(options)
                .arg(&output)
                .env("COREAV_STRICT_SAFE", if flag { "0" } else { "1" })
                .env("COREAV_FFMPEG", &renamed)
                .env("COREAV_FALLBACK", NO_FALLBACK)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert_eq!(run.status.code(), Some(4), "{name} {flag}: {stderr}");
            assert!(stderr.contains("strict-safe"), "{name} {flag}: {stderr}");
            assert!(!marker.exists(), "{name} {flag}: encoder was invoked");
            assert!(!output.exists(), "{name} {flag}: output was published");
        }
    }
    nothing_left(&dir);
}

/// Unmappable copied audio is the same refusal as the writer, before any
/// encoder process and before any output byte.
#[cfg(unix)]
#[test]
fn ffmpeg_refuses_unmapped_copied_audio_before_the_encoder_starts() {
    let dir = dir("copied-audio-preflight");
    let input = dir.join("in.mp4");
    std::fs::write(&input, iso_movies::av_movie(b"sowt")).unwrap();
    let marker = dir.join("encoder.called");
    let encoder = script(
        &dir,
        "encoder",
        &format!("printf '%s\\n' invoked > '{}'", marker.display()),
    );
    let output = dir.join("out.mkv");
    let run = bounded::output(
        Command::new(bin())
            .args(["ffmpeg", "-y", "-i"])
            .arg(&input)
            .args(["-c:v", "libx264", "-c:a", "copy"])
            .arg(&output)
            .env("COREAV_X264", &encoder)
            .env("COREAV_FFMPEG", &encoder)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .env("COREAV_STRICT_SAFE", "0"),
        None,
        std::time::Duration::from_secs(20),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(4), "{stderr}");
    assert!(
        stderr.contains("an ISO codec without a Matroska mapping"),
        "{stderr}"
    );
    assert!(!marker.exists(), "encoder was invoked: {stderr}");
    assert!(!output.exists(), "output was published: {stderr}");
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_audio_only_refusals_do_not_publish_output() {
    let Some(tools) = tools() else { return };
    let dir = dir("audio-only-refusals");
    let source = made(&tools, &dir, "source.mp4", &["-c:a", "flac"]);
    let no_aac = script(&dir, "without-aac", "exit 0");
    for (name, options, program, strict) in [
        (
            "video.mp4",
            vec!["-c:v", "copy"],
            tools.ffmpeg.as_path(),
            true,
        ),
        (
            "trim.mp4",
            vec!["-vn", "-t", "1"],
            tools.ffmpeg.as_path(),
            false,
        ),
        (
            "filter.mp4",
            vec!["-vn", "-vf", "scale=80:60"],
            tools.ffmpeg.as_path(),
            false,
        ),
        (
            "missing.mp4",
            vec!["-vn"],
            Path::new("/nonexistent/ffmpeg"),
            false,
        ),
        ("safe.mp4", vec!["-vn"], tools.ffmpeg.as_path(), true),
        ("without-aac.mp4", vec!["-vn"], no_aac.as_path(), false),
        (
            "bitrate.mp4",
            vec!["-vn", "-b:a", "4k"],
            tools.ffmpeg.as_path(),
            false,
        ),
    ] {
        let output = dir.join(name);
        let mut command = Command::new(bin());
        command
            .args(["ffmpeg", "-i"])
            .arg(&source)
            .args(options)
            .args(["-c:a", "aac"])
            .arg(&output)
            .env("COREAV_FFMPEG", program)
            .env("COREAV_FALLBACK", NO_FALLBACK);
        if strict {
            command.env("COREAV_STRICT_SAFE", "1");
        }
        let run = command.output().unwrap();
        assert_eq!(
            run.status.code(),
            Some(4),
            "{name}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(!output.exists(), "{name}");
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_audio_only_refuses_unpreserved_source_properties() {
    let Some(tools) = tools() else { return };
    let dir = dir("audio-only-properties");
    let clean = made(&tools, &dir, "clean.mp4", &["-c:a", "flac"]);
    let mut sources = Vec::new();
    for name in ["handler.mp4", "forced.mp4"] {
        let source = dir.join(name);
        let mut command = Command::new(&tools.ffmpeg);
        command.args(["-nostdin", "-v", "error", "-i"]).arg(&clean);
        match name {
            "handler.mp4" => {
                // The reader cuts it at 256 bytes.
                command.arg("-metadata:s:a");
                command.arg(format!("handler_name={}", "n".repeat(257)));
            }
            _ => {
                command.args(["-disposition:a", "forced"]);
            }
        }
        let run = command.args(["-c", "copy"]).arg(&source).output().unwrap();
        assert!(
            run.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        sources.push((source, vec![]));
    }
    let list = dir.join("list.txt");
    std::fs::write(
        &list,
        format!("file '{}'\nfile '{}'\n", clean.display(), clean.display()),
    )
    .unwrap();
    sources.push((list, vec!["-f", "concat", "-safe", "0"]));
    for (source, before) in sources {
        let output = dir.join(format!(
            "{}.m4a",
            source.file_name().unwrap().to_str().unwrap()
        ));
        let run = Command::new(bin())
            .arg("ffmpeg")
            .args(before)
            .arg("-i")
            .arg(&source)
            .args(["-vn", "-c:a", "aac"])
            .arg(&output)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        assert_eq!(
            run.status.code(),
            Some(4),
            "{}: {}",
            source.display(),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(!output.exists());
    }
    nothing_left(&dir);
}

#[cfg(unix)]
fn audio_floats(tools: &Tools, path: &Path) -> Vec<f32> {
    let mut command = Command::new(&tools.ffmpeg);
    command
        .args(["-nostdin", "-v", "error"])
        .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
        .arg("-i")
        .arg(path)
        .args(["-map", "0:a:0", "-f", "f32le", "pipe:1"]);
    let run = bounded::output(&mut command, None, std::time::Duration::from_secs(30)).unwrap();
    assert!(
        run.status.success(),
        "{}: {}",
        path.display(),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        run.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(run.stdout.len() % 4, 0);
    run.stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect()
}

#[cfg(unix)]
fn audio_snr(reference: &[f32], decoded: &[f32]) -> f64 {
    assert_eq!(reference.len(), decoded.len());
    let signal: f64 = reference.iter().map(|&v| f64::from(v).powi(2)).sum();
    let error: f64 = reference
        .iter()
        .zip(decoded)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    10.0 * (signal / error).log10()
}

#[cfg(unix)]
#[test]
fn ffmpeg_mp3_information_headers_match_complete_oracle_files() {
    let oracle = test_oracle::require();
    let dir = dir("mp3-information");
    let mut cases = Vec::new();
    for frames in [
        2, 5, 85, 99, 100, 101, 399, 400, 401, 799, 800, 801, 1600, 1601,
    ] {
        cases.push((48000, 1, frames, false));
    }
    for (rate, channels) in [(44100, 2), (22050, 1), (8000, 2)] {
        for frames in [85, 100, 401] {
            cases.push((rate, channels, frames, false));
        }
    }
    for (rate, channels) in [
        (44100, 1),
        (32000, 1),
        (32000, 2),
        (24000, 2),
        (22050, 2),
        (16000, 1),
        (16000, 2),
        (12000, 1),
        (11025, 2),
        (8000, 1),
    ] {
        cases.push((rate, channels, 100, false));
    }
    cases.extend([
        (48000, 1, 100, true),
        (32000, 2, 100, true),
        (8000, 1, 100, true),
    ]);
    for (rate, channels, frames, silent) in cases {
        let samples = if rate >= 32000 {
            (frames - 1) * 1152
        } else {
            (frames - 2) * 576
        };
        let source = dir.join(format!("source-{rate}-{channels}-{frames}-{silent}.mp4"));
        let frequency = if silent { 0 } else { 701 };
        let run = Command::new(oracle.ffmpeg())
            .args(["-nostdin", "-v", "error", "-f", "lavfi"])
            .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
            .args([
                "-i",
                &format!(
                    "sine=frequency={frequency}:sample_rate={rate},atrim=end_sample={samples}"
                ),
                "-ac",
                &channels.to_string(),
                "-c:a",
                "flac",
                "-strict",
                "-2",
            ])
            .arg(&source)
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        for (mode, settings, tag) in [
            ("cbr", ["-b:a", "64k"], b"Info"),
            ("vbr", ["-q:a", "2"], if silent { b"Info" } else { b"Xing" }),
        ] {
            let output = dir.join(format!("{rate}-{channels}-{frames}-{mode}-{silent}.mp3"));
            let reference = output.with_extension("reference.mp3");
            let run = Command::new(bin())
                .args(["ffmpeg", "-i"])
                .arg(&source)
                .args(["-c:a", "libmp3lame"])
                .args(settings)
                .arg(&output)
                .env("COREAV_FFMPEG", oracle.ffmpeg())
                .env("COREAV_FALLBACK", NO_FALLBACK)
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .env_remove("COREAV_STRICT_SAFE")
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{rate} {channels} {frames} {mode}: {run:?}"
            );
            let run = Command::new(oracle.ffmpeg())
                .args(["-nostdin", "-v", "error"])
                .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
                .arg("-i")
                .arg(&source)
                .args(["-c:a", "libmp3lame"])
                .args(settings)
                .arg(&reference)
                .output()
                .unwrap();
            assert!(run.status.success(), "{run:?}");
            let actual = std::fs::read(&output).unwrap();
            let expected = std::fs::read(&reference).unwrap();
            let at = expected.windows(4).position(|bytes| bytes == tag).unwrap();
            assert_eq!(
                u32::from_be_bytes(expected[at + 8..at + 12].try_into().unwrap()),
                frames,
                "{rate} {channels} {mode}: fixture must hit the requested frame count"
            );
            assert!(
                actual == expected,
                "{rate} {channels} {frames} {mode}: complete bytes differ at {:?}, lengths {} / {}",
                actual.iter().zip(&expected).position(|(a, b)| a != b),
                actual.len(),
                expected.len()
            );
        }
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_mp3_outputs_keep_the_source_samples_and_quality() {
    let Some(tools) = tools() else { return };
    let dir = dir("mp3-output");
    for rate in [
        48000u32, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
    ] {
        for channels in [1usize, 2] {
            let source = made(
                &tools,
                &dir,
                &format!("{rate}-{channels}.mp4"),
                &[
                    "-ar",
                    &rate.to_string(),
                    "-ac",
                    &channels.to_string(),
                    "-c:a",
                    "flac",
                ],
            );
            let reference = audio_floats(&tools, &source);
            assert_eq!(reference.len(), 2 * rate as usize * channels);
            for (mode, settings) in [
                ("default", &[][..]),
                ("constant", &["-b:a", "128k"][..]),
                ("quality", &["-qscale:a", "2.5"][..]),
            ] {
                let out = dir.join(format!("{rate}-{channels}-{mode}.mp3"));
                let oracle = dir.join(format!("oracle-{rate}-{channels}-{mode}.mp3"));
                let mut args = vec!["-i", source.to_str().unwrap()];
                args.extend_from_slice(settings);
                let run = Command::new(bin())
                    .arg("ffmpeg")
                    .args(&args)
                    .arg(&out)
                    .env("COREAV_FFMPEG", &tools.ffmpeg)
                    .env("COREAV_FALLBACK", NO_FALLBACK)
                    .output()
                    .unwrap();
                assert!(
                    run.status.success(),
                    "{rate} {channels} {mode}: {}",
                    String::from_utf8_lossy(&run.stderr)
                );
                let run = Command::new(&tools.ffmpeg)
                    .args(["-nostdin", "-v", "error"])
                    .args(&args)
                    .arg(&oracle)
                    .output()
                    .unwrap();
                assert!(
                    run.status.success(),
                    "{}",
                    String::from_utf8_lossy(&run.stderr)
                );
                let entries = ["-show_streams", "-show_format", "-count_packets"];
                let mut actual = probe_json(&tools, &entries, &out);
                let mut expected = probe_json(&tools, &entries, &oracle);
                for field in ["filename", "size", "bit_rate"] {
                    actual["format"].as_object_mut().unwrap().remove(field);
                    expected["format"].as_object_mut().unwrap().remove(field);
                }
                let actual_rate = actual["streams"][0]["bit_rate"]
                    .as_str()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap();
                let expected_rate = expected["streams"][0]["bit_rate"]
                    .as_str()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap();
                if mode != "quality" {
                    assert!(
                        (0.95..=1.05).contains(&(actual_rate / expected_rate)),
                        "{rate} {channels} {mode}"
                    );
                }
                actual["streams"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("bit_rate");
                expected["streams"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("bit_rate");
                assert_eq!(actual, expected, "{rate} {channels} {mode}");
                let native = audio_floats(&tools, &out);
                let external = audio_floats(&tools, &oracle);
                assert_eq!(native.len(), reference.len(), "{rate} {channels} {mode}");
                assert_eq!(external.len(), reference.len());
                let ours = audio_snr(&reference, &native);
                let theirs = audio_snr(&reference, &external);
                assert!(
                    ours >= theirs - 0.5,
                    "{rate} {channels} {mode}: {ours} vs {theirs}"
                );
            }
        }
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_mp3_eof_guard_preserves_exact_boundary_lengths() {
    let Some(tools) = tools() else { return };
    let dir = dir("mp3-boundary");
    for rate in [48000u32, 22050, 8000] {
        let frame = if rate >= 32000 { 1152usize } else { 576 };
        for residue in [1usize, 46, 47] {
            let samples = frame + residue;
            let source = dir.join(format!("{rate}-{residue}.mp4"));
            let out = source.with_extension("mp3");
            let oracle = dir.join(format!("oracle-{rate}-{residue}.mp3"));
            let run = Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("sine=sample_rate={rate}"))
                .args([
                    "-af",
                    &format!("atrim=end_sample={samples}"),
                    "-c:a",
                    "flac",
                ])
                .arg(&source)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
            let run = Command::new(bin())
                .args(["ffmpeg", "-i"])
                .arg(&source)
                .arg(&out)
                .env("COREAV_FFMPEG", &tools.ffmpeg)
                .env("COREAV_FALLBACK", NO_FALLBACK)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{rate} {residue}: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let run = Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&source)
                .arg(&oracle)
                .output()
                .unwrap();
            assert!(run.status.success());
            let native = audio_floats(&tools, &out);
            let external = audio_floats(&tools, &oracle);
            assert_eq!(native.len(), samples, "{rate} {residue}");
            let extra = if residue <= 46 { 47 - residue } else { 0 };
            assert_eq!(
                external.len(),
                samples + extra,
                "changed or stale clamp predicate: {rate} {residue}"
            );
            let probe = probe_json(
                &tools,
                &["-show_entries", "stream=duration_ts,sample_rate"],
                &out,
            );
            let ticks = probe["streams"][0]["duration_ts"].as_u64().unwrap();
            assert_eq!(ticks * u64::from(rate), samples as u64 * 14112000);
            let reference = audio_floats(&tools, &source);
            let endpoint = samples.saturating_sub(256);
            assert!(
                audio_snr(&reference[endpoint..], &native[endpoint..])
                    >= audio_snr(&reference[endpoint..], &external[endpoint..samples]) - 0.5,
                "{rate} {residue}: EOF guard degraded endpoint quality"
            );
        }
    }
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn ffmpeg_mp3_sources_and_refusals_are_build_aware() {
    let Some(tools) = tools() else { return };
    let dir = dir("mp3-sources");
    for (name, codec, alias) in [
        ("aac.mp4", "aac", "-c:a"),
        ("opus.mkv", "libopus", "-acodec"),
        ("mp3.mkv", "libmp3lame", "-codec:a"),
    ] {
        let source = made(&tools, &dir, name, &["-c:a", codec]);
        let out = dir.join(format!("{name}.mp3"));
        let run = Command::new(bin())
            .args(["ffmpeg", "-i"])
            .arg(&source)
            .args(["-vn", alias, "libmp3lame"])
            .arg(&out)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        if codec == "aac" && !cfg!(feature = "aac") {
            assert_eq!(run.status.code(), Some(4));
            assert!(!out.exists());
            continue;
        }
        assert!(
            run.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(audio_floats(&tools, &out).len(), 96000, "{name}");
    }
    let source = made(&tools, &dir, "flac.mp4", &["-c:a", "flac"]);
    let quality_reference = dir.join("quality-reference.mp3");
    let mut oracle = Command::new(&tools.ffmpeg);
    oracle
        .args(["-v", "error", "-y"])
        .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
        .arg("-i")
        .arg(&source)
        .args(["-vn", "-c:a", "libmp3lame", "-q:a", "NaN", "-t", "0.02"])
        .arg(&quality_reference);
    let accepted = bounded::output(&mut oracle, None, std::time::Duration::from_secs(30)).unwrap();
    assert!(
        accepted.status.success(),
        "the pinned FFmpeg accepts this quality: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert!(quality_reference.exists());
    let no_encoder = script(&dir, "no-mp3-encoder", "exit 0");
    let invalid = script(
        &dir,
        "invalid-mp3",
        "case \" $* \" in *' -h '*) printf 'Encoder libmp3lame [test]'; exit 0;; esac\ncat > /dev/null\nprintf bad",
    );
    let flood = script(
        &dir,
        "flood-mp3",
        "case \" $* \" in *' -h '*) printf 'Encoder libmp3lame [test]'; exit 0;; esac\ncat /dev/zero",
    );
    for (name, program, settings, code) in [
        ("missing", Path::new("/nonexistent/ffmpeg"), vec![], 4),
        ("absent", no_encoder.as_path(), vec![], 4),
        ("invalid", invalid.as_path(), vec![], 1),
        ("flood", flood.as_path(), vec![], 1),
        ("quality", tools.ffmpeg.as_path(), vec!["-q:a", "NaN"], 4),
        ("rate", tools.ffmpeg.as_path(), vec!["-b:a", "1k"], 4),
        ("trim", tools.ffmpeg.as_path(), vec!["-t", "1"], 4),
    ] {
        let out = dir.join(format!("refused-{name}.mp3"));
        let mut command = Command::new(bin());
        command
            .args(["ffmpeg", "-i"])
            .arg(&source)
            .args(settings)
            .arg(&out)
            .env("COREAV_FFMPEG", program)
            .env("COREAV_FALLBACK", NO_FALLBACK);
        let run = bounded::output(&mut command, None, std::time::Duration::from_secs(30)).unwrap();
        assert_eq!(
            run.status.code(),
            Some(code),
            "{name}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(!out.exists(), "{name}");
    }
    let out = dir.join("safe.mp3");
    let run = Command::new(bin())
        .args(["--strict-safe", "ffmpeg", "-i", "absent.mp4"])
        .arg(&out)
        .env("COREAV_FALLBACK", NO_FALLBACK)
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&run.stderr).contains("strict-safe"));
    assert!(!out.exists());
    nothing_left(&dir);
}

#[cfg(feature = "libopus")]
#[test]
fn opus_audio_takes_the_place_of_the_source_audio() {
    let Some(tools) = tools() else { return };
    let dir = dir("opus");
    let schema: Value = serde_json::from_str(TRANSCODE_SCHEMA).unwrap();
    let x264 = ["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()];
    for (name, audio, codec, channels) in [
        (
            "flac-mono.mp4",
            &["-ac", "1", "-ar", "44100", "-c:a", "flac"][..],
            "flac",
            1,
        ),
        (
            "mp3-stereo.mkv",
            &["-ac", "2", "-c:a", "libmp3lame"],
            "mp3",
            2,
        ),
        ("flac-stereo.mkv", &["-ac", "2", "-c:a", "flac"], "flac", 2),
    ] {
        let source = made(&tools, &dir, name, audio);
        let out = dir.join(format!("{name}.mp4"));
        let mut args = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--audio",
            "opus",
        ];
        args.extend(x264);
        let run = transcode(Some(&tools), &args);
        assert_eq!(run.code, 0, "{name}: {}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        schema::validate(&summary, &schema, &schema, "$").unwrap();
        let encoded = &summary["encoded_audio"];
        assert_eq!(encoded["stream_index"], 1, "{name}");
        assert_eq!(encoded["codec"], codec);
        assert_eq!(encoded["encoder"], "libopus");
        assert_eq!(encoded["channels"], channels);
        assert_eq!(
            encoded["bit_rate"],
            if channels == 1 { 64_000 } else { 96_000 }
        );
        assert_eq!(summary["audio"], serde_json::json!([]));
        let samples = encoded["samples"].as_u64().unwrap();
        // Two seconds, to the millisecond (an MP3 decoder's own trimming).
        assert!(samples.abs_diff(96_000) <= 48, "{name}: {samples}");
        let streams = probe_json(
            &tools,
            &[
                "-show_entries",
                "stream=codec_name,channels,sample_rate,initial_padding,start_pts,duration_ts",
            ],
            &out,
        );
        let streams = streams["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "{name}");
        assert_eq!(streams[1]["codec_name"], "opus");
        assert_eq!(streams[1]["channels"], channels);
        assert_eq!(streams[1]["sample_rate"], "48000");
        assert_eq!(streams[1]["initial_padding"], encoded["pre_skip"]);
        // The edit list presents every sample from time 0, and no more: it
        // leaves out the encoder's delay and the last packet's padding.
        assert_eq!(streams[1]["start_pts"], 0, "{name}");
        assert_eq!(streams[1]["duration_ts"], samples, "{name}");
        // Every packet decodes. (FFmpeg leaves out the delay, not the
        // padding: at least the presented samples.)
        let (pcm, messages) = decoded_audio(&tools, &out);
        assert!(messages.is_empty(), "{name}: {messages}");
        assert!(pcm.len() as u64 >= samples * 2 * channels, "{name}");
        decodes_cleanly(&tools, &out);
    }
    // A bit rate, and the default one's output is larger.
    let source = dir.join("flac-mono.mp4");
    let out = dir.join("low.mp4");
    let mut args = vec![
        source.to_str().unwrap(),
        out.to_str().unwrap(),
        "--audio",
        "opus",
        "--audio-bitrate",
        "16",
    ];
    args.extend(x264);
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let summary: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary["encoded_audio"]["bit_rate"], 16_000);
    let size = |p: &Path| {
        probe_json(
            &tools,
            &["-select_streams", "a", "-show_entries", "stream=bit_rate"],
            p,
        )["streams"][0]["bit_rate"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    assert!(size(&out) < size(&dir.join("flac-mono.mp4.mp4")));
    nothing_left(&dir);
}

#[cfg(unix)]
fn opus_mp4_padding_pair(
    codec: &str,
    container: &str,
    mode: &str,
    presented: u64,
    oracle: u64,
) -> bool {
    codec == "opus"
        && container == "mp4"
        && matches!(mode, "aac" | "opus")
        && presented == 96_000
        && oracle == 96_648
}

#[cfg(unix)]
#[test]
fn the_opus_mp4_padding_exception_is_exact_and_cannot_become_stale() {
    for mode in ["aac", "opus"] {
        assert!(opus_mp4_padding_pair("opus", "mp4", mode, 96_000, 96_648));
        for (codec, container, output, presented, oracle) in [
            ("aac", "mp4", mode, 96_000, 96_648),
            ("opus", "mkv", mode, 96_000, 96_648),
            ("opus", "mp4", "mp3", 96_000, 96_648),
            ("opus", "mp4", mode, 96_001, 96_648),
            ("opus", "mp4", mode, 96_000, 96_647),
            ("opus", "mp4", mode, 96_000, 96_000),
        ] {
            assert!(!opus_mp4_padding_pair(
                codec, container, output, presented, oracle
            ));
        }
    }
}

#[cfg(unix)]
#[test]
fn audio_encodes_preserve_the_decoders_presented_samples() {
    struct Samples(Vec<u8>);
    impl coreav_audio::Sink for Samples {
        fn start(&mut self, _: &coreav_audio::OutputFormat) -> Result<(), coreav_audio::Error> {
            Ok(())
        }
        fn write(&mut self, bytes: &[u8]) -> Result<(), coreav_audio::Error> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }
    }
    let Some(tools) = tools() else { return };
    let dir = dir("decoded-audio-sources");
    let mut mismatches = Vec::new();
    for codec in ["opus", "aac"] {
        if codec == "aac" && !cfg!(feature = "aac") {
            continue;
        }
        for container in ["mp4", "mkv"] {
            let source = made(
                &tools,
                &dir,
                &format!("{codec}.{container}"),
                &["-c:a", if codec == "opus" { "libopus" } else { "aac" }],
            );
            if codec == "opus" && container == "mp4" {
                let source_fields = probe_json(
                    &tools,
                    &[
                        "-select_streams",
                        "a",
                        "-show_entries",
                        "stream=codec_name,sample_rate,start_pts,duration_ts,initial_padding",
                    ],
                    &source,
                );
                assert_eq!(
                    source_fields["streams"][0],
                    serde_json::json!({
                        "codec_name": "opus", "sample_rate": "48000", "start_pts": 0,
                        "duration_ts": 96_000, "initial_padding": 312,
                    })
                );
                let movie = coreav_isobmff::probe(
                    coreav_isobmff::FileSource::open(&source).unwrap(),
                    &coreav_isobmff::Limits::default(),
                    &coreav_isobmff::Allowlist::new(&[coreav_isobmff::Codec::Opus]),
                )
                .unwrap();
                let audio = movie
                    .tracks
                    .iter()
                    .find(|t| t.description.codec == coreav_isobmff::Codec::Opus)
                    .unwrap();
                assert_eq!(movie.timescale, 48_000);
                assert_eq!(audio.timescale, 48_000);
                assert_eq!(audio.edits.len(), 1);
                assert_eq!(audio.edits[0].media_time, 312);
                assert_eq!(audio.edits[0].segment_duration, 96_000);
                assert_eq!(audio.edits[0].media_rate, 1 << 16);
                assert_eq!(
                    audio.description.codec_config.as_ref().unwrap().data,
                    [0, 1, 1, 56, 0, 0, 187, 128, 0, 0, 0]
                );
            }
            let mut expected = Samples(Vec::new());
            let decoded = coreav_audio::decode(
                coreav_isobmff::FileSource::open(&source).unwrap(),
                &coreav_audio::Options {
                    format: coreav_audio::SampleFormat::F32,
                    ..Default::default()
                },
                &coreav_audio::Limits::default(),
                &mut expected,
            )
            .unwrap();
            assert!(!expected.0.is_empty());
            let capture = dir.join("samples.f32");
            std::fs::write(&capture, &expected.0).unwrap();
            let wrapper = script(
                &dir,
                "capture-ffmpeg",
                &format!(
                    "exec /usr/bin/python3 -I -B -c 'import pathlib, subprocess, sys\ndata = sys.stdin.buffer.read()\nif data and data != pathlib.Path(sys.argv[1]).read_bytes():\n    print(\"PCM mismatch\", file=sys.stderr)\n    sys.exit(1)\nsys.exit(subprocess.run([sys.argv[2], *sys.argv[3:]], input=data).returncode)' '{}' '{}' \"$@\"",
                    capture.display(),
                    tools.ffmpeg.display()
                ),
            );
            let mut wrong = expected.0.clone();
            wrong[0] ^= 1;
            let rejected = bounded::output(
                &mut Command::new(&wrapper),
                Some(wrong),
                std::time::Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(rejected.status.code(), Some(1));
            assert_eq!(rejected.stderr, b"PCM mismatch\n");
            let mut modes = vec![("aac", "aac")];
            if cfg!(feature = "libopus") {
                modes.push(("opus", "libopus"));
            }
            for (mode, encoder) in modes {
                let out = dir.join(format!("{codec}-{container}-{mode}.mp4"));
                let run = transcode(
                    Some(&tools),
                    &[
                        source.to_str().unwrap(),
                        out.to_str().unwrap(),
                        "--audio",
                        mode,
                        "--encoder",
                        "x264",
                        "--x264",
                        tools.x264.to_str().unwrap(),
                        "--ffmpeg",
                        wrapper.to_str().unwrap(),
                    ],
                );
                assert_eq!(run.code, 0, "{codec} {container} {mode}: {}", run.stderr);
                let summary: Value = serde_json::from_str(&run.stdout).unwrap();
                let contract: Value = serde_json::from_str(TRANSCODE_SCHEMA).unwrap();
                schema::validate(&summary, &contract, &contract, "$").unwrap();
                assert_eq!(summary["encoded_audio"]["codec"], codec);
                assert_eq!(summary["encoded_audio"]["samples"], decoded.samples);
                let streams = probe_json(
                    &tools,
                    &[
                        "-select_streams",
                        "a",
                        "-show_entries",
                        "stream=codec_name,profile,channels,sample_rate,start_pts,duration_ts",
                    ],
                    &out,
                );
                let stream = &streams["streams"][0];
                assert_eq!(
                    stream["codec_name"],
                    if mode == "opus" { "opus" } else { "aac" }
                );
                assert_eq!(stream["channels"], decoded.output.channels);
                assert_eq!(stream["sample_rate"], "48000");
                assert_eq!(stream["start_pts"], 0);
                assert_eq!(stream["duration_ts"], decoded.samples);
                let oracle = dir.join("oracle.mp4");
                let status = Command::new(&tools.ffmpeg)
                    .args(["-nostdin", "-v", "error", "-y"])
                    .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
                    .arg("-i")
                    .arg(&source)
                    .args(["-c:v", "libx264", "-c:a", encoder])
                    .arg(&oracle)
                    .status()
                    .unwrap();
                assert!(status.success());
                let mut oracle = probe_json(
                    &tools,
                    &[
                        "-select_streams",
                        "a",
                        "-show_entries",
                        "stream=codec_name,profile,channels,sample_rate,start_pts,duration_ts",
                    ],
                    &oracle,
                );
                if codec == "opus" && container == "mp4" {
                    assert!(
                        opus_mp4_padding_pair(
                            codec,
                            container,
                            mode,
                            decoded.samples,
                            oracle["streams"][0]["duration_ts"].as_u64().unwrap()
                        ),
                        "changed or stale Opus MP4 padding exception: {oracle}"
                    );
                    oracle["streams"][0]["duration_ts"] = serde_json::json!(decoded.samples);
                }
                if streams != oracle {
                    mismatches.push(format!(
                        "{codec} {container} {mode}: CoreAV {streams}, FFmpeg {oracle}"
                    ));
                }
                decodes_cleanly(&tools, &out);
                let audio_only = dir.join(format!("{codec}-{container}-{mode}-audio.mp4"));
                let run = Command::new(bin())
                    .args(["ffmpeg", "-i"])
                    .arg(&source)
                    .args(["-vn", "-c:a", encoder])
                    .arg(&audio_only)
                    .env("COREAV_FFMPEG", &wrapper)
                    .env("COREAV_FALLBACK", NO_FALLBACK)
                    .output()
                    .unwrap();
                assert!(
                    run.status.success(),
                    "{codec} {container} {mode}: {}",
                    String::from_utf8_lossy(&run.stderr)
                );
                let audio_streams = probe_json(
                    &tools,
                    &[
                        "-select_streams",
                        "a",
                        "-show_entries",
                        "stream=codec_name,profile,channels,sample_rate,start_pts,duration_ts",
                    ],
                    &audio_only,
                );
                assert_eq!(
                    audio_streams, streams,
                    "{codec} {container} {mode}: audio-only timeline changed"
                );
                let (pcm, errors) = decoded_audio(&tools, &audio_only);
                assert!(!pcm.is_empty());
                assert!(errors.is_empty(), "{codec} {container} {mode}: {errors}");
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    nothing_left(&dir);
}

#[cfg(feature = "libopus")]
#[test]
fn the_opus_encode_selects_the_first_decoded_stream_before_flac() {
    let Some(tools) = tools() else { return };
    let dir = dir("opus-after-aac");
    let source = made(
        &tools,
        &dir,
        "aac-flac.mp4",
        &[
            "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:a:0", "aac", "-c:a:1", "flac",
        ],
    );
    let out = dir.join("out.mp4");
    let mut args = vec![
        source.to_str().unwrap(),
        out.to_str().unwrap(),
        "--audio",
        "opus",
    ];
    args.extend(["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()]);
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let summary: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        summary["encoded_audio"]["stream_index"],
        if cfg!(feature = "aac") { 1 } else { 2 },
        "{summary}"
    );
    assert_eq!(
        summary["encoded_audio"]["codec"],
        if cfg!(feature = "aac") { "aac" } else { "flac" },
        "{summary}"
    );
    nothing_left(&dir);
}

#[test]
fn ffmpeg_aac_sources_use_the_build_decoder() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-aac-source");
    let source = made(&tools, &dir, "source.mp4", &["-ar", "44100", "-c:a", "aac"]);
    for (index, options) in [
        &["-vcodec", "libx264", "-acodec", "aac"][..],
        &["-c:v", "libx264", "-c:a", "aac", "-movflags", "+faststart"],
        &["-c:v", "libx264", "-c:a", "aac"],
        &[
            "-map", "0:v", "-map", "0:a:0", "-c:v", "libx264", "-c:a", "aac",
        ],
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.join(format!("out-{index}.mp4"));
        let run = Command::new(bin())
            .args(["ffmpeg", "-i"])
            .arg(&source)
            .args(options)
            .arg(&output)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        if !cfg!(feature = "aac") {
            assert_eq!(run.status.code(), Some(4));
            assert!(
                String::from_utf8_lossy(&run.stderr).contains("codec this build does not decode")
            );
            assert!(!output.exists());
            continue;
        }
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let oracle = dir.join(format!("oracle-{index}.mp4"));
        let run = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
            .arg("-i")
            .arg(&source)
            .args(options)
            .arg(&oracle)
            .status()
            .unwrap();
        assert!(run.success());
        let fields = [
            "-select_streams",
            "a",
            "-show_entries",
            "stream=codec_name,profile,sample_rate,channels,start_pts,duration_ts",
        ];
        assert_eq!(
            probe_json(&tools, &fields, &output),
            probe_json(&tools, &fields, &oracle)
        );
    }
    nothing_left(&dir);
}

fn the_opus_before_a_flac_stream_is_taken(audio: &str) {
    let Some(tools) = tools() else { return };
    let dir = dir(&format!("{audio}-after-opus"));
    let source = made(
        &tools,
        &dir,
        "opus-flac.mp4",
        &[
            "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:a:0", "opus", "-strict", "-2",
            "-c:a:1", "flac",
        ],
    );
    let out = dir.join("out.mp4");
    let mut args = vec![
        source.to_str().unwrap(),
        out.to_str().unwrap(),
        "--audio",
        audio,
    ];
    args.extend(["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()]);
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let summary: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary["encoded_audio"]["stream_index"], 1, "{summary}");
    assert_eq!(summary["encoded_audio"]["codec"], "opus", "{summary}");
    nothing_left(&dir);
}

#[test]
fn the_aac_encode_takes_opus_before_a_flac_stream() {
    the_opus_before_a_flac_stream_is_taken("aac");
}

#[cfg(feature = "libopus")]
#[test]
fn the_opus_encode_takes_opus_before_a_flac_stream() {
    the_opus_before_a_flac_stream_is_taken("opus");
}

#[cfg(feature = "libopus")]
#[test]
fn audio_the_opus_encode_does_not_take_is_refused_first() {
    let Some(tools) = tools() else { return };
    let dir = dir("opus-refused");
    let x264 = ["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()];
    for (name, audio, says) in [
        #[cfg(not(feature = "aac"))]
        ("aac.mp4", &["-c:a", "aac"][..], "aac is not decoded"),
        ("pcm.mkv", &["-c:a", "pcm_s16le"][..], "pcm is not decoded"),
        (
            "six.mkv",
            &[
                "-af",
                "pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0",
                "-c:a",
                "flac",
            ],
            "6 channels",
        ),
    ] {
        let source = made(&tools, &dir, name, audio);
        let out = dir.join("out.mp4");
        let mut args = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--audio",
            "opus",
        ];
        args.extend(x264);
        let run = transcode(Some(&tools), &args);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        let error: Value = serde_json::from_str(run.stderr.trim()).unwrap();
        assert_eq!(error["kind"], "unsupported_feature", "{name}");
        assert!(
            error["message"].as_str().unwrap().contains(says),
            "{name}: {error}"
        );
        assert!(!out.exists());
    }
    nothing_left(&dir);
}

#[test]
fn the_aac_encode_takes_the_place_of_the_source_audio() {
    let Some(tools) = tools() else { return };
    let dir = dir("aac");
    let schema: Value = serde_json::from_str(TRANSCODE_SCHEMA).unwrap();
    let x264 = ["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()];
    for (name, audio, codec, channels, rate) in [
        (
            "flac-mono.mp4",
            &["-ac", "1", "-ar", "44100", "-c:a", "flac"][..],
            "flac",
            1,
            44_100,
        ),
        (
            "mp3-stereo.mkv",
            &["-ac", "2", "-c:a", "libmp3lame"],
            "mp3",
            2,
            48_000,
        ),
        (
            "flac-stereo.mkv",
            &["-ac", "2", "-ar", "32000", "-c:a", "flac"],
            "flac",
            2,
            32_000,
        ),
    ] {
        let source = made(&tools, &dir, name, audio);
        let out = dir.join(format!("{name}.mp4"));
        let mut args = vec![
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            "--audio",
            "aac",
        ];
        args.extend(x264);
        let run = transcode(Some(&tools), &args);
        assert_eq!(run.code, 0, "{name}: {}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        schema::validate(&summary, &schema, &schema, "$").unwrap();
        let encoded = &summary["encoded_audio"];
        assert_eq!(encoded["stream_index"], 1, "{name}");
        assert_eq!(encoded["codec"], codec);
        assert_eq!(encoded["encoder"], "aac");
        assert_eq!(encoded["channels"], channels);
        assert_eq!(encoded["sample_rate"], rate);
        assert_eq!(encoded["bit_rate"], Value::Null);
        assert_eq!(summary["audio"], serde_json::json!([]));
        let samples = encoded["samples"].as_u64().unwrap();
        // Two seconds at the source's rate, to the millisecond (an MP3
        // decoder's own trimming).
        assert!(
            samples.abs_diff(2 * rate) <= rate / 1000,
            "{name}: {samples}"
        );
        let delay = encoded["pre_skip"].as_u64().unwrap();
        assert_eq!(
            encoded["packets"].as_u64().unwrap(),
            (delay + samples).div_ceil(1024),
            "{name}"
        );
        let streams = probe_json(
            &tools,
            &[
                "-show_entries",
                "stream=codec_name,profile,channels,sample_rate,start_pts,duration_ts",
            ],
            &out,
        );
        let streams = streams["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "{name}");
        assert_eq!(streams[1]["codec_name"], "aac");
        assert_eq!(streams[1]["profile"], "LC");
        assert_eq!(streams[1]["channels"], channels);
        assert_eq!(streams[1]["sample_rate"], rate.to_string());
        // The edit list presents every sample from time 0, and no more: it
        // leaves out the encoder's delay and the last frame's padding.
        assert_eq!(streams[1]["start_pts"], 0, "{name}");
        assert_eq!(streams[1]["duration_ts"], samples, "{name}");
        let (pcm, messages) = decoded_audio(&tools, &out);
        assert!(messages.is_empty(), "{name}: {messages}");
        assert!(!pcm.is_empty(), "{name}");
        decodes_cleanly(&tools, &out);
    }
    // A bit rate, and the default one's output is larger.
    let source = dir.join("flac-mono.mp4");
    let out = dir.join("low.mp4");
    let mut args = vec![
        source.to_str().unwrap(),
        out.to_str().unwrap(),
        "--audio",
        "aac",
        "--audio-bitrate",
        "24",
    ];
    args.extend(x264);
    let run = transcode(Some(&tools), &args);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let summary: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary["encoded_audio"]["bit_rate"], 24_000);
    let size = |p: &Path| {
        probe_json(
            &tools,
            &["-select_streams", "a", "-show_entries", "stream=bit_rate"],
            p,
        )["streams"][0]["bit_rate"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    assert!(size(&out) < size(&dir.join("flac-mono.mp4.mp4")));
    nothing_left(&dir);
}

#[cfg(unix)]
#[test]
fn audio_the_aac_encode_does_not_take_is_refused_first() {
    let Some(tools) = tools() else { return };
    let dir = dir("aac-refused");
    let x264 = ["--encoder", "x264", "--x264", tools.x264.to_str().unwrap()];
    let without = script(
        &dir,
        "ffmpeg-without-aac",
        "printf \"Unknown encoder 'aac'\\n\" >&2; exit 1",
    );
    let flac = made(&tools, &dir, "flac.mp4", &["-c:a", "flac"]);
    for (name, source, ffmpeg, says) in [
        #[cfg(not(feature = "aac"))]
        (
            "aac",
            made(&tools, &dir, "aac.mp4", &["-c:a", "aac"]),
            None,
            "aac is not decoded",
        ),
        (
            "six",
            made(
                &tools,
                &dir,
                "six.mkv",
                &[
                    "-af",
                    "pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0",
                    "-c:a",
                    "flac",
                ],
            ),
            None,
            "6 channels",
        ),
        (
            "96k",
            made(&tools, &dir, "96k.mkv", &["-ar", "96000", "-c:a", "flac"]),
            None,
            "at 96000 Hz",
        ),
        (
            "no-ffmpeg",
            flac.clone(),
            Some(Path::new("/nonexistent/ffmpeg")),
            "no ffmpeg program for AAC audio",
        ),
        (
            "without-aac",
            flac.clone(),
            Some(without.as_path()),
            "has no aac encoder",
        ),
    ] {
        let out = dir.join("out.mp4");
        let mut command = Command::new(bin());
        command
            .args(["transcode", source.to_str().unwrap(), out.to_str().unwrap()])
            .args(["--audio", "aac"])
            .args(x264)
            .env("COREAV_FFMPEG", &tools.ffmpeg);
        match ffmpeg {
            // Named by the variable, which finds nothing when it names no
            // file.
            Some(path) if !path.exists() => command.env("COREAV_FFMPEG", path),
            Some(path) => command.arg("--ffmpeg").arg(path),
            None => &mut command,
        };
        let run = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(1), "{name}: {stderr}");
        let error: Value = serde_json::from_str(stderr.trim()).unwrap();
        assert_eq!(error["kind"], "unsupported_feature", "{name}");
        assert!(
            error["message"].as_str().unwrap().contains(says),
            "{name}: {error}"
        );
        assert!(!out.exists());
    }
    nothing_left(&dir);
}

/// `coreav ffmpeg` lines that encode the audio with libopus beside the
/// video with libx264 (`docs/design/transcode.md`, "Through `coreav
/// ffmpeg`"): run natively, with no fallback, and `-b:a` taken as the
/// Opus bit rate; the lines the pipeline does not take refused.
#[cfg(feature = "libopus")]
#[test]
fn ffmpeg_libopus_lines_encode_the_audio() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-libopus");
    let source = made(&tools, &dir, "in.mp4", &["-ac", "2", "-c:a", "flac"]);
    let log = dir.join("fallback.log");
    let ffmpeg = |args: &[&str], strict: bool| {
        let mut command = Command::new(bin());
        if strict {
            command.env("COREAV_STRICT_SAFE", "1");
        }
        let out = command
            .arg("ffmpeg")
            .args(args)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FALLBACK_LOG", &log)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let input = source.to_str().unwrap();
    let mut rates = Vec::new();
    for (name, rate) in [("default.mp4", None), ("low.mp4", Some("24k"))] {
        let out = dir.join(name);
        let mut args = vec!["-i", input, "-c:v", "libx264", "-c:a", "libopus"];
        args.extend(rate.iter().flat_map(|r| ["-b:a", *r]));
        args.push(out.to_str().unwrap());
        let (code, stderr) = ffmpeg(&args, false);
        assert_eq!(code, 0, "{name}: {stderr}");
        assert!(
            !log.exists() || std::fs::read(&log).unwrap().is_empty(),
            "{name}: fell back"
        );
        let streams = probe_json(
            &tools,
            &[
                "-show_entries",
                "stream=codec_name,channels,start_pts,bit_rate",
            ],
            &out,
        );
        let streams = streams["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "{name}");
        assert_eq!(streams[1]["codec_name"], "opus");
        assert_eq!(streams[1]["channels"], 2);
        assert_eq!(streams[1]["start_pts"], 0);
        rates.push(
            streams[1]["bit_rate"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap(),
        );
        decodes_cleanly(&tools, &out);
    }
    assert!(rates[1] < rates[0], "{rates:?}");
    let out = dir.join("refused.mp4");
    let out = out.to_str().unwrap();
    for (args, says) in [
        (
            vec![
                "-i", input, "-c:v", "libx264", "-c:a", "libopus", "-b:a", "4k", out,
            ],
            "-b:a",
        ),
        (
            vec!["-i", input, "-c:v", "copy", "-c:a", "libopus", out],
            "libopus",
        ),
        (
            vec!["-i", input, "-c:v", "libx264", "-b:a", "64k", out],
            "coreav ffmpeg: strict-safe mode never runs the ffmpeg program, so it cannot encode AAC audio: use -c:a copy or libopus, or run without --strict-safe and COREAV_STRICT_SAFE\n",
        ),
    ] {
        let (code, stderr) = ffmpeg(&args, true);
        assert_eq!(code, 4, "{args:?}: {stderr}");
        if !coreav_worker::enforces_memory_limit() {
            assert_eq!(
                stderr,
                "coreav ffmpeg: strict-safe: no enforceable memory limit for the sandbox on this platform, so it starts no sandboxed decoder or encoder, or run without --strict-safe and COREAV_STRICT_SAFE\n"
            );
            continue;
        }
        if says.starts_with("coreav ffmpeg: ") {
            assert_eq!(stderr, says, "{args:?}: {stderr}");
        } else {
            assert!(stderr.contains(says), "{args:?}: {stderr}");
        }
    }
    nothing_left(&dir);
}

/// `coreav ffmpeg` lines that encode the audio with FFmpeg's `aac` beside
/// the video with libx264 (`docs/design/transcode.md`, "Through `coreav
/// ffmpeg`"): run natively, with no fallback, and `-b:a` taken as the AAC
/// bit rate; the lines the pipeline does not take refused before anything
/// is encoded.
#[cfg(unix)]
#[test]
fn ffmpeg_aac_lines_encode_the_audio() {
    let Some(tools) = tools() else { return };
    let dir = dir("ffmpeg-aac");
    let source = made(
        &tools,
        &dir,
        "in.mp4",
        &["-ac", "2", "-ar", "44100", "-c:a", "flac"],
    );
    let log = dir.join("fallback.log");
    let ffmpeg = |args: &[&str], strict: bool, program: &Path| {
        let mut command = Command::new(bin());
        if strict {
            command.env("COREAV_STRICT_SAFE", "1");
        }
        let out = command
            .arg("ffmpeg")
            .args(args)
            .env("COREAV_FFMPEG", program)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .env("COREAV_FALLBACK_LOG", &log)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let input = source.to_str().unwrap();
    let mut rates = Vec::new();
    for (name, rate) in [("default.mp4", None), ("low.mp4", Some("96k"))] {
        let out = dir.join(name);
        let mut args = vec!["-i", input, "-c:v", "libx264", "-c:a", "aac"];
        args.extend(rate.iter().flat_map(|r| ["-b:a", *r]));
        args.push(out.to_str().unwrap());
        let (code, stderr) = ffmpeg(&args, false, &tools.ffmpeg);
        assert_eq!(code, 0, "{name}: {stderr}");
        assert!(
            !log.exists() || std::fs::read(&log).unwrap().is_empty(),
            "{name}: fell back"
        );
        let streams = probe_json(
            &tools,
            &[
                "-show_entries",
                "stream=codec_name,profile,channels,sample_rate,start_pts,bit_rate",
            ],
            &out,
        );
        let streams = streams["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "{name}");
        assert_eq!(streams[1]["codec_name"], "aac");
        assert_eq!(streams[1]["profile"], "LC");
        assert_eq!(streams[1]["channels"], 2);
        assert_eq!(streams[1]["sample_rate"], "44100");
        assert_eq!(streams[1]["start_pts"], 0);
        rates.push(
            streams[1]["bit_rate"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap(),
        );
        decodes_cleanly(&tools, &out);
    }
    assert!(rates[1] < rates[0], "{rates:?}");
    // Strict-safe mode refuses the line before the input is read, and says
    // so in the fallback log.
    let out = dir.join("refused.mp4");
    let out = out.to_str().unwrap();
    let (code, stderr) = ffmpeg(
        &["-i", "missing.mp4", "-c:v", "libx264", "-c:a", "aac", out],
        true,
        &tools.ffmpeg,
    );
    assert_eq!(code, 4, "{stderr}");
    assert!(
        stderr.contains("cannot encode AAC audio: use -c:a copy or libopus"),
        "{stderr}"
    );
    let lines: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["tool"], "ffmpeg");
    assert_eq!(lines[0]["not_run"], "strict_safe");
    assert_eq!(
        lines[0]["reason"],
        "encoding audio with aac in strict-safe mode (its encoder is the ffmpeg program)"
    );
    #[cfg(not(feature = "aac"))]
    let aac = made(&tools, &dir, "aac.mp4", &["-c:a", "aac"]);
    let fast = made(&tools, &dir, "96k.mkv", &["-ar", "96000", "-c:a", "flac"]);
    let two = made(
        &tools,
        &dir,
        "two.mkv",
        &["-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:a", "flac"],
    );
    let without = script(
        &dir,
        "ffmpeg-without-aac",
        "printf \"Unknown encoder 'aac'\\n\" >&2; exit 1",
    );
    let line = |source: &Path, extra: &[&'static str]| {
        let mut args = vec!["-i".to_owned(), source.to_str().unwrap().to_owned()];
        args.extend(extra.iter().map(|a| (*a).to_owned()));
        args.push(out.to_owned());
        args
    };
    let encoded = ["-c:v", "libx264", "-c:a", "aac"];
    let nowhere = Path::new("/nonexistent/ffmpeg");
    for (args, program, says) in [
        (
            line(&source, &["-c:v", "libx264", "-c:a", "aac", "-b:a", "8k"]),
            tools.ffmpeg.as_path(),
            "'-b:a 8k' is not supported: the AAC bit rate must be from 16k to 512k",
        ),
        (
            line(&two, &["-c:v", "copy", "-c:a", "aac"]),
            tools.ffmpeg.as_path(),
            "copied video beside encoded audio from other containers than MP4/MOV",
        ),
        (
            line(&source, &["-c:v", "libx264", "-c:a", "aac", "-ar", "48000"]),
            tools.ffmpeg.as_path(),
            "-ar",
        ),
        #[cfg(not(feature = "aac"))]
        (
            line(&aac, &encoded),
            tools.ffmpeg.as_path(),
            "codec this build does not decode",
        ),
        (
            line(&fast, &encoded),
            tools.ffmpeg.as_path(),
            "encoding audio sampled outside 8 to 64 kHz with aac",
        ),
        (
            line(&two, &["-map", "0", "-c:v", "libx264", "-c:a", "aac"]),
            tools.ffmpeg.as_path(),
            "encoding more than one audio stream with aac",
        ),
        (
            line(
                &two,
                &[
                    "-map", "0", "-c:v", "libx264", "-c:a", "aac", "-c:a:1", "copy",
                ],
            ),
            tools.ffmpeg.as_path(),
            "copying audio beside the audio stream aac encodes",
        ),
        (
            line(&source, &encoded),
            nowhere,
            "no ffmpeg program for AAC audio",
        ),
        (
            line(&source, &encoded),
            without.as_path(),
            "has no aac encoder",
        ),
    ] {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stderr) = ffmpeg(&args, false, program);
        assert_eq!(code, 4, "{args:?}: {stderr}");
        assert!(stderr.contains(says), "{args:?}: {stderr}");
        assert!(!Path::new(out).exists(), "{args:?}");
    }
    nothing_left(&dir);
}

/// A Matroska audio stream that starts after the video keeps its start
/// through the audio encodes, as FFmpeg's encode of the same command does:
/// the output's audio starts where FFmpeg's does, to within one frame.
#[test]
fn the_audio_encodes_keep_a_matroska_audio_start() {
    let Some(tools) = tools() else { return };
    let dir = dir("audio-start");
    let source = dir.join("late.mkv");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=64x64:rate=10:duration=2")
        .args(["-itsoffset", "0.5", "-f", "lavfi", "-i"])
        .arg("sine=sample_rate=44100:duration=1")
        .args(["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-bf", "0"])
        .args(["-pix_fmt", "yuv420p", "-c:a", "flac"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let start = |path: &Path| {
        probe_json(
            &tools,
            &["-select_streams", "a", "-show_entries", "stream=start_time"],
            path,
        )["streams"][0]["start_time"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    let mut encoders = vec![("aac", "aac", 1024.0 / 44_100.0)];
    if cfg!(feature = "libopus") {
        encoders.push(("opus", "libopus", 0.02));
    }
    for (mode, codec, frame) in encoders {
        let oracle = dir.join(format!("{codec}-ffmpeg.mp4"));
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(&source)
            .args(["-c:v", "libx264", "-c:a", codec])
            .arg(&oracle)
            .status()
            .unwrap();
        assert!(status.success(), "{codec}");
        let expected = start(&oracle);
        assert!(expected > 0.4, "{codec}: {expected}");
        let transcoded = dir.join(format!("{mode}-transcode.mp4"));
        let run = transcode(
            Some(&tools),
            &[
                source.to_str().unwrap(),
                transcoded.to_str().unwrap(),
                "--audio",
                mode,
                "--encoder",
                "x264",
                "--x264",
                tools.x264.to_str().unwrap(),
            ],
        );
        assert_eq!(run.code, 0, "{mode}: {}", run.stderr);
        let line = dir.join(format!("{codec}-ffmpeg-line.mp4"));
        let out = Command::new(bin())
            .args(["ffmpeg", "-i"])
            .arg(&source)
            .args(["-c:v", "libx264", "-c:a", codec])
            .arg(&line)
            .env("COREAV_FFMPEG", &tools.ffmpeg)
            .env("COREAV_X264", &tools.x264)
            .env("COREAV_FALLBACK", NO_FALLBACK)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{codec}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for path in [&transcoded, &line] {
            let got = start(path);
            assert!(
                (got - expected).abs() <= frame + 1e-6,
                "{}: starts at {got}, FFmpeg's at {expected}",
                path.display()
            );
            decodes_cleanly(&tools, path);
        }
    }
    nothing_left(&dir);
}
