//! Copies keep how the picture is turned, the track header's matrix
//! multiplied by the movie header's, and encodes turn the picture itself,
//! against the pinned `ffmpeg`.
#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::Command;

use coreav_isobmff::{Allowlist, FileSource, IDENTITY_MATRIX, Limits, TrackKind};

const ONE: i32 = 0x1_0000;
const W: i32 = 0x4000_0000;
const TURN_90: [i32; 9] = [0, ONE, 0, -ONE, 0, 0, 0, 0, W];
const TURN_180: [i32; 9] = [-ONE, 0, 0, 0, -ONE, 0, 0, 0, W];
const TURN_270: [i32; 9] = [0, -ONE, 0, ONE, 0, 0, 0, 0, W];
const MIRROR: [i32; 9] = [-ONE, 0, 0, 0, ONE, 0, 0, 0, W];
const FLIP: [i32; 9] = [ONE, 0, 0, 0, -ONE, 0, 0, 0, W];
const TRANSPOSE: [i32; 9] = [0, ONE, 0, ONE, 0, 0, 0, 0, W];
const ANTITRANSPOSE: [i32; 9] = [0, -ONE, 0, -ONE, 0, 0, 0, 0, W];
const TURN_30: [i32; 9] = [56_756, 32_768, 0, -32_768, 56_756, 0, 0, 0, W];
const MIRROR_30: [i32; 9] = [-56_756, 32_768, 0, 32_768, 56_756, 0, 0, 0, W];
const MOVED_90: [i32; 9] = [0, ONE, 0, -ONE, 0, 0, 48 * ONE, 0, W];
const MOVED: [i32; 9] = [ONE, 0, 0, 0, ONE, 0, 10 * ONE, 5 * ONE, W];
const DOUBLE: [i32; 9] = [2 * ONE, 0, 0, 0, 2 * ONE, 0, 0, 0, W];
const SHEAR: [i32; 9] = [ONE, ONE / 2, 0, 0, ONE, 0, 0, 0, W];
const PERSPECTIVE: [i32; 9] = [ONE, 0, W / 4, 0, ONE, 0, 0, 0, W];

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("display-matrix-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn oracle(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn native(dir: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg", "-v", "error", "-y"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn source(dir: &Path) -> Vec<u8> {
    oracle(
        dir,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=25:duration=3",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-g",
            "25",
            "-bf",
            "2",
            "-pix_fmt",
            "yuv420p",
            "source.mp4",
        ],
    );
    std::fs::read(dir.join("source.mp4")).unwrap()
}

/// `source` with the matrices of its only track and of the movie.
fn turned(source: &[u8], track: [i32; 9], movie: [i32; 9]) -> Vec<u8> {
    let mut out = source.to_vec();
    for (kind, matrix, at) in [(b"tkhd", track, 44), (b"mvhd", movie, 40)] {
        let found: Vec<usize> = (0..out.len() - 4)
            .filter(|i| &out[*i..*i + 4] == kind)
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(out[found[0] + 4], 0, "version");
        for (i, value) in matrix.iter().enumerate() {
            let at = found[0] + at + 4 * i;
            out[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
    }
    out
}

/// The matrices of the video track and of the movie.
fn matrices(path: &Path) -> ([i32; 9], [i32; 9]) {
    let movie = coreav_isobmff::probe(
        FileSource::open(path).unwrap(),
        &Limits::default(),
        &Allowlist::listing(),
    )
    .unwrap();
    assert_eq!(movie.tracks.len(), 1);
    assert_eq!(movie.tracks[0].kind, TrackKind::Video);
    (movie.tracks[0].matrix, movie.matrix)
}

/// Whether the video of a Matroska file has a projection, and its pose.
fn pose(path: &Path) -> (bool, [f64; 3]) {
    let segment = coreav_mkv::probe(
        coreav_isobmff::FileSource::open(path).unwrap(),
        &coreav_mkv::Limits::default(),
        &coreav_mkv::Allowlist::any(),
    )
    .unwrap();
    let video = segment.tracks[0].video.unwrap();
    assert_eq!(video.projection_type, 0);
    (video.projection_present, video.pose)
}

/// The pictures as `ffmpeg` shows them, turned and mirrored.
fn shown(dir: &Path, name: &str) -> Vec<u8> {
    oracle(dir, &["-i", name, "-map", "0:v", "-f", "framemd5", "-"])
}

#[test]
fn copies_turn_the_picture_as_the_pinned_ffmpeg_does() {
    let scratch = Scratch::new("copies");
    let dir = &scratch.0;
    let source = source(dir);
    let all = [
        IDENTITY_MATRIX,
        TURN_90,
        TURN_180,
        TURN_270,
        MIRROR,
        FLIP,
        TRANSPOSE,
        TURN_30,
        MOVED_90,
        MOVED,
        DOUBLE,
        SHEAR,
        PERSPECTIVE,
    ];
    let mut cases: Vec<_> = all
        .iter()
        .flat_map(|matrix| [(*matrix, IDENTITY_MATRIX), (IDENTITY_MATRIX, *matrix)])
        .collect();
    for track in [TURN_90, MIRROR, MOVED_90, TURN_30] {
        cases.extend(
            [TURN_90, TRANSPOSE, TURN_30, MOVED, DOUBLE, PERSPECTIVE].map(|movie| (track, movie)),
        );
    }
    for (track, movie) in cases {
        let case = format!("track {track:?}, movie {movie:?}");
        std::fs::write(dir.join("in.mp4"), turned(&source, track, movie)).unwrap();
        for tail in [&["-c", "copy"][..], &["-ss", "1", "-t", "1", "-c", "copy"]] {
            let args = |out| [&["-i", "in.mp4"], tail, &[out]].concat();
            oracle(dir, &args("theirs.mp4"));
            native(dir, &args("ours.mp4"));
            let theirs = matrices(&dir.join("theirs.mp4"));
            assert_eq!(theirs.1, IDENTITY_MATRIX, "{case}");
            assert_eq!(matrices(&dir.join("ours.mp4")), theirs, "{case}, {tail:?}");
        }
        oracle(dir, &["-i", "in.mp4", "-c", "copy", "theirs.mkv"]);
        native(dir, &["-i", "in.mp4", "-c", "copy", "ours.mkv"]);
        let (ours, theirs) = (pose(&dir.join("ours.mkv")), pose(&dir.join("theirs.mkv")));
        assert_eq!(ours.0, theirs.0, "{case}");
        for (ours, theirs) in ours.1.iter().zip(theirs.1) {
            assert!((ours - theirs).abs() < 1e-9, "{case}: {ours} {theirs}");
        }
        if [TURN_90, MIRROR, TRANSPOSE].contains(&movie) {
            native(dir, &["-i", "in.mp4", "-c", "copy", "ours.mp4"]);
            for ours in ["ours.mp4", "ours.mkv"] {
                let theirs = ours.replace("ours", "theirs");
                oracle(dir, &["-i", "in.mp4", "-c", "copy", &theirs]);
                assert_eq!(shown(dir, ours), shown(dir, &theirs), "{case}, {ours}");
            }
        }
    }
}

/// The size, pixel shape and rotation that `ffprobe` finds in an encode.
#[cfg(feature = "native-h264")]
fn stated(dir: &Path, name: &str) -> String {
    let out = Command::new(test_oracle::require().ffprobe())
        .args(["-v", "error", "-of", "json", "-show_entries"])
        .arg("stream=width,height,sample_aspect_ratio:stream_side_data")
        .arg(name)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// A native encode with the pinned `ffmpeg`'s libx264, so that equal frames
/// give equal pictures.
#[cfg(feature = "native-h264")]
fn encode(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-v", "error", "-y"])
        .args(args)
        .current_dir(dir)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

#[test]
#[cfg(feature = "native-h264")]
fn encodes_turn_the_picture_as_the_pinned_ffmpeg_does() {
    let scratch = Scratch::new("encodes");
    let dir = &scratch.0;
    source(dir);
    oracle(
        dir,
        &[
            "-i",
            "source.mp4",
            "-t",
            "0.4",
            "-vf",
            "setsar=4/3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "short.mp4",
        ],
    );
    let source = std::fs::read(dir.join("short.mp4")).unwrap();
    let compared = |input: &str, before: &[&str], options: &[&str], case: &str| {
        for name in ["mp4", "mkv"] {
            let (ours, theirs) = (format!("ours.{name}"), format!("theirs.{name}"));
            let args = |out| [before, &["-i", input], options, &[out]].concat();
            oracle(dir, &args(&theirs));
            let done = encode(dir, &args(&ours));
            assert!(
                done.status.success(),
                "{case}, {name}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            assert_eq!(stated(dir, &ours), stated(dir, &theirs), "{case}, {name}");
            assert_eq!(shown(dir, &ours), shown(dir, &theirs), "{case}, {name}");
        }
    };
    let x264 = ["-c:v", "libx264"];
    for (track, movie) in [
        (TURN_90, IDENTITY_MATRIX),
        (TURN_180, IDENTITY_MATRIX),
        (TURN_270, IDENTITY_MATRIX),
        (MIRROR, IDENTITY_MATRIX),
        (FLIP, IDENTITY_MATRIX),
        (TRANSPOSE, IDENTITY_MATRIX),
        (MOVED_90, IDENTITY_MATRIX),
        (MOVED, IDENTITY_MATRIX),
        (DOUBLE, IDENTITY_MATRIX),
        (PERSPECTIVE, IDENTITY_MATRIX),
        (IDENTITY_MATRIX, TURN_90),
        (IDENTITY_MATRIX, TRANSPOSE),
        (TURN_90, MIRROR),
    ] {
        let case = format!("track {track:?}, movie {movie:?}");
        std::fs::write(dir.join("in.mp4"), turned(&source, track, movie)).unwrap();
        compared("in.mp4", &[], &x264, &case);
        compared("in.mp4", &["-noautorotate"], &x264, &case);
    }
    std::fs::write(
        dir.join("in.mp4"),
        turned(&source, TRANSPOSE, IDENTITY_MATRIX),
    )
    .unwrap();
    oracle(dir, &["-i", "in.mp4", "-c", "copy", "in.mkv"]);
    compared("in.mkv", &[], &x264, "a Matroska projection");
    let messages = "h264_metadata=display_orientation=insert:rotate=90:flip=horizontal";
    for name in ["message.mp4", "message.mkv"] {
        let filter = ["-c", "copy", "-bsf:v", messages, name];
        oracle(dir, &[&["-i", "short.mp4"], &filter[..]].concat());
        compared(name, &[], &x264, "a message in the video");
        // FFmpeg states the message's turn in the output instead.
        let kept = |out| ["-noautorotate", "-i", name, "-c:v", "libx264", out];
        oracle(dir, &kept("theirs.mp4"));
        assert!(encode(dir, &kept("ours.mp4")).status.success());
        let stored = |out| {
            let decode = ["-noautorotate", "-i", out, "-f", "framemd5", "-"];
            oracle(dir, &decode)
        };
        assert!(stored("ours.mp4") == stored("theirs.mp4"), "{name}");
    }
    // The message is in the first group of pictures alone.
    let shape = ["-vf", "setsar=4/3", "-g", "4", "-bf", "0"];
    let groups = [&x264[..], &shape, &["groups.mp4"]].concat();
    oracle(
        dir,
        &[&["-i", "source.mp4", "-t", "0.4"], &groups[..]].concat(),
    );
    let filter = ["-c", "copy", "-bsf:v", messages, "first.mp4"];
    oracle(dir, &[&["-i", "groups.mp4"], &filter[..]].concat());
    // An edit list hides the only keyframe, and with it the message.
    let one = [&x264[..], &["-g", "50", "-bf", "0", "one.mp4"]].concat();
    oracle(
        dir,
        &[&["-i", "source.mp4", "-t", "0.4"], &one[..]].concat(),
    );
    let filter = ["-c", "copy", "-bsf:v", messages, "whole.mp4"];
    oracle(dir, &[&["-i", "one.mp4"], &filter[..]].concat());
    oracle(
        dir,
        &["-ss", "0.12", "-i", "whole.mp4", "-c", "copy", "cut.mp4"],
    );
    // A later message asks for another turn, after the last frame written.
    let half = "h264_metadata=display_orientation=insert:rotate=180";
    let filter = ["-c", "copy", "-bsf:v", half, "half.mp4"];
    oracle(dir, &[&["-i", "one.mp4"], &filter[..]].concat());
    std::fs::write(dir.join("list.txt"), "file 'whole.mp4'\nfile 'half.mp4'\n").unwrap();
    let joined = ["-c", "copy", "changes.mp4"];
    oracle(
        dir,
        &[&["-f", "concat", "-i", "list.txt"], &joined[..]].concat(),
    );
    // The message comes with a keyframe after the last frame written.
    std::fs::write(dir.join("list.txt"), "file 'one.mp4'\nfile 'whole.mp4'\n").unwrap();
    let joined = ["-c", "copy", "later.mkv"];
    oracle(
        dir,
        &[&["-f", "concat", "-i", "list.txt"], &joined[..]].concat(),
    );
    // Keyframes that the pictures shown before them don't start at.
    let open = "keyint=4:min-keyint=4:bframes=3:b-adapt=0:open-gop=1:scenecut=0";
    let open = [&x264[..], &["-x264-params", open, "open.mp4"]].concat();
    oracle(
        dir,
        &[&["-i", "source.mp4", "-t", "0.8"], &open[..]].concat(),
    );
    let filter = ["-c", "copy", "-bsf:v", messages, "every.mp4"];
    oracle(dir, &[&["-i", "open.mp4"], &filter[..]].concat());
    // The same with the message in the first keyframe alone: the others get a
    // type that states nothing.
    let mut bytes = std::fs::read(dir.join("every.mp4")).unwrap();
    let message = |bytes: &[u8]| bytes.starts_with(&[47, 3, 0x48, 0]);
    let places: Vec<_> = (0..bytes.len())
        .filter(|at| message(&bytes[*at..]))
        .collect();
    assert!(places.len() > 1);
    for at in &places[1..] {
        bytes[*at] = 200;
    }
    std::fs::write(dir.join("only.mp4"), bytes).unwrap();
    // In Matroska, FFmpeg starts at the keyframe before the picture asked for,
    // which follows a later keyframe in the file here.
    oracle(dir, &["-i", "only.mp4", "-c", "copy", "only.mkv"]);
    let late = &["-ss", "0.48"][..];
    for (input, before, after) in [
        ("first.mp4", &["-ss", "0.24"][..], &[][..]),
        ("first.mp4", &[], &["-ss", "0.24"]),
        ("cut.mp4", &[], &[]),
        ("changes.mp4", &[], &["-frames:v", "10"]),
        ("later.mkv", &["-ss", "0.12"], &["-t", "0.12"]),
        ("every.mp4", late, &[]),
        ("only.mp4", late, &[]),
        ("only.mkv", &["-ss", "0.08"], &[]),
        ("only.mp4", &[], late),
    ] {
        let args = |out| [before, &["-i", input], after, &x264, &[out]].concat();
        oracle(dir, &args("theirs.mp4"));
        let done = encode(dir, &args("ours.mp4"));
        let error = String::from_utf8_lossy(&done.stderr);
        assert!(
            done.status.success(),
            "{input} {before:?} {after:?}: {error}"
        );
        let same =
            |of: &dyn Fn(&str) -> bool| assert!(of("ours.mp4"), "{input} {before:?} {after:?}");
        same(&|ours| stated(dir, ours) == stated(dir, "theirs.mp4"));
        same(&|ours| shown(dir, ours) == shown(dir, "theirs.mp4"));
    }
    let sized = [&x264[..], &["-s", "48x64"]].concat();
    compared("in.mp4", &[], &sized, "the size of the turned picture");
    let cropped = [&x264[..], &["-vf", "crop=32:48:8:10"]].concat();
    compared("in.mp4", &[], &cropped, "a crop of the turned picture");
    // With `-noautorotate` the matrix stays as it is, also at another size.
    for (track, movie) in [
        (MOVED, IDENTITY_MATRIX),
        (MOVED_90, IDENTITY_MATRIX),
        (MOVED_90, TURN_90),
        (TURN_90, MOVED),
    ] {
        std::fs::write(dir.join("kept.mp4"), turned(&source, track, movie)).unwrap();
        for options in [["-vf", "scale=32:24"], ["-vf", "crop=32:24:8:10"]] {
            let input = ["-noautorotate", "-i", "kept.mp4"];
            let args = |out| [&input[..], &x264, &options, &[out]].concat();
            oracle(dir, &args("theirs.mp4"));
            let done = encode(dir, &args("ours.mp4"));
            let error = String::from_utf8_lossy(&done.stderr);
            assert!(done.status.success(), "{track:?}, {movie:?}: {error}");
            let ours = matrices(&dir.join("ours.mp4"));
            let theirs = matrices(&dir.join("theirs.mp4"));
            assert_eq!(ours, theirs, "{track:?}, {movie:?}, {options:?}");
        }
    }
    // The two scale with other rounding, so their pictures differ a little.
    let scaled = |out| ["-i", "in.mp4", "-c:v", "libx264", "-s", "64x48", out];
    oracle(dir, &scaled("theirs.mp4"));
    assert!(encode(dir, &scaled("ours.mp4")).status.success());
    assert_eq!(stated(dir, "ours.mp4"), stated(dir, "theirs.mp4"));
    // The encoder that no option names, also with the size before the turn.
    for options in [&[][..], &["-s", "64x48"]] {
        let args = |out| [&["-i", "in.mp4"], options, &[out]].concat();
        oracle(dir, &args("theirs.mp4"));
        let done = encode(dir, &args("ours.mp4"));
        assert!(
            done.status.success(),
            "{options:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert_eq!(
            stated(dir, "ours.mp4"),
            stated(dir, "theirs.mp4"),
            "{options:?}"
        );
    }
}

/// A sample entry may state fewer rows than the video stream, here by more
/// than FFmpeg cuts off.
#[test]
#[cfg(feature = "native-h264")]
fn a_size_asked_for_is_that_of_the_turned_picture() {
    let scratch = Scratch::new("asked");
    let dir = &scratch.0;
    let mut source = source(dir);
    let entry = (0..source.len() - 4)
        .find(|at| &source[*at..*at + 4] == b"avc1" && source[*at + 4..*at + 10] == [0; 6])
        .unwrap();
    source[entry + 30..entry + 32].copy_from_slice(&32_u16.to_be_bytes());
    for matrix in [TURN_90, TURN_180, MIRROR] {
        std::fs::write(dir.join("in.mp4"), turned(&source, matrix, IDENTITY_MATRIX)).unwrap();
        for size in ["64x32", "64x48"] {
            let args = |out| ["-i", "in.mp4", "-t", "0.4", "-s", size, out];
            oracle(dir, &args("theirs.mp4"));
            let done = encode(dir, &args("ours.mp4"));
            let case = format!("{matrix:?}, {size}");
            assert!(
                done.status.success(),
                "{case}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            let (ours, theirs) = (stated(dir, "ours.mp4"), stated(dir, "theirs.mp4"));
            assert_eq!(ours, theirs, "{case}");
        }
    }
    // FFmpeg scales upright frames of another size, CoreAV leaves them whole.
    std::fs::write(dir.join("in.mp4"), &source).unwrap();
    let upright = ["-i", "in.mp4", "-t", "0.4", "-s", "64x32", "upright.mp4"];
    assert!(encode(dir, &upright).status.success());
    let size = stated(dir, "upright.mp4");
    assert!(size.contains("\"height\": 48"), "{size}");
}

#[test]
#[cfg(feature = "native-h264")]
fn encodes_leave_other_angles_of_the_track_to_the_fallback() {
    let scratch = Scratch::new("angles");
    let dir = &scratch.0;
    let source = source(dir);
    for (track, movie) in [
        (TURN_30, IDENTITY_MATRIX),
        (TURN_90, TURN_30),
        (TURN_90, [0; 9]),
    ] {
        std::fs::write(dir.join("in.mp4"), turned(&source, track, movie)).unwrap();
        let done = encode(dir, &["-i", "in.mp4", "-c:v", "libx264", "out.mp4"]);
        assert_eq!(done.status.code(), Some(4), "{track:?}, {movie:?}");
        assert!(!dir.join("out.mp4").exists());
    }
    for (matrix, option) in [(TURN_30, None), (MIRROR, Some("-noautorotate"))] {
        std::fs::write(dir.join("in.mp4"), turned(&source, matrix, IDENTITY_MATRIX)).unwrap();
        oracle(dir, &["-i", "in.mp4", "-c", "copy", "in.mkv"]);
        let mut args: Vec<&str> = option.into_iter().collect();
        args.extend(["-i", "in.mkv", "-c:v", "libx264", "out.mp4"]);
        assert_eq!(encode(dir, &args).status.code(), Some(4), "{args:?}");
        assert!(!dir.join("out.mp4").exists());
    }
    // The roll of an equirectangular projection turns the viewer.
    std::fs::write(
        dir.join("in.mp4"),
        turned(&source, TRANSPOSE, IDENTITY_MATRIX),
    )
    .unwrap();
    oracle(dir, &["-i", "in.mp4", "-c", "copy", "in.mkv"]);
    let mut sphere = std::fs::read(dir.join("in.mkv")).unwrap();
    let yaw = [&[0x76, 0x73, 0x88][..], &180_f64.to_be_bytes()].concat();
    let at = (0..sphere.len() - yaw.len())
        .find(|at| sphere[*at..].starts_with(&yaw))
        .unwrap();
    // ProjectionType 1, then a Void element in the rest of the yaw's place.
    sphere[at..at + yaw.len()].copy_from_slice(&[0x76, 0x71, 0x81, 1, 0xEC, 0x85, 0, 0, 0, 0, 0]);
    std::fs::write(dir.join("sphere.mkv"), sphere).unwrap();
    let done = encode(dir, &["-i", "sphere.mkv", "-c:v", "libx264", "out.mp4"]);
    assert_eq!(done.status.code(), Some(4), "a sphere");
    assert!(!dir.join("out.mp4").exists());
}

#[test]
fn a_copy_through_matroska_and_back_keeps_the_turn() {
    let scratch = Scratch::new("back");
    let dir = &scratch.0;
    let source = source(dir);
    let tone = "sine=duration=3:sample_rate=48000";
    oracle(
        dir,
        &[
            "-f", "lavfi", "-i", tone, "-c:a", "opus", "-strict", "-2", "tone.mp4",
        ],
    );
    let video_matrix = |name: &str| {
        let movie = coreav_isobmff::probe(
            FileSource::open(dir.join(name)).unwrap(),
            &Limits::default(),
            &Allowlist::listing(),
        )
        .unwrap();
        let mut videos = movie.tracks.iter().filter(|t| t.kind == TrackKind::Video);
        (videos.next().unwrap().matrix, movie.tracks.len())
    };
    for matrix in [
        IDENTITY_MATRIX,
        TURN_90,
        TURN_180,
        TURN_270,
        MIRROR,
        FLIP,
        TRANSPOSE,
        ANTITRANSPOSE,
        TURN_30,
        MIRROR_30,
    ] {
        std::fs::write(
            dir.join("video.mp4"),
            turned(&source, IDENTITY_MATRIX, matrix),
        )
        .unwrap();
        let both = [
            "-i",
            "video.mp4",
            "-i",
            "tone.mp4",
            "-c",
            "copy",
            "both.mp4",
        ];
        oracle(dir, &both);
        for (input, tracks) in [("video.mp4", 1), ("both.mp4", 2)] {
            let case = format!("{matrix:?}, {input}");
            oracle(dir, &["-i", input, "-c", "copy", "theirs.mkv"]);
            native(dir, &["-i", input, "-c", "copy", "ours.mkv"]);
            for middle in ["ours.mkv", "theirs.mkv"] {
                oracle(dir, &["-i", middle, "-c", "copy", "theirs.mp4"]);
                native(dir, &["-i", middle, "-c", "copy", "ours.mp4"]);
                let remuxed = Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["remux", "--force", middle, "remuxed.mp4"])
                    .current_dir(dir)
                    .output()
                    .unwrap();
                assert!(remuxed.status.success(), "{case}, {middle}");
                let theirs = video_matrix("theirs.mp4");
                assert_eq!(theirs.1, tracks, "{case}, {middle}");
                for name in ["ours.mp4", "remuxed.mp4"] {
                    let mut ours = video_matrix(name);
                    // A quarter turn moves the picture to the positive quadrant.
                    if [TURN_90, TURN_180, TURN_270].contains(&matrix) {
                        ours.0[6..8].fill(0);
                    }
                    assert_eq!(ours, theirs, "{case}, {middle}, {name}");
                }
                if matrix != TURN_30 && matrix != MIRROR_30 {
                    assert_eq!(theirs.0, matrix, "{case}, {middle}");
                }
                assert_eq!(
                    shown(dir, "ours.mp4"),
                    shown(dir, "theirs.mp4"),
                    "{case}, {middle}"
                );
            }
        }
    }
}

#[test]
fn a_turned_stereo_or_spherical_track_goes_to_matroska_through_the_fallback() {
    let scratch = Scratch::new("layout");
    let dir = &scratch.0;
    let plain = source(dir);
    // The movie box is the file's last, so growing it moves no sample.
    let with_box = |parents: &[&[u8; 4]], kind: &[u8; 4]| {
        let mut out = plain.clone();
        let mut from = 0;
        let mut end = out.len();
        let starts: Vec<usize> = parents
            .iter()
            .map(|parent| {
                let at = (from..end - 4)
                    .find(|i| &out[*i..*i + 4] == *parent)
                    .unwrap()
                    - 4;
                let size = u32::from_be_bytes(out[at..at + 4].try_into().unwrap());
                from = at + 8;
                end = at + size as usize;
                at
            })
            .collect();
        for at in starts {
            let size = u32::from_be_bytes(out[at..at + 4].try_into().unwrap());
            out[at..at + 4].copy_from_slice(&(size + 32).to_be_bytes());
        }
        let mut added = 32u32.to_be_bytes().to_vec();
        added.extend(kind);
        added.resize(32, 0);
        out.splice(end..end, added);
        out
    };
    let entry: &[&[u8; 4]] = &[
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ];
    for (parents, kind, refused) in [
        (entry, b"st3d", true),
        (entry, b"sv3d", true),
        (entry, b"vexu", true),
        (entry, b"hfov", true),
        (&entry[..2], b"uuid", true),
        (entry, b"free", false),
    ] {
        let file = with_box(parents, kind);
        for (track, movie, refused) in [
            (TURN_90, IDENTITY_MATRIX, refused),
            (IDENTITY_MATRIX, IDENTITY_MATRIX, false),
            (IDENTITY_MATRIX, TURN_90, false),
        ] {
            std::fs::write(dir.join("in.mp4"), turned(&file, track, movie)).unwrap();
            let _ = std::fs::remove_file(dir.join("out.mkv"));
            let done = Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["--strict-safe", "ffmpeg", "-i", "in.mp4", "-c", "copy"])
                .arg("out.mkv")
                .current_dir(dir)
                .output()
                .unwrap();
            let case = format!("{}, {track:?}, {movie:?}", kind.escape_ascii());
            let expected = if refused { 4 } else { 0 };
            assert_eq!(done.status.code(), Some(expected), "{case}");
            assert_eq!(dir.join("out.mkv").exists(), !refused, "{case}");
        }
    }
}

#[test]
fn a_concat_turns_every_input_as_the_first() {
    let scratch = Scratch::new("concat");
    let dir = &scratch.0;
    let source = source(dir);
    std::fs::write(dir.join("list.txt"), "file first.mp4\nfile second.mp4\n").unwrap();
    let plain = (IDENTITY_MATRIX, IDENTITY_MATRIX);
    for (first, second) in [
        ((IDENTITY_MATRIX, TURN_90), (IDENTITY_MATRIX, TURN_90)),
        ((IDENTITY_MATRIX, TURN_90), plain),
        (plain, (IDENTITY_MATRIX, TURN_90)),
        ((TURN_90, IDENTITY_MATRIX), plain),
        (plain, (TURN_90, IDENTITY_MATRIX)),
        ((TURN_90, MIRROR), (IDENTITY_MATRIX, TURN_270)),
    ] {
        for (name, (track, movie)) in [("first.mp4", first), ("second.mp4", second)] {
            std::fs::write(dir.join(name), turned(&source, track, movie)).unwrap();
        }
        let args = |out| ["-f", "concat", "-i", "list.txt", "-c", "copy", out];
        oracle(dir, &args("theirs.mp4"));
        native(dir, &args("ours.mp4"));
        assert_eq!(
            matrices(&dir.join("ours.mp4")),
            matrices(&dir.join("theirs.mp4")),
            "{first:?}, {second:?}"
        );
    }
}

#[test]
fn a_movie_matrix_of_zeros_leaves_the_track_as_it_is() {
    let scratch = Scratch::new("zeros");
    let dir = &scratch.0;
    let source = source(dir);
    std::fs::write(dir.join("in.mp4"), turned(&source, TURN_90, [0; 9])).unwrap();
    let probe = [
        "-v",
        "error",
        "-show_entries",
        "stream_side_data",
        "-of",
        "json",
        "in.mp4",
    ];
    let printed = |command: &mut Command| {
        let out = command.args(probe).current_dir(dir).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(
        printed(Command::new(env!("CARGO_BIN_EXE_coreav")).args(["--strict-safe", "ffprobe"])),
        printed(&mut Command::new(test_oracle::require().ffprobe()))
    );
    native(dir, &["-i", "in.mp4", "-c", "copy", "ours.mp4"]);
    assert_eq!(matrices(&dir.join("ours.mp4")), (TURN_90, IDENTITY_MATRIX));
    let refused = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["--strict-safe", "ffmpeg", "-i", "in.mp4", "-c", "copy"])
        .arg("ours.mkv")
        .current_dir(dir)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(4));
    assert!(!dir.join("ours.mkv").exists());
}

#[test]
fn coreavs_own_commands_keep_the_turn_of_the_movie_header() {
    let scratch = Scratch::new("commands");
    let dir = &scratch.0;
    let source = source(dir);
    std::fs::write(dir.join("in.mp4"), turned(&source, MIRROR, TURN_90)).unwrap();
    std::fs::write(
        dir.join("plain.mp4"),
        turned(&source, MIRROR, IDENTITY_MATRIX),
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
    };
    let expected = [0, -ONE, 0, -ONE, 0, 0, 0, 0, W];
    for (args, out) in [
        (&["remux", "in.mp4", "remux.mp4"][..], "remux.mp4"),
        (&["clip", "--start", "1", "in.mp4", "clip.mp4"], "clip.mp4"),
        (&["split", "--at", "1", "in.mp4", "part%d.mp4"], "part1.mp4"),
        (&["join", "-o", "join.mp4", "in.mp4", "in.mp4"], "join.mp4"),
        (&["sanitize", "in.mp4", "sanitize.mp4"], "sanitize.mp4"),
        (&["hls", "package", "in.mp4", "hls"], "hls/video-init.mp4"),
    ] {
        let done = run(args);
        assert!(
            done.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert_eq!(
            matrices(&dir.join(out)),
            (expected, IDENTITY_MATRIX),
            "{args:?}"
        );
    }
    let master = std::fs::read_to_string(dir.join("hls/master.m3u8")).unwrap();
    assert!(master.contains("RESOLUTION=48x64"), "{master}");
    let cleared = run(&["sanitize", "--keep", "language", "in.mp4", "cleared.mp4"]);
    assert!(cleared.status.success());
    assert_eq!(
        matrices(&dir.join("cleared.mp4")),
        (IDENTITY_MATRIX, IDENTITY_MATRIX)
    );
    // Track headers that agree join with the first input's turn.
    let mixed = run(&["join", "-o", "mixed.mp4", "in.mp4", "plain.mp4", "in.mp4"]);
    assert!(mixed.status.success());
    assert_eq!(
        matrices(&dir.join("mixed.mp4")),
        (expected, IDENTITY_MATRIX)
    );
    let summary: serde_json::Value = serde_json::from_slice(&mixed.stdout).unwrap();
    let warnings = summary["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].as_str().unwrap().starts_with("plain.mp4 "));
    // Track headers that differ join only where the products agree.
    let same = turned(&source, expected, IDENTITY_MATRIX);
    std::fs::write(dir.join("same.mp4"), same).unwrap();
    let same = run(&["join", "-o", "same-out.mp4", "in.mp4", "same.mp4"]);
    assert!(same.status.success());
    let summary: serde_json::Value = serde_json::from_slice(&same.stdout).unwrap();
    assert_eq!(summary["warnings"], serde_json::json!([]));
    let other = turned(&source, TURN_90, IDENTITY_MATRIX);
    std::fs::write(dir.join("other.mp4"), other).unwrap();
    let refused = run(&["join", "-o", "refused.mp4", "in.mp4", "other.mp4"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(!dir.join("refused.mp4").exists());
}
