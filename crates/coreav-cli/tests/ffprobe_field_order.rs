//! H.264 field order and cover picture fields agree with the pinned FFmpeg.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("field-order-{name}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn make(&self, name: &str, options: &[&str]) -> PathBuf {
        let path = self.0.join(name);
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(options)
            .arg(&path)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        path
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn native(path: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffprobe")
        .args(options)
        .arg(path)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap()
}

fn reference(path: &Path, options: &[&str]) -> Output {
    Command::new(test_oracle::require().ffprobe())
        .arg("-hide_banner")
        .args(options)
        .arg(path)
        .output()
        .unwrap()
}

/// Requires the native streams to be the reference's, and returns them.
fn same_streams(path: &Path) -> serde_json::Value {
    let options = ["-v", "error", "-of", "json", "-show_streams"];
    let (native, reference) = (native(path, &options), reference(path, &options));
    assert!(
        native.status.success() && reference.status.success(),
        "{path:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        String::from_utf8_lossy(&reference.stdout),
        "{path:?}"
    );
    serde_json::from_slice(&native.stdout).unwrap()
}

fn same_order(path: &Path, expected: &str) {
    let streams = same_streams(path);
    assert_eq!(streams["streams"][0]["field_order"], expected, "{path:?}");
}

const SOURCE: [&str; 4] = ["-f", "lavfi", "-i", "testsrc2=s=128x96:r=25:d=0.4"];

fn encode(fixtures: &Fixtures, name: &str, params: &str, more: &[&str]) -> PathBuf {
    let mut options = SOURCE.to_vec();
    options.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-threads:v", "1"]);
    options.extend(["-x264-params", params]);
    options.extend(more);
    fixtures.make(name, &options)
}

/// Adds a `fiel` box to the only sample entry of a file that ends in `moov`.
fn with_fiel(bytes: &[u8], fiel: [u8; 2]) -> Vec<u8> {
    let find = |kind: &[u8], from: usize| {
        from + bytes[from..].windows(4).position(|w| w == kind).unwrap() - 4
    };
    let moov = find(b"moov", 0);
    assert!(find(b"mdat", 0) < moov);
    let mut out = bytes.to_vec();
    for kind in [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ] {
        let at = find(kind, moov);
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) + 10;
        out[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    let at = find(b"avcC", moov);
    let mut entry = vec![0, 0, 0, 10];
    entry.extend_from_slice(b"fiel");
    entry.extend_from_slice(&fiel);
    out.splice(at..at, entry);
    out
}

#[test]
fn h264_pictures_state_their_field_order_as_the_pinned_ffmpeg_reads_it() {
    let fixtures = Fixtures::new("pictures");
    for (name, params, expected) in [
        ("top", "tff=1", "tt"),
        ("bottom", "bff=1", "bb"),
        ("frames", "fake-interlaced=1", "progressive"),
        ("top-stated", "tff=1:pic-struct=1", "tt"),
        ("bottom-stated", "bff=1:pic-struct=1", "bb"),
        (
            "frames-stated",
            "fake-interlaced=1:pic-struct=1",
            "progressive",
        ),
        ("progressive", "bframes=0", "progressive"),
    ] {
        let mp4 = encode(&fixtures, &format!("{name}.mp4"), params, &[]);
        same_order(&mp4, expected);
        let options = ["-i", mp4.to_str().unwrap()];
        let summary = native(&mp4, &["-i"]);
        assert!(summary.status.success(), "{name}");
        assert_eq!(
            String::from_utf8_lossy(&summary.stderr),
            String::from_utf8_lossy(&reference(&mp4, &["-i"]).stderr),
        );
        let copy = |suffix: &str, more: &[&str]| {
            let options: Vec<&str> = options
                .iter()
                .chain(&["-c", "copy"])
                .chain(more)
                .copied()
                .collect();
            fixtures.make(&format!("{name}{suffix}"), &options)
        };
        same_order(
            &copy("-fragments.mp4", &["-movflags", "frag_keyframe+empty_moov"]),
            expected,
        );
        same_order(&copy(".mov", &[]), expected);
        let mkv = copy(".mkv", &[]);
        same_order(&mkv, expected);
        // `FlagInterlaced` becomes a Void element.
        let mut bytes = std::fs::read(&mkv).unwrap();
        let flag = bytes.windows(2).position(|w| w == [0x9A, 0x81]).unwrap();
        bytes[flag] = 0xEC;
        same_order(
            &fixtures.write(&format!("{name}-unstated.mkv"), &bytes),
            expected,
        );
    }
}

#[test]
fn the_first_picture_and_the_container_decide_the_field_order() {
    let fixtures = Fixtures::new("decide");
    for (name, params) in [("top", "tff=1:bframes=0"), ("bottom", "bff=1:bframes=0")] {
        encode(&fixtures, &format!("{name}.mp4"), params, &[]);
        encode(
            &fixtures,
            &format!("one-{name}.mp4"),
            params,
            &["-frames:v", "1"],
        );
    }
    for (first, rest, expected) in [("one-top", "bottom", "tt"), ("one-bottom", "top", "bb")] {
        let list = format!("file '{first}.mp4'\nfile '{rest}.mp4'\n");
        fixtures.write("list.txt", list.as_bytes());
        let joined = fixtures.make(
            &format!("{first}-{rest}.mp4"),
            &["-f", "concat", "-i", "list.txt", "-c", "copy"],
        );
        same_order(&joined, expected);
    }
    let top = std::fs::read(fixtures.0.join("top.mp4")).unwrap();
    for (n, (fiel, expected)) in [
        ([1, 0], "progressive"),
        ([2, 6], "bb"),
        ([2, 9], "tb"),
        ([0, 0], "tt"),
    ]
    .into_iter()
    .enumerate()
    {
        same_order(
            &fixtures.write(&format!("fiel-{n}.mp4"), &with_fiel(&top, fiel)),
            expected,
        );
    }
}

#[test]
fn cover_pictures_list_the_fields_the_pinned_ffmpeg_lists() {
    let fixtures = Fixtures::new("covers");
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=25",
        "-frames:v",
        "1",
    ];
    let sound = ["-f", "lavfi", "-i", "sine=d=0.4"];
    for (image, media_type) in [("cover.png", "image/png"), ("cover.jpg", "image/jpeg")] {
        fixtures.make(image, &picture);
        let mut boxed = sound.to_vec();
        boxed.extend(["-i", image, "-map", "0", "-map", "1", "-c:a", "aac"]);
        boxed.extend(["-c:v", "copy", "-disposition:v", "attached_pic"]);
        let tag = format!("mimetype={media_type}");
        let mut attached = sound.to_vec();
        attached.extend(["-c:a", "aac", "-attach", image, "-metadata:s:t", &tag]);
        for path in [
            fixtures.make(&format!("{image}.m4a"), &boxed),
            fixtures.make(&format!("{image}.mkv"), &attached),
        ] {
            let streams = same_streams(&path);
            assert_eq!(streams["streams"][1]["codec_type"], "video", "{path:?}");
        }
    }
}
