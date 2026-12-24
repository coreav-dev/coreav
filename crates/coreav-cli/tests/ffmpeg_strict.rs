//! `-strict -2` runs natively only where the pinned FFmpeg writes the same
//! file with and without it.
#![cfg(all(feature = "native-h264", any(target_os = "linux", target_os = "macos")))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SENTINEL: &[u8] = b"preserve the complete destination";
const ENCODE: [&str; 8] = [
    "-c:v", "libx264", "-c:a", "aac", "-crf", "23", "-threads", "1",
];

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn oracle(args: &[&str]) {
    let output = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn native(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y"])
        .args(args)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_FALLBACK", "/nonexistent/no-whole-command-fallback")
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn fixture(name: &str) -> (Fixture, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("strict-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let source = dir.join("source.mp4");
    let mut args = vec!["-f", "lavfi"];
    let policy: Vec<&str> = include_str!("../../../scripts/oracle-audio-args.txt")
        .split_whitespace()
        .collect();
    args.extend(&policy);
    args.extend([
        "-i",
        "testsrc2=size=64x48:rate=25:duration=0.4",
        "-f",
        "lavfi",
    ]);
    args.extend(&policy);
    args.extend(["-i", "sine=frequency=701:sample_rate=48000:duration=0.4"]);
    args.extend(["-pix_fmt", "yuv420p", "-threads:v", "1", "-c:v", "libx264"]);
    args.extend(["-c:a", "aac", text(&source)]);
    oracle(&args);
    (Fixture(dir), source)
}

/// Whether the pinned FFmpeg writes other bytes when `options` end with
/// `-strict -2`.
fn oracle_differs(dir: &Path, source: &Path, options: &[&str], extension: &str) -> bool {
    let policy: Vec<&str> = include_str!("../../../scripts/oracle-audio-args.txt")
        .split_whitespace()
        .collect();
    let written = ["plain", "strict"].map(|name| {
        let output = dir.join(format!("oracle-{name}.{extension}"));
        let mut args = policy.clone();
        args.extend(["-i", text(source)]);
        args.extend(options);
        if name == "strict" {
            args.extend(["-strict", "-2"]);
        }
        args.extend(["-fflags", "+bitexact", text(&output)]);
        oracle(&args);
        std::fs::read(output).unwrap()
    });
    written[0] != written[1]
}

fn encodes(source: &Path, options: &[&str], output: &Path) -> Vec<u8> {
    let mut args = vec!["-i", text(source)];
    args.extend(options);
    args.push(text(output));
    let result = native(&args);
    assert!(result.status.success(), "{options:?}: {result:?}");
    std::fs::read(output).unwrap()
}

fn refuses(args: &[&str], output: &Path) {
    std::fs::write(output, SENTINEL).unwrap();
    let mut args = args.to_vec();
    args.push(text(output));
    let result = native(&args);
    assert_eq!(result.status.code(), Some(4), "{args:?}: {result:?}");
    assert_eq!(std::fs::read(output).unwrap(), SENTINEL, "{args:?}");
}

/// Adds `extra` at the end of the first `path` box, growing its parents.
/// The movie box must come last, so that no chunk offset moves.
fn insert(file: &mut Vec<u8>, path: &[&[u8; 4]], extra: &[u8]) {
    let mut at = 0;
    let mut end = file.len();
    for kind in path {
        loop {
            assert!(at < end, "no {kind:?} box");
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
            if &file[at + 4..at + 8] == *kind {
                let grown = u32::try_from(size + extra.len()).unwrap();
                file[at..at + 4].copy_from_slice(&grown.to_be_bytes());
                end = at + size;
                at += match *kind {
                    b"stsd" => 16,
                    b"avc1" => 86,
                    _ => 8,
                };
                break;
            }
            at += size;
        }
    }
    file.splice(end..end, extra.iter().copied());
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).unwrap();
    [&size.to_be_bytes()[..], kind, body].concat()
}

#[test]
fn strict_experimental_leaves_encodes_unchanged() {
    let (dir, source) = fixture("same");
    for (options, extension) in [
        (&ENCODE[..], "mp4"),
        (&ENCODE[..], "mkv"),
        (&["-an", "-c:v", "libx264", "-threads", "1"][..], "mp4"),
        (&["-vn", "-c:a", "aac"][..], "m4a"),
        (&["-vn", "-c:a", "libmp3lame"][..], "mp3"),
        (&["-vn", "-c:a", "libopus"][..], "mp4"),
    ] {
        assert!(!oracle_differs(&dir.0, &source, options, extension));
        if options.contains(&"libopus") && !cfg!(feature = "libopus") {
            continue;
        }
        let output = dir.0.join(format!("native.{extension}"));
        let plain = encodes(&source, options, &output);
        for value in ["-2", "experimental"] {
            let strict = [options, &["-strict", value][..]].concat();
            assert_eq!(plain, encodes(&source, &strict, &output), "{strict:?}");
            let first = [&["-strict", value][..], options].concat();
            assert_eq!(plain, encodes(&source, &first, &output), "{first:?}");
        }
    }
}

#[test]
fn strict_experimental_refuses_stereo_and_spherical_video() {
    let (dir, source) = fixture("layouts");
    let packed = dir.0.join("packed.mp4");
    oracle(&[
        "-i",
        text(&source),
        "-c:v",
        "libx264",
        "-x264-params",
        "frame-packing=3",
        "-c:a",
        "copy",
        text(&packed),
    ]);
    let stereo = dir.0.join("stereo.mkv");
    oracle(&[
        "-i",
        text(&source),
        "-c",
        "copy",
        "-metadata:s:v:0",
        "stereo_mode=left_right",
        text(&stereo),
    ]);
    let bytes = std::fs::read(&source).unwrap();
    let entry: [&[u8; 4]; 7] = [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ];
    let boxed = dir.0.join("boxed.mp4");
    let mut file = bytes.clone();
    insert(&mut file, &entry, &full(b"st3d", &[0, 0, 0, 0, 2]));
    std::fs::write(&boxed, file).unwrap();
    let spherical = dir.0.join("spherical.mp4");
    let mut layout = vec![
        0xff, 0xcc, 0x82, 0x63, 0xf8, 0x55, 0x4a, 0x93, 0x88, 0x14, 0x58, 0x7a, 0x02, 0x52, 0x1f,
        0xdd,
    ];
    layout.extend_from_slice(
        b"<?xml version=\"1.0\"?><rdf:SphericalVideo \
          xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
          xmlns:GSpherical=\"http://ns.google.com/videos/1.0/spherical/\">\
          <GSpherical:Spherical>true</GSpherical:Spherical>\
          <GSpherical:Stitched>true</GSpherical:Stitched>\
          <GSpherical:StitchingSoftware>test</GSpherical:StitchingSoftware>\
          <GSpherical:ProjectionType>equirectangular</GSpherical:ProjectionType>\
          </rdf:SphericalVideo>",
    );
    let mut file = bytes;
    insert(&mut file, &[b"moov", b"trak"], &full(b"uuid", &layout));
    std::fs::write(&spherical, file).unwrap();

    let mut layouts = vec![packed, stereo, boxed, spherical];
    let silent = dir.0.join("silent.mp4");
    oracle(&["-i", text(&source), "-an", "-c", "copy", text(&silent)]);
    let silent = std::fs::read(silent).unwrap();
    let view = full(b"st3d", &[0, 0, 0, 0, 2]);
    let sphere = [
        full(b"svhd", b"\0\0\0\0test\0"),
        full(
            b"proj",
            &[full(b"prhd", &[0; 16]), full(b"equi", &[0; 20])].concat(),
        ),
    ]
    .concat();
    let eyes = full(b"eyes", &full(b"stri", &[0, 0, 0, 0, 3]));
    for (name, extra) in [
        ("st3d", view),
        ("sv3d", full(b"sv3d", &sphere)),
        ("uuid", full(b"uuid", &layout)),
        ("vexu", full(b"vexu", &eyes)),
        ("hfov", full(b"hfov", &63_500u32.to_be_bytes())),
    ] {
        for parent in [&[][..], &[b"moov"], &[b"moov", b"udta"]] {
            let mut file = silent.clone();
            if parent.is_empty() {
                file.extend(&extra);
            } else {
                insert(&mut file, parent, &extra);
            }
            let path = dir.0.join(format!("{name}-{}.mp4", parent.len()));
            std::fs::write(&path, file).unwrap();
            layouts.push(path);
        }
    }

    let output = dir.0.join("output.mp4");
    for layout in &layouts {
        assert!(oracle_differs(&dir.0, layout, &ENCODE, "mp4"), "{layout:?}");
        encodes(layout, &ENCODE, &output);
        let strict = [&["-i", text(layout)], &ENCODE[..], &["-strict", "-2"]].concat();
        refuses(&strict, &output);
    }
}

#[test]
fn strict_experimental_beside_copied_video() {
    let (dir, source) = fixture("copied");
    let copy = ["-c:v", "copy", "-c:a", "aac"];
    let strict = ["-c:v", "copy", "-c:a", "aac", "-strict", "-2"];
    let packed = dir.0.join("packed.mp4");
    let packing = ["-x264-params", "frame-packing=3", "-c:a", "copy"];
    oracle(
        &[
            &["-i", text(&source), "-c:v", "libx264"],
            &packing[..],
            &[text(&packed)],
        ]
        .concat(),
    );
    let output = dir.0.join("output.mp4");
    for input in [&source, &packed] {
        assert!(!oracle_differs(&dir.0, input, &copy, "mp4"));
        let plain = encodes(input, &copy, &output);
        assert_eq!(plain, encodes(input, &strict, &output));
        let second = [&["-i", text(&source)], &copy[..]].concat();
        let plain = encodes(input, &second, &output);
        let second = [&["-i", text(&source)], &strict[..]].concat();
        assert_eq!(plain, encodes(input, &second, &output));
    }

    let bytes = std::fs::read(&source).unwrap();
    let entry: [&[u8; 4]; 7] = [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ];
    let mut dolby = vec![1, 0, 0x12, 0x15, 0x20];
    dolby.resize(24, 0);
    let eyes = full(b"eyes", &full(b"stri", &[0, 0, 0, 0, 3]));
    for (kind, body) in [
        (b"st3d", vec![0, 0, 0, 0, 2]),
        (b"vexu", eyes),
        (b"hfov", 63_500u32.to_be_bytes().to_vec()),
        (b"dvcC", dolby.clone()),
        (b"dvvC", dolby.clone()),
        (b"dvwC", dolby.clone()),
        (b"hvcE", dolby),
    ] {
        for parent in [&entry[..], &entry[..2]] {
            let mut file = bytes.clone();
            insert(&mut file, parent, &full(kind, &body));
            let boxed = dir.0.join("boxed.mp4");
            std::fs::write(&boxed, file).unwrap();
            assert!(
                oracle_differs(&dir.0, &boxed, &copy, "mp4"),
                "{kind:?} {parent:?}"
            );
            encodes(&boxed, &copy, &output);
            refuses(&[&["-i", text(&boxed)], &strict[..]].concat(), &output);
            // The second input's video is the one copied.
            let maps = ["-map", "1:v", "-map", "0:a"];
            let inputs = ["-i", text(&source), "-i", text(&boxed)];
            refuses(&[&inputs[..], &maps, &strict].concat(), &output);
        }
    }

    // Refused by name: a compressed movie box would hide the others, and the
    // enhancement layer's configuration belongs to Dolby Vision.
    for kind in [b"cmov", b"avcE"] {
        let mut file = bytes.clone();
        insert(&mut file, &entry[..2], &full(kind, &[0; 24]));
        let boxed = dir.0.join("boxed.mp4");
        std::fs::write(&boxed, file).unwrap();
        encodes(&boxed, &copy, &output);
        refuses(&[&["-i", text(&boxed)], &strict[..]].concat(), &output);
    }

    let hevc = dir.0.join("hevc.mp4");
    let quiet = [
        "-c:v",
        "libx265",
        "-x265-params",
        "log-level=0",
        "-c:a",
        "copy",
    ];
    oracle(&[&["-i", text(&source)], &quiet[..], &[text(&hevc)]].concat());
    encodes(&hevc, &copy, &output);
    refuses(&[&["-i", text(&hevc)], &strict[..]].concat(), &output);
}

#[test]
fn strict_refusals_preserve_destinations() {
    let (dir, source) = fixture("refusals");
    let input = text(&source);
    let mut file = std::fs::read(&source).unwrap();
    let aperture: Vec<u8> = [48u32, 1, 32, 1, 0, 1, 0, 1]
        .iter()
        .flat_map(|word| word.to_be_bytes())
        .collect();
    let entry: [&[u8; 4]; 7] = [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ];
    insert(&mut file, &entry, &full(b"clap", &aperture));
    let clean = dir.0.join("aperture.mp4");
    std::fs::write(&clean, file).unwrap();
    refuses(
        &[&["-i", text(&clean)], &ENCODE[..], &["-strict", "-2"]].concat(),
        &dir.0.join("output.mp4"),
    );
    let raw = dir.0.join("source.raw");
    std::fs::write(&raw, [0; 960]).unwrap();
    let raw = ["-f", "s16le", "-ar", "48000", "-ac", "1", "-i", text(&raw)];
    let wave = dir.0.join("output.wav");
    let plain = native(&[&raw[..], &[text(&wave)]].concat());
    assert!(plain.status.success(), "{plain:?}");
    refuses(&[&raw[..], &["-strict", "-2"]].concat(), &wave);
    for (options, extension) in [
        (&["-c", "copy"][..], "mp4"),
        (&["-c:v", "libx264", "-c:a", "copy"][..], "mp4"),
        (&["-vn", "-c:a", "pcm_s16le"][..], "wav"),
        (&["-vn", "-c:a", "flac"][..], "flac"),
    ] {
        let output = dir.0.join(format!("output.{extension}"));
        refuses(
            &[&["-i", input], options, &["-strict", "-2"][..]].concat(),
            &output,
        );
    }
    let output = dir.0.join("output.mp4");
    for value in ["-1", "0", "1", "2", "very", "unofficial", "-3", "nonsense"] {
        refuses(
            &[&["-i", input], &ENCODE[..], &["-strict", value]].concat(),
            &output,
        );
    }
    refuses(
        &[&["-strict", "-2", "-i", input], &ENCODE[..]].concat(),
        &output,
    );
}
