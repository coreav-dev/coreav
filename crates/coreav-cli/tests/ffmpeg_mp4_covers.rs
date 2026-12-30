//! Cover pictures in MP4 and M4A output, against the pinned FFmpeg.
#![cfg(all(feature = "native-h264", feature = "aac"))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/covers.rs"]
mod covers;

use covers::{compressed, covered, png, run, streams_and_data};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ffmpeg-mp4-covers-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A PNG of 66x50 pixels, and others of these sizes in bytes.
fn pictures(ffmpeg: &Path, dir: &Path, sizes: &[usize]) -> (PathBuf, Vec<PathBuf>) {
    let small = dir.join("small.png");
    run(Command::new(ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
        .args(["-frames:v", "1", "-y"])
        .arg(&small));
    let bytes = std::fs::read(&small).unwrap();
    let large = sizes.iter().map(|size| {
        let path = dir.join(format!("{size}.png"));
        std::fs::write(&path, png(&bytes, *size)).unwrap();
        path
    });
    let large = large.collect();
    (small, large)
}

/// `covered` with a title and an artist, and any video first.
fn tagged(ffmpeg: &Path, path: &Path, covers: &[&Path]) {
    let bare = path.with_file_name(format!(
        "bare-{}",
        path.file_name().unwrap().to_string_lossy()
    ));
    covered(ffmpeg, &bare, covers);
    let mut command = Command::new(ffmpeg);
    command.args(["-v", "error", "-i"]).arg(&bare);
    let video = path.extension().is_some_and(|name| name == "mp4");
    if video {
        command.args(["-map", "0:v:0"]);
    }
    command.args(["-map", "0:a"]);
    for index in 0..covers.len() {
        command.args(["-map", &format!("0:v:{}", index + usize::from(video))]);
    }
    run(command
        .args(["-c", "copy", "-metadata", "title=Song"])
        .args(["-metadata", "artist=Me", "-y"])
        .arg(path));
}

/// The hashes of the cover pictures of a file.
fn attached(ffprobe: &Path, path: &Path) -> Vec<Value> {
    let (streams, packets) = streams_and_data(ffprobe, path);
    let attached = |packet: &&Value| {
        let index = usize::try_from(packet["stream_index"].as_u64().unwrap()).unwrap();
        streams[index]["disposition"]["attached_pic"] == 1
    };
    let covers = packets.iter().filter(attached);
    covers.map(|packet| packet["data_hash"].clone()).collect()
}

/// Runs the command natively. Returns what it prints.
fn native(ffmpeg: &Path, input: &Path, args: &[&str], output: &Path) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i"])
        .arg(input)
        .args(args)
        .arg(output)
        .env("COREAV_FFMPEG", ffmpeg)
        .env("COREAV_FALLBACK", "off")
        .output()
        .unwrap();
    let printed = String::from_utf8(result.stderr).unwrap();
    assert!(result.status.success(), "{input:?} {args:?}: {printed}");
    printed
}

fn tags(ffprobe: &Path, path: &Path) -> Value {
    let shown = run(Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", "format_tags=title,artist"])
        .args(["-of", "json"])
        .arg(path));
    serde_json::from_slice::<Value>(&shown).unwrap()["format"]["tags"].take()
}

fn warning(stream: &str, bytes: usize, why: &str) -> String {
    format!(
        "coreav ffmpeg: warning: the cover picture in stream #{stream} (png, 66x50, {bytes} \
         bytes) is not in the output: {why}\n"
    )
}

#[test]
fn copies_and_encodes_keep_the_covers_that_they_select() {
    let oracle = test_oracle::require();
    let (ffmpeg, ffprobe) = (oracle.ffmpeg(), oracle.ffprobe());
    let dir = scratch("kept");
    let (small, large) = pictures(ffmpeg, &dir, &[1_100_000, 2_000_000]);
    let [one, two] = [&*large[0], &*large[1]];
    let encode = [
        "-map", "0", "-c:v:0", "libx264", "-c:v:1", "copy", "-c:a", "copy",
    ];
    let aac = ["-map", "0", "-c:v", "copy", "-c:a", "aac"];
    let bytes = |path: &Path| streams_and_data(ffprobe, path).1;
    for (name, covers) in [
        ("small.m4a", &[&*small][..]),
        ("large.m4a", &[one]),
        ("three.m4a", &[one, &small, two]),
        ("large.mp4", &[one]),
        ("two.mp4", &[two, &small]),
    ] {
        let input = dir.join(name);
        tagged(ffmpeg, &input, covers);
        let video = name.ends_with("mp4");
        for (args, output, compared) in [
            (&["-c", "copy"][..], "out.m4a", !video),
            (&["-map", "0", "-c", "copy"], "out.m4a", !video),
            (&["-map", "0:a", "-c", "copy"], "out.m4a", true),
            (
                &["-map", "0:a", "-map", "0:v:1", "-c", "copy"],
                "out.m4a",
                name == "three.m4a",
            ),
            (&["-c", "copy"], "out.mp4", video),
            (&["-map", "0", "-c", "copy"], "out.mp4", true),
            (&["-map", "0:a", "-c", "copy"], "out.mp4", true),
            (&encode, "out.mp4", name == "large.mp4"),
            (&aac, "out.mp4", name == "large.mp4"),
        ] {
            if !compared {
                continue;
            }
            let (actual, expected) = (dir.join(output), dir.join(format!("expected-{output}")));
            let printed = native(ffmpeg, &input, args, &actual);
            assert_eq!(printed, "", "{name} {args:?}");
            run(Command::new(ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(&input)
                .args(args)
                .arg(&expected));
            assert_eq!(
                attached(ffprobe, &actual),
                attached(ffprobe, &expected),
                "{name} {args:?}"
            );
            assert_eq!(
                tags(ffprobe, &actual),
                tags(ffprobe, &expected),
                "{name} {args:?}"
            );
            if args.contains(&"-c") {
                assert_eq!(bytes(&actual), bytes(&expected), "{name} {args:?}");
            }
        }
    }
}

#[test]
fn covers_past_the_limit_are_named_and_the_tags_stay() {
    let oracle = test_oracle::require();
    let (ffmpeg, ffprobe) = (oracle.ffmpeg(), oracle.ffprobe());
    let dir = scratch("limit");
    let most = 16 << 20;
    let (small, large) = pictures(ffmpeg, &dir, &[most, most + 1]);
    let bytes = usize::try_from(std::fs::metadata(&small).unwrap().len()).unwrap();
    let why = "the output holds up to 16 MiB of pictures";
    for name in ["in.m4a", "in.mp4"] {
        let input = dir.join(name);
        tagged(ffmpeg, &input, &[&large[1], &large[0], &small]);
        let first = if name == "in.mp4" { 2 } else { 1 };
        let at = |place: usize| format!("0:{}", first + place);
        let both = warning(&at(0), most + 1, why) + &warning(&at(2), bytes, why);
        for output in ["out.m4a", "out.mp4"] {
            if output == "out.m4a" && name == "in.mp4" {
                continue;
            }
            let output = dir.join(output);
            let printed = native(ffmpeg, &input, &["-map", "0", "-c", "copy"], &output);
            assert_eq!(printed, both, "{name} {output:?}");
            let (streams, _) = streams_and_data(ffprobe, &output);
            assert_eq!(streams.as_array().unwrap().len(), first + 1);
            let kept = std::fs::read(&output).unwrap();
            let picture = std::fs::read(&large[0]).unwrap();
            let start = kept.windows(4).position(|w| w == b"\x89PNG").unwrap();
            assert!(kept[start..].starts_with(&picture));
            let tags = tags(ffprobe, &output);
            assert_eq!(
                (&tags["title"], &tags["artist"]),
                (&"Song".into(), &"Me".into())
            );
            let quiet = ["-v", "error", "-map", "0", "-c", "copy"];
            assert_eq!(native(ffmpeg, &input, &quiet, &output), "");
        }
    }
}

/// A map of a large cover alone is one that the source has.
#[test]
fn a_large_cover_that_only_a_map_names_is_left_to_ffmpeg() {
    let oracle = test_oracle::require();
    let ffmpeg = oracle.ffmpeg();
    let dir = scratch("mapped");
    let (_, large) = pictures(ffmpeg, &dir, &[1_100_000]);
    let input = dir.join("in.m4a");
    covered(ffmpeg, &input, &[&large[0]]);
    let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i"])
        .arg(&input)
        .arg("-i")
        .arg(&input)
        .args(["-map", "0", "-map", "1:v", "-c", "copy"])
        .arg(dir.join("out.mp4"))
        .env("COREAV_FFMPEG", ffmpeg)
        .env("COREAV_FALLBACK", "off")
        .output()
        .unwrap();
    let printed = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.code(), Some(4), "{printed}");
}

/// An M4A copy that would lose tags is FFmpeg's, as when it had no covers.
#[test]
fn an_m4a_copy_with_a_small_cover_keeps_every_tag_or_is_left_to_ffmpeg() {
    let oracle = test_oracle::require();
    let (ffmpeg, ffprobe) = (oracle.ffmpeg(), oracle.ffprobe());
    let dir = scratch("tags");
    let (small, _) = pictures(ffmpeg, &dir, &[]);
    let input = dir.join("in.m4a");
    tagged(ffmpeg, &input, &[&small]);
    let file = std::fs::read(&input).unwrap();
    let at = |kind: &[u8]| file.windows(4).rposition(|w| w == kind).unwrap() - 4;
    let (moov, udta) = (at(b"moov"), at(b"udta"));
    // The file with more boxes before its metadata box.
    let with = |file: &[u8], more: &[u8]| {
        let mut file = file.to_vec();
        let size = u32::from_be_bytes(file[moov..moov + 4].try_into().unwrap());
        let size = size + u32::try_from(more.len()).unwrap();
        file[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
        file.splice(udta..udta, more.iter().copied());
        file
    };
    let empty = |count: usize| b"\0\0\0\x08udta".repeat(count);
    let output = dir.join("out.m4a");
    let copy = ["-map", "0", "-c", "copy"];
    for count in [0, 4, 8] {
        std::fs::write(&input, with(&file, &empty(count))).unwrap();
        assert_eq!(native(ffmpeg, &input, &copy, &output), "");
        assert_eq!(tags(ffprobe, &output), tags(ffprobe, &input));
        assert_eq!(attached(ffprobe, &output), attached(ffprobe, &input));
    }
    // `ffprobe` does not list a cover typed BMP, or one without a header.
    let mut bmp = file.clone();
    bmp[at(b"covr") + 8 + 11] = 27;
    let mut bare = file.clone();
    bare[at(b"covr") + 24..][..4].fill(1);
    for unlisted in [&bmp, &bare] {
        std::fs::write(&input, with(unlisted, &empty(100))).unwrap();
        for args in [&copy[..], &["-map", "0:a", "-map", "0:v:0", "-c", "copy"]] {
            let named = native(ffmpeg, &input, args, &output);
            assert_eq!(named.lines().count(), 1, "{named}");
        }
        let sound = ["-map", "0:a", "-c", "copy"];
        assert_eq!(native(ffmpeg, &input, &sound, &dir.join("sound.mp4")), "");
    }
    // An item one byte longer than it is.
    let mut long = file[udta..].to_vec();
    let artist = long.windows(4).position(|w| w == b"\xa9ART").unwrap();
    long[artist - 1] += 1;
    let bmp_first = [&bmp[udta..], &empty(100)].concat();
    // Of the covers that `ffprobe` lists, neither command selects one.
    let second = ["-map", "0", "-map", "-0:v:0", "-c", "copy"];
    for (more, args) in [
        (&bmp_first, &second[..]),
        (&empty(100), &["-map", "0:a", "-c", "copy"]),
    ] {
        std::fs::write(&input, with(&file, more)).unwrap();
        native(ffmpeg, &input, args, &output);
    }
    for file in [
        with(&file, &empty(100)),
        with(&file, &long),
        with(&file, &bmp_first),
        compressed(&file),
    ] {
        std::fs::write(&input, file).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-y", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&output)
            .env("COREAV_FFMPEG", ffmpeg)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(4), "{result:?}");
    }
}

/// Of the covers that FFmpeg writes, each kind of job writes or names every one,
/// and no other, with one input and with two.
#[test]
fn every_selected_cover_is_kept_or_named() {
    let oracle = test_oracle::require();
    let (ffmpeg, ffprobe) = (oracle.ffmpeg(), oracle.ffprobe());
    let dir = scratch("selected");
    let (_, large) = pictures(ffmpeg, &dir, &[1_100_000, 2_000_000]);
    let [one, two, video, bare, plain] =
        ["one.m4a", "two.m4a", "video.mp4", "bare.m4a", "plain.mp4"].map(|name| dir.join(name));
    covered(ffmpeg, &one, &[&large[0]]);
    covered(ffmpeg, &two, &[&large[0], &large[1]]);
    tagged(ffmpeg, &video, &[&large[0]]);
    covered(ffmpeg, &bare, &[]);
    covered(ffmpeg, &plain, &[]);
    let copy = ["-map", "0", "-c", "copy"];
    let automatic = ["-c", "copy"];
    let sound = ["-map", "0", "-c:v", "copy", "-c:a", "aac"];
    let picture = [
        "-map", "0", "-c:v:0", "libx264", "-c:v:1", "copy", "-c:a", "copy",
    ];
    let both = ["-map", "0", "-map", "1", "-c", "copy"];
    let others = ["-map", "0:a", "-map", "1", "-c", "copy"];
    let audio = ["-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "aac"];
    let cut = ["-map", "0", "-c", "copy", "-t", "0.5"];
    for (inputs, args, kept, named) in [
        (&[&two][..], &copy[..], 2, 0),
        (&[&two, &bare], &copy, 2, 0),
        (&[&two], &automatic, 1, 0),
        (&[&two, &one], &automatic, 1, 0),
        (&[&two, &bare], &automatic, 1, 0),
        (&[&bare, &two], &automatic, 0, 1),
        (&[&two, &plain], &automatic, 0, 0),
        (&[&plain, &two], &automatic, 0, 0),
        (&[&two, &one], &both, 2, 1),
        (&[&video, &one], &both, 1, 1),
        (&[&video], &copy, 1, 0),
        (&[&video, &one], &copy, 1, 0),
        (&[&two, &one], &others, 0, 1),
        (&[&two], &sound, 0, 2),
        (&[&two, &bare], &sound, 0, 2),
        (&[&two, &one], &sound, 0, 2),
        (&[&video], &sound, 1, 0),
        (&[&video, &one], &sound, 1, 0),
        (&[&video], &picture, 1, 0),
        (&[&video, &one], &picture, 1, 0),
        (&[&video, &one], &audio, 1, 0),
        (&[&two], &cut, 0, 2),
    ] {
        let (actual, expected) = (dir.join("out.mp4"), dir.join("expected.mp4"));
        let second: Vec<&str> = inputs[1..]
            .iter()
            .flat_map(|input| ["-i", input.to_str().unwrap()])
            .chain(args.iter().copied())
            .collect();
        let printed = native(ffmpeg, inputs[0], &second, &actual);
        run(Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(inputs[0])
            .args(&second)
            .arg(&expected));
        let (actual, expected) = (attached(ffprobe, &actual), attached(ffprobe, &expected));
        assert_eq!(actual, expected[..kept], "{inputs:?} {args:?}");
        assert_eq!(expected.len(), kept + named, "{inputs:?} {args:?}");
        assert_eq!(
            printed.lines().count(),
            named,
            "{inputs:?} {args:?}: {printed}"
        );
        assert_eq!(
            printed.matches("warning: the cover picture").count(),
            named,
            "{inputs:?} {args:?}: {printed}"
        );
    }
}

#[test]
fn a_command_that_keeps_no_cover_names_it() {
    let oracle = test_oracle::require();
    let ffmpeg = oracle.ffmpeg();
    let dir = scratch("named");
    let (_, large) = pictures(ffmpeg, &dir, &[1_100_000]);
    let [sound, video, plain] = ["in.m4a", "in.mp4", "plain.mp4"].map(|name| dir.join(name));
    covered(ffmpeg, &sound, &[&large[0]]);
    covered(ffmpeg, &video, &[&large[0]]);
    covered(ffmpeg, &plain, &[]);
    let second = sound.to_str().unwrap();
    let cut = "a cut copy keeps none";
    for (input, args, output, named) in [
        (
            &sound,
            &["-c", "copy", "-t", "0.5"][..],
            "out.mp4",
            Some(("0:1", cut)),
        ),
        (
            &sound,
            &["-map", "0:a", "-c", "copy", "-t", "0.5"],
            "out.mp4",
            None,
        ),
        (&video, &["-c", "copy", "-t", "0.5"], "out.mp4", None),
        (
            &sound,
            &["-c", "copy", "-map_metadata", "-1"],
            "out.m4a",
            Some(("0:1", "the copy leaves the source's metadata out")),
        ),
        (
            &sound,
            &["-map", "0", "-c:v", "copy", "-c:a", "aac"],
            "out.m4a",
            Some(("0:1", "an audio encode keeps none")),
        ),
        (
            &sound,
            &["-map", "0", "-c:v", "copy", "-c:a", "aac"],
            "out.mp4",
            Some(("0:1", "an audio encode keeps none")),
        ),
        (&sound, &["-map", "0:a", "-c:a", "aac"], "out.m4a", None),
        (
            &sound,
            &["-c:a", "copy"],
            "out.m4a",
            Some(("0:1", "only a copy of every stream keeps it")),
        ),
        (&sound, &["-c:a", "copy"], "out.mp4", None),
        (
            &sound,
            &["-i", second, "-vn", "-c", "copy"],
            "out.mp4",
            None,
        ),
        (
            &plain,
            &["-i", second, "-map", "0:v", "-map", "1", "-c", "copy"],
            "out.mp4",
            Some(("1:1", "the output has the metadata of the first input")),
        ),
        (
            &plain,
            &["-i", second, "-map", "0:v", "-map", "1:a", "-c", "copy"],
            "out.mp4",
            None,
        ),
    ] {
        let printed = native(ffmpeg, input, args, &dir.join(output));
        let expected = named.map(|(stream, why)| warning(stream, 1_100_000, why));
        assert_eq!(printed, expected.unwrap_or_default(), "{args:?}");
    }
    // Beside more metadata than a copy holds, the cover goes with it.
    let why = "the metadata around it cannot be copied";
    for (input, output) in [
        (&sound, "out.m4a"),
        (&sound, "out.mp4"),
        (&video, "out.mp4"),
    ] {
        let padded = input.with_file_name(format!("padded-{output}"));
        let mut file = std::fs::read(input).unwrap();
        let more: u32 = 17 << 20;
        for kind in [b"moov", b"udta"] {
            let at = file.windows(4).rposition(|w| w == kind).unwrap() - 4;
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
            assert_eq!(at + usize::try_from(size).unwrap(), file.len());
            file[at..at + 4].copy_from_slice(&(size + more).to_be_bytes());
        }
        file.extend(more.to_be_bytes());
        file.extend(b"free");
        file.resize(file.len() + (17 << 20) - 8, 0);
        std::fs::write(&padded, file).unwrap();
        let stream = if input == &video { "0:2" } else { "0:1" };
        let named = warning(stream, 1_100_000, why);
        for (args, expected) in [
            (&["-map", "0", "-c", "copy"][..], &*named),
            (&["-map", "0:a", "-c", "copy"], ""),
        ] {
            let printed = native(ffmpeg, &padded, args, &dir.join(output));
            assert_eq!(printed, expected, "{padded:?} {args:?}");
        }
    }
    let file = std::fs::read(&sound).unwrap();
    std::fs::write(&sound, compressed(&file)).unwrap();
    assert_eq!(
        native(ffmpeg, &sound, &["-c", "copy"], &dir.join("out.m4a")),
        "coreav ffmpeg: warning: the cover picture in stream #0:1 (1100000 bytes) is not \
         in the output: the source's movie box is compressed\n"
    );
}
