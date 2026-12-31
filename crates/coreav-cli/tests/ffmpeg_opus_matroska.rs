//! Opus alone in WebM and Matroska has the pinned FFmpeg's packets, timing,
//! tags and stream fields, to a file and to standard output.
#![cfg(all(
    feature = "aac",
    feature = "libopus",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const NO_FALLBACK: &str = "/nonexistent/no-whole-command-fallback";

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

fn oracle(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    )
}

fn coreav(dir: &Path, args: &[&str]) -> Output {
    coreav_with(NO_FALLBACK.as_ref(), dir, args)
}

/// [`coreav`] with the pinned FFmpeg as its AAC and MP3 encoder.
fn coreav_encoding(dir: &Path, args: &[&str]) -> Output {
    coreav_with(test_oracle::require().ffmpeg(), dir, args)
}

fn coreav_with(encoder: &Path, dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("COREAV_FFMPEG", encoder)
        .env("COREAV_FALLBACK", NO_FALLBACK)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

const TAGS: [&str; 20] = [
    "-metadata",
    "title=Name",
    "-metadata",
    "comment=Words",
    "-metadata",
    "track=3/9",
    "-metadata",
    "performer=Player",
    "-metadata",
    "two words=a=b",
    "-metadata",
    "creation_time=2020-01-02T03:04:05Z",
    "-metadata:s:a:0",
    "language=fra",
    "-metadata:s:a:0",
    "title=Voice",
    "-metadata:s:a:0",
    "handler_name=Handler",
    "-metadata:s:a:0",
    "creation_time=2020-01-02T03:04:05Z",
];

/// Two tones with a picture as MP4 with AAC, and alone as Matroska with
/// FLAC, under file and stream tags.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("coreav-opus-mkv-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let fixture = Fixture(dir);
    let dir = &fixture.0;
    let tone = "aevalsrc=0.3*sin(880*PI*t)|0.2*sin(1320*PI*t):s=48000:d=2.5";
    let audio = ["-f", "lavfi", "-i", tone];
    oracle(
        dir,
        &[&audio, &TAGS[..], &["-c:a", "flac", "in.mkv"]].concat(),
    );
    let video = ["-f", "lavfi", "-i", "color=s=64x64:r=25:d=2.5"];
    let codecs = ["-c:v", "mpeg4", "-c:a", "aac", "in.mp4"];
    oracle(dir, &[&video, &audio, &TAGS[..], &codecs].concat());
    fixture
}

fn ffprobe(dir: &Path, file: &str) -> Value {
    let show = ["-show_format", "-show_streams", "-show_packets"];
    let text = success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-of", "json"])
            .args(show)
            .arg(file)
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    serde_json::from_slice(&text).unwrap()
}

/// The pinned ffprobe's format, streams and packets, without the writer's
/// name, the sizes and the positions.
fn probe(dir: &Path, file: &str) -> Value {
    let mut value = ffprobe(dir, file);
    let format = value["format"].as_object_mut().unwrap();
    for own in ["filename", "size", "bit_rate"] {
        format.remove(own);
    }
    if let Some(tags) = format.get_mut("tags").and_then(Value::as_object_mut) {
        tags.retain(|key, _| !key.eq_ignore_ascii_case("encoder"));
        if tags.is_empty() {
            format.remove("tags");
        }
    }
    let encoder = value["streams"][0]["tags"]["ENCODER"].take();
    assert!(encoder.as_str().unwrap().ends_with(" libopus"));
    for packet in value["packets"].as_array_mut().unwrap() {
        for own in ["pos", "size"] {
            packet.as_object_mut().unwrap().remove(own);
        }
    }
    value
}

fn samples(dir: &Path, file: &str) -> usize {
    oracle(dir, &["-i", file, "-f", "s16le", "-"]).len()
}

/// Runs one command both ways and compares what the pinned tools read.
fn compare(dir: &Path, args: &[&str], output: &str) -> Value {
    let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
    success(coreav(dir, &[args, &[&mine]].concat()));
    oracle(dir, &[args, &[&theirs]].concat());
    let case = format!("{args:?} {output}");
    let read = probe(dir, &mine);
    assert_eq!(read, probe(dir, &theirs), "{case}");
    assert_eq!(samples(dir, &mine), samples(dir, &theirs), "{case}");
    read
}

#[test]
fn opus_alone_in_webm_and_matroska_matches_the_oracle() {
    let fixture = fixture("files");
    let dir = &fixture.0;
    let read = compare(dir, &["-i", "in.mkv"], "webm");
    assert_eq!(read["format"]["tags"]["title"], "Name");
    assert_eq!(read["format"]["tags"]["track"], "3/9");
    assert_eq!(read["format"]["tags"]["TWO_WORDS"], "a=b");
    assert_eq!(read["streams"][0]["tags"]["title"], "Voice");
    assert_eq!(read["streams"][0]["tags"]["language"], "fra");
    assert_eq!(read["packets"].as_array().unwrap().len(), 126);
    let opus = ["-c:a", "libopus"];
    compare(dir, &[&["-i", "in.mp4", "-vn"], &opus[..]].concat(), "mkv");
    compare(dir, &[&["-i", "in.mp4"], &opus[..]].concat(), "mka");
    for options in [
        &["-vn", "-b:a", "32k"][..],
        &["-map", "0:a:0", "-map_metadata", "-1"],
    ] {
        compare(dir, &[&["-i", "in.mp4"], options].concat(), "webm");
    }
    for format in ["webm", "matroska"] {
        let args = ["-i", "in.mp4", "-vn", "-c:a", "libopus", "-f", format];
        compare(dir, &args, "bin");
    }
}

/// Matroska tag names are upper case, so a track's language can arrive as a
/// `LANGUAGE` tag, which takes the place of its Language element.
#[test]
fn a_language_tag_in_capitals_is_the_stream_language() {
    let fixture = fixture("capitals");
    let dir = &fixture.0;
    for (value, native) in [("deu", true), ("und", true), ("DEU", false), ("de", false)] {
        let tag = format!("LXNGUAGE={value}");
        let copy = ["-i", "in.mkv", "-c", "copy", "-metadata:s:a:0", &tag];
        oracle(
            dir,
            &[&copy[..], &["-write_crc32", "0", "tag.mkv"]].concat(),
        );
        let mut data = std::fs::read(dir.join("tag.mkv")).unwrap();
        let at = data.windows(8).position(|w| w == b"LXNGUAGE").unwrap();
        data[at + 1] = b'A';
        std::fs::write(dir.join("tag.mkv"), data).unwrap();
        let args = ["-i", "tag.mkv"];
        if native {
            let read = compare(dir, &args, "webm");
            let language = &read["streams"][0]["tags"]["language"];
            assert_eq!(language.as_str(), (value != "und").then_some(value));
        } else {
            let run = coreav(dir, &[&args[..], &["out.webm"]].concat());
            assert_eq!(run.status.code(), Some(4), "{value}: {run:?}");
        }
    }
}

/// `length` samples of both tones as `short.mkv`.
fn short(dir: &Path, length: usize) {
    let trim = format!("atrim=end_sample={length}");
    let args = ["-i", "in.mkv", "-af", &trim, "-c:a", "flac", "short.mkv"];
    oracle(dir, &args);
}

/// 648 samples after the 312 of pre-skip fill the first packet.
#[test]
fn last_packets_of_every_length_match_the_oracle() {
    let fixture = fixture("lengths");
    let dir = &fixture.0;
    for length in [648, 680, 1_608] {
        short(dir, length);
        compare(dir, &["-i", "short.mkv"], "webm");
        assert_eq!(samples(dir, "mine.webm"), length * 4);
    }
}

/// The pinned FFmpeg plays 648 samples of its own file of less, because its
/// reader leaves out the DiscardPadding of a packet that CodecDelay trims.
#[test]
fn audio_shorter_than_a_packet_keeps_its_length_and_start() {
    let fixture = fixture("one-packet");
    let dir = &fixture.0;
    for length in [20, 647] {
        short(dir, length);
        let late = [
            "-i",
            "in.mp4",
            "-itsoffset",
            "3",
            "-i",
            "short.mkv",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "late.mkv",
        ];
        oracle(dir, &late);
        for (source, start) in [("short.mkv", "0.000000"), ("late.mkv", "3.001000")] {
            for output in ["out.webm", "out.mka"] {
                success(coreav(
                    dir,
                    &["-i", source, "-vn", "-c:a", "libopus", output],
                ));
                let case = format!("{length} {source} {output}");
                assert_eq!(samples(dir, output), length * 4, "{case}");
                assert_eq!(probe(dir, output)["format"]["start_time"], start, "{case}");
            }
        }
    }
}

/// 10 samples in the last packet are less than half a millisecond. The
/// pinned FFmpeg leaves out the BlockDuration that RFC 9559 5.1.3.5.3 asks
/// for, and counts the whole packet in the duration.
#[test]
fn a_last_packet_of_less_than_half_a_tick_adds_no_time() {
    let fixture = fixture("sub-tick");
    let dir = &fixture.0;
    short(dir, 658);
    success(coreav(dir, &["-i", "short.mkv", "out.webm"]));
    assert_eq!(samples(dir, "out.webm"), 658 * 4);
    let read = probe(dir, "out.webm");
    assert_eq!(read["format"]["duration"], "0.021000");
    assert_eq!(read["packets"].as_array().unwrap().len(), 2);
}

/// Tags over 1 MiB have 16 MiB between them. The other outputs, which cannot
/// keep tags, plan without the large ones.
#[test]
fn tags_over_1_mib_are_kept() {
    let fixture = fixture("tags-over-1-mib");
    let dir = &fixture.0;
    let long = |fill: &str, mib: usize| fill.repeat(mib << 20);
    let file = format!("title={}\ncomment={}\n", long("t", 2), long("x", 9));
    let stream = format!("[STREAM]\nartist={}\n", long("a", 3));
    std::fs::write(dir.join("list"), format!(";FFMETADATA1\n{file}{stream}")).unwrap();
    let comment = format!(";FFMETADATA1\ncomment={}\n", long("x", 9));
    std::fs::write(dir.join("comment"), comment).unwrap();
    // Ogg comments are the stream's tags and ID3 is the file's.
    let tags = |file: &str| {
        let read = ffprobe(dir, file);
        let of = [&read["streams"][0]["tags"], &read["format"]["tags"]];
        ["title", "comment", "ARTIST"].map(|key| {
            let mut tag = of.iter().filter_map(|tags| tags[key].as_str());
            tag.next().unwrap_or_default().to_owned()
        })
    };
    for (source, large) in [("in.mkv", "large.mkv"), ("in.mp4", "large.mp4")] {
        let list = ["-f", "ffmetadata", "-i", "list", "-map", "0:a"];
        let maps = ["-map_metadata", "1", "-map_metadata:s:a", "1:s:0"];
        let copy = ["-c", "copy", large];
        oracle(dir, &[&["-i", source], &list[..], &maps, &copy].concat());
        for output in ["webm", "mka"] {
            let read = compare(dir, &["-i", large, "-vn", "-c:a", "libopus"], output);
            assert_eq!(read["format"]["tags"]["COMMENT"], long("x", 9), "{large}");
        }
        let encode = ["-i", large, "-vn", "-c:a", "libopus"];
        success(coreav(dir, &[&encode[..], &["mine.ogg"]].concat()));
        oracle(dir, &[&encode[..], &["theirs.ogg"]].concat());
        let read = tags("mine.ogg");
        assert!(read == tags("theirs.ogg"), "{large}");
        assert_eq!(read[1].len(), 9 << 20, "{large}");

        let list = ["-f", "ffmetadata", "-i", "comment", "-map", "0:a"];
        let copy = ["-map_metadata", "1", "-c", "copy", "-fflags", "+bitexact"];
        let only = ["-map_metadata:s:a", "-1", "one.mka"];
        oracle(dir, &[&["-i", source], &list[..], &copy, &only].concat());
        success(coreav(dir, &["-i", "one.mka", "-c", "copy", "copy.mkv"]));
    }
}

/// The other outputs would refuse a tag they have no place for, so they do
/// not read long ones.
#[test]
fn only_outputs_that_keep_long_tags_read_them() {
    let fixture = fixture("unread-tags");
    let dir = &fixture.0;
    let comment = format!(";FFMETADATA1\ncomment={}\n", "x".repeat(2 << 20));
    std::fs::write(dir.join("list"), comment).unwrap();
    let list = ["-f", "ffmetadata", "-i", "list", "-map", "0"];
    let copy = [
        "-map_metadata",
        "1",
        "-map_metadata:s:a",
        "-1",
        "-c",
        "copy",
    ];
    for (source, long) in [("in.mkv", "long.mkv"), ("in.mp4", "long.mp4")] {
        oracle(dir, &[&["-i", source], &list[..], &copy, &[long]].concat());
        let alone = ["-i", long, "-vn", "-c:a"];
        success(coreav_encoding(
            dir,
            &[&alone[..], &["aac", "out.m4a"]].concat(),
        ));
        let mp3 = [&alone[..], &["libmp3lame", "out.mp3"]].concat();
        success(coreav_encoding(dir, &mp3));
        let read = ffprobe(dir, "out.mp3");
        let tags = &read["format"]["tags"];
        let comment = tags["comment"].as_str().or(tags["COMMENT"].as_str());
        assert_eq!(comment.map(str::len), Some(2 << 20), "{long}");
    }
}

/// Short and long tags have 16 MiB each.
#[test]
fn full_budgets_of_short_and_long_tags_are_written() {
    let fixture = fixture("full-budgets");
    let dir = &fixture.0;
    let file = std::fs::read(dir.join("in.mp4")).unwrap();
    let free = |name: String, size: usize| {
        let mean = mp4_box(b"mean", b"\0\0\0\0com.apple.iTunes");
        let name = mp4_box(b"name", &[&[0; 4], name.as_bytes()].concat());
        mp4_box(
            b"----",
            &[mean, name, mp4_data(1, &vec![b'x'; size])].concat(),
        )
    };
    let short = (0..15).map(|n| free(format!("S{n}"), (1 << 20) - 100));
    let items: Vec<u8> = short
        .chain([free("LONG".to_owned(), 15 << 20)])
        .flatten()
        .collect();
    std::fs::write(dir.join("x.mp4"), grown(&file, MOVIE, &mp4_list(&items))).unwrap();
    for (codec, output) in [("libopus", "out.ogg"), ("libmp3lame", "out.mp3")] {
        success(coreav_encoding(
            dir,
            &["-i", "x.mp4", "-vn", "-c:a", codec, output],
        ));
        let read = ffprobe(dir, output);
        let of = [&read["streams"][0]["tags"], &read["format"]["tags"]];
        for (name, size) in [
            ("S0", (1 << 20) - 100),
            ("S14", (1 << 20) - 100),
            ("LONG", 15 << 20),
        ] {
            let found = of.iter().find_map(|tags| tags[name].as_str());
            assert_eq!(found.map(str::len), Some(size), "{output} {name}");
        }
    }
}

/// A tag past the readers' limits would be lost. A cover picture past them has
/// no place in this output.
#[test]
fn a_tag_too_large_to_read_is_refused_before_any_output() {
    let fixture = fixture("large-tag");
    let dir = &fixture.0;
    let comment = "x".repeat((16 << 20) + 1);
    let list = format!(";FFMETADATA1\ncomment={comment}\n");
    std::fs::write(dir.join("list"), list).unwrap();
    for (source, large) in [("in.mkv", "large.mkv"), ("in.mp4", "large.mp4")] {
        let list = ["-f", "ffmetadata", "-i", "list", "-map", "0:a"];
        let copy = ["-map_metadata", "1", "-c", "copy", large];
        oracle(dir, &[&["-i", source], &list[..], &copy].concat());
        std::fs::write(dir.join("out.webm"), "before").unwrap();
        for output in ["out.webm", "-"] {
            let run = coreav(dir, &["-i", large, "-f", "webm", output]);
            assert_eq!(run.status.code(), Some(4), "{large} {output}: {run:?}");
            assert!(run.stdout.is_empty(), "{large} {output}");
        }
        assert_eq!(std::fs::read(dir.join("out.webm")).unwrap(), b"before");
        let strip = ["-i", large, "-map_metadata", "-1", "out.webm"];
        success(coreav(dir, &strip));
    }
    let noise = "nullsrc=s=1200x1200,geq=random(1)*255:128:128";
    let picture = ["-f", "lavfi", "-i", noise, "-frames:v", "1", "cover.png"];
    oracle(dir, &picture);
    assert!(std::fs::metadata(dir.join("cover.png")).unwrap().len() > 1 << 20);
    let inputs = [
        "-i",
        "in.mp4",
        "-i",
        "cover.png",
        "-map",
        "0:a",
        "-map",
        "1",
    ];
    let cover = ["-c", "copy", "-disposition:v", "attached_pic", "cover.m4a"];
    oracle(dir, &[&inputs[..], &cover].concat());
    compare(dir, &["-i", "cover.m4a", "-vn"], "webm");
}

/// An ISO box.
fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + payload.len()).unwrap().to_be_bytes();
    [&size[..], kind, payload].concat()
}

/// `file` with `added` at the end of the last box at `path`.
fn grown(file: &[u8], path: &[&[u8; 4]], added: &[u8]) -> Vec<u8> {
    let (mut start, mut end) = (0, file.len());
    let mut out = file.to_vec();
    for kind in path {
        let (mut at, mut found) = (start, None);
        while at < end {
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
            if file[at + 4..at + 8] == kind[..] {
                found = Some((at, size));
            }
            at += size as usize;
        }
        let (at, size) = found.unwrap();
        let grown = size + u32::try_from(added.len()).unwrap();
        out[at..at + 4].copy_from_slice(&grown.to_be_bytes());
        (start, end) = (at + 8, at + size as usize);
    }
    out.splice(end..end, added.iter().copied());
    out
}

/// An item list's `data` box of the type `kind`.
fn mp4_data(kind: u8, value: &[u8]) -> Vec<u8> {
    mp4_box(b"data", &[&[0, 0, 0, kind, 0, 0, 0, 0], value].concat())
}

/// A `udta` box with an item list of `items`.
fn mp4_list(items: &[u8]) -> Vec<u8> {
    let handler = [&[0; 8][..], b"mdirappl", &[0; 9]].concat();
    let list = mp4_box(b"ilst", items);
    let meta = [&[0; 4][..], &mp4_box(b"hdlr", &handler), &list].concat();
    mp4_box(b"udta", &mp4_box(b"meta", &meta))
}

const MOVIE: &[&[u8; 4]] = &[b"moov"];
const TRACK: &[&[u8; 4]] = &[b"moov", b"trak"];

/// FFmpeg gives a track's text tags to the stream, at any length, and its
/// numbers to the file.
#[test]
fn mp4_text_tags_in_a_track_are_the_streams() {
    let fixture = fixture("mp4-track-tags");
    let dir = &fixture.0;
    let file = std::fs::read(dir.join("in.mp4")).unwrap();
    let album = |value: &str| mp4_list(&mp4_box(b"\xa9alb", &mp4_data(1, value.as_bytes())));
    let number = mp4_box(b"trkn", &mp4_data(0, b"\0\0\0\x03\0\x07\0\0"));
    let text = mp4_box(b"udta", &mp4_box(b"\xa9alb", b"\0\x03\x55\xc4one"));
    let long = "x".repeat(2 << 20);
    let coreav_binary = Path::new(env!("CARGO_BIN_EXE_coreav"));
    let probed = |program: &Path, args: &[&str]| -> Value {
        let show = ["-v", "error", "-of", "json", "-show_entries"];
        let tags = ["format_tags:stream_tags", "x.mp4"];
        let mut command = Command::new(program);
        command.args(args).args(show).args(tags).current_dir(dir);
        command.env("COREAV_FALLBACK", NO_FALLBACK);
        serde_json::from_slice(&success(command.output().unwrap())).unwrap()
    };
    for (case, in_track, in_movie) in [
        ("list", album("one"), None),
        ("text", text, None),
        ("number", mp4_list(&number), None),
        ("both", album("one"), Some(album("file"))),
        ("long", album(&long), None),
        ("long and both", album(&long), Some(album("file"))),
    ] {
        let mut tagged = grown(&file, TRACK, &in_track);
        if let Some(added) = &in_movie {
            tagged = grown(&tagged, MOVIE, added);
        }
        std::fs::write(dir.join("x.mp4"), tagged).unwrap();
        if !case.starts_with("long") {
            let read = probed(coreav_binary, &["ffprobe"]);
            let oracle = probed(test_oracle::require().ffprobe(), &[]);
            assert_eq!(read, oracle, "{case}");
        }
        let encode = ["-i", "x.mp4", "-vn"];
        let read = compare(dir, &encode, "webm");
        let of_stream = read["streams"][0]["tags"]["ALBUM"].as_str();
        let expected = match case {
            "number" => None,
            _ if case.starts_with("long") => Some(long.as_str()),
            _ => Some("one"),
        };
        assert!(of_stream == expected, "{case}");
        for (codec, output) in [("libopus", "ogg"), ("libmp3lame", "mp3")] {
            let encode = [&encode[..], &["-c:a", codec]].concat();
            let [mine, theirs] = ["mine", "theirs"].map(|name| format!("{name}.{output}"));
            success(coreav_encoding(dir, &[&encode[..], &[&mine]].concat()));
            oracle(dir, &[&encode[..], &[&theirs]].concat());
            let album = [mine, theirs].map(|file| {
                let read = ffprobe(dir, &file);
                ["ALBUM", "album"]
                    .into_iter()
                    .flat_map(|key| {
                        [
                            &read["format"]["tags"][key],
                            &read["streams"][0]["tags"][key],
                        ]
                    })
                    .find_map(|tag| tag.as_str().map(str::to_owned))
            });
            assert!(album[0] == album[1], "{case} {output}");
        }
    }
}

/// FFmpeg keeps the last of several track names and joins none of them. An
/// item whose value is not text sets no tag.
#[test]
fn the_last_of_several_mp4_track_names_is_kept() {
    let fixture = fixture("mp4-track-names");
    let dir = &fixture.0;
    let file = std::fs::read(dir.join("in.mp4")).unwrap();
    let names = [
        mp4_box(b"name", b"Track one"),
        mp4_box(b"name", b"Track two"),
    ]
    .concat();
    let picture = mp4_list(&mp4_box(b"\xa9nam", &mp4_data(13, b"\x01\x02")));
    // The list's box is without the `udta` box around it.
    for (case, list) in [("names", &[][..]), ("names and a picture", &picture[8..])] {
        let added = mp4_box(b"udta", &[&names, list].concat());
        std::fs::write(dir.join("x.mp4"), grown(&file, TRACK, &added)).unwrap();
        for output in ["webm", "mka"] {
            let encode = ["-i", "x.mp4", "-vn", "-c:a", "libopus"];
            let read = compare(dir, &encode, output);
            let tags = &read["streams"][0]["tags"];
            assert_eq!(tags["NAME"], "Track two", "{case} {output}");
        }
    }
}

/// FFmpeg joins the values of a tag set twice in one track, where the MP4
/// reader keeps the last. Those of one item it joins as FFmpeg does.
#[test]
fn mp4_tags_read_unlike_the_oracle_are_refused_before_any_output() {
    let fixture = fixture("mp4-tags");
    let dir = &fixture.0;
    let file = std::fs::read(dir.join("in.mp4")).unwrap();
    let list = |values: &[&str]| {
        let data = values.iter().flat_map(|v| mp4_data(1, v.as_bytes()));
        mp4_list(&mp4_box(b"\xa9wrt", &data.collect::<Vec<u8>>()))
    };
    let item = |value: &str| mp4_box(b"\xa9wrt", &mp4_data(1, value.as_bytes()));
    let twice = mp4_list(&[item("one"), item("two")].concat());
    let (movie, track) = (MOVIE, TRACK);
    std::fs::write(dir.join("one.mp4"), grown(&file, movie, &list(&["one"]))).unwrap();
    let read = compare(dir, &["-i", "one.mp4", "-vn"], "webm");
    assert_eq!(read["format"]["tags"]["COMPOSER"], "one");
    for (path, section) in [(movie, "format"), (track, "streams")] {
        let several = grown(&file, path, &list(&["one", "two"]));
        std::fs::write(dir.join("several.mp4"), several).unwrap();
        let read = compare(dir, &["-i", "several.mp4", "-vn"], "webm");
        let read = &read[section];
        let read = read.get(0).unwrap_or(read);
        assert_eq!(read["tags"]["COMPOSER"], "one;two");
    }
    for (case, path, added, in_format, in_stream) in
        [("twice in a track", track, twice, "", "one;two")]
    {
        std::fs::write(dir.join("x.mp4"), grown(&file, path, &added)).unwrap();
        oracle(
            dir,
            &["-i", "x.mp4", "-vn", "-c:a", "libopus", "theirs.webm"],
        );
        let theirs = probe(dir, "theirs.webm");
        let composer = |tags: &Value| tags["COMPOSER"].as_str().unwrap_or_default().to_owned();
        assert_eq!(composer(&theirs["format"]["tags"]), in_format, "{case}");
        assert_eq!(composer(&theirs["streams"][0]["tags"]), in_stream, "{case}");
        std::fs::write(dir.join("out.webm"), "before").unwrap();
        for output in ["out.webm", "-"] {
            let run = coreav(dir, &["-i", "x.mp4", "-vn", "-f", "webm", output]);
            assert_eq!(run.status.code(), Some(4), "{case} {output}: {run:?}");
            assert!(run.stdout.is_empty(), "{case} {output}");
        }
        assert_eq!(std::fs::read(dir.join("out.webm")).unwrap(), b"before");
        let strip = ["-i", "x.mp4", "-vn", "-map_metadata", "-1", "out.webm"];
        success(coreav(dir, &strip));
    }
}

/// An EBML element with an 8-byte size.
fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let size = (payload.len() as u64 | 1 << 56).to_be_bytes();
    [id, &size, payload].concat()
}

/// A `SimpleTag` with `rest` after its name.
fn simple_tag(name: &str, rest: &[u8]) -> Vec<u8> {
    let name = element(&[0x45, 0xA3], name.as_bytes());
    element(&[0x67, 0xC8], &[&name, rest].concat())
}

fn tag_string(text: &[u8]) -> Vec<u8> {
    element(&[0x44, 0x87], text)
}

/// A `Tag` of the tracks `uids`, or of the file.
fn tag(uids: &[u8], simple: &[u8]) -> Vec<u8> {
    let uids: Vec<u8> = uids
        .iter()
        .flat_map(|uid| element(&[0x63, 0xC5], &[*uid]))
        .collect();
    let target = element(&[0x63, 0xC0], &uids);
    element(&[0x73, 0x73], &[&target, simple].concat())
}

/// The Matroska `file`, whose segment states no size, with `tags`.
fn with_tags(file: &[u8], tags: &[Vec<u8>]) -> Vec<u8> {
    let cluster = [0x1F, 0x43, 0xB6, 0x75];
    let clusters = file.windows(4).position(|w| w == cluster).unwrap();
    let tags = element(&[0x12, 0x54, 0xC3, 0x67], &tags.concat());
    [&file[..clusters], &tags, &file[clusters..]].concat()
}

/// A long tag is repeated for each track it names, and in its default
/// language under two names. It takes no room from the short tags.
#[test]
fn long_tags_displace_no_other_tag() {
    let fixture = fixture("displaced");
    let dir = &fixture.0;
    let copy = ["-map_metadata", "-1", "-c", "copy", "-fflags", "+bitexact"];
    let maps = ["-map", "0:a"].repeat(5);
    let pipe = ["-f", "matroska", "-"];
    let file = oracle(dir, &[&["-i", "in.mkv"], &maps[..], &copy, &pipe].concat());
    let mib = |count: usize| tag_string(&vec![b'x'; count << 20]);
    let artist = tag(&[], &simple_tag("ARTIST", &tag_string(b"Name")));
    let encode = ["-i", "x.mkv", "-map", "0:a:0", "-c:a", "libopus"];

    let others = tag(&[2, 3, 4, 5], &simple_tag("COMMENT", &mib(10)));
    std::fs::write(
        dir.join("x.mkv"),
        with_tags(&file, &[others, artist.clone()]),
    )
    .unwrap();
    success(coreav(dir, &[&encode[..], &["out.ogg"]].concat()));
    let read = ffprobe(dir, "out.ogg");
    assert_eq!(read["streams"][0]["tags"]["ARTIST"], "Name");

    let english = [
        element(&[0x44, 0x7A], b"eng"),
        element(&[0x44, 0x84], &[1]),
        mib(15),
    ];
    let comment = tag(&[], &simple_tag("COMMENT", &english.concat()));
    std::fs::write(dir.join("x.mkv"), with_tags(&file, &[comment, artist])).unwrap();
    success(coreav(dir, &[&encode[..], &["out.ogg"]].concat()));
    let read = ffprobe(dir, "out.ogg");
    let tags = &read["streams"][0]["tags"];
    assert_eq!(tags["ARTIST"], "Name");
    for name in ["comment", "comment-eng"] {
        let found = tags.as_object().unwrap().iter();
        let length = found
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str().unwrap().len())
            .sum::<usize>();
        assert_eq!(length, 15 << 20, "{name}");
    }
}

/// The Matroska `file` with `title` in its `Info` element.
fn with_title(file: &[u8], title: &[u8]) -> Vec<u8> {
    let info = [0x15, 0x49, 0xA9, 0x66];
    // The first match is the entry of the `SeekHead`.
    let at = file.windows(4).rposition(|w| w == info).unwrap() + 4;
    let length = file[at].leading_zeros() as usize + 1;
    let size = file[at..at + length]
        .iter()
        .fold(0, |size, byte| size << 8 | usize::from(*byte));
    let data = at + length;
    let end = data + (size & ((1 << (7 * length)) - 1));
    let grown = [&file[data..end], &element(&[0x7B, 0xA9], title)].concat();
    [&file[..at - 4], &element(&info, &grown), &file[end..]].concat()
}

/// A long title that finds no room after the copies of a long tag is left
/// out, and takes none from the short tags.
#[test]
fn a_long_title_displaces_no_other_tag() {
    let fixture = fixture("long-title");
    let dir = &fixture.0;
    let copy = ["-map_metadata", "-1", "-c", "copy", "-fflags", "+bitexact"];
    let maps = ["-map", "0:a"].repeat(5);
    let pipe = ["-f", "matroska", "-"];
    let file = oracle(dir, &[&["-i", "in.mkv"], &maps[..], &copy, &pipe].concat());
    let text = |bytes: usize| tag_string(&vec![b'x'; bytes]);
    let titled = with_title(&file, &vec![b't'; 5 << 19]);
    let mut tags = vec![tag(&[2, 3, 4, 5], &simple_tag("COMMENT", &text(3 << 20)))];
    tags.extend((0..15).map(|n| tag(&[], &simple_tag(&format!("KEY{n}"), &text(1_047_000)))));
    std::fs::write(dir.join("x.mkv"), with_tags(&titled, &tags)).unwrap();
    let encode = ["-i", "x.mkv", "-map", "0:a:0", "-c:a", "libopus", "out.ogg"];
    success(coreav(dir, &encode));
    let read = ffprobe(dir, "out.ogg");
    let read = &read["streams"][0]["tags"];
    for n in 0..15 {
        let value = read[format!("KEY{n}")].as_str().unwrap_or_default();
        assert_eq!(value.len(), 1_047_000, "{n}");
    }
}

/// `coreav ffprobe` refuses to print such a title, and an encode keeps it.
#[test]
fn a_long_title_that_is_not_utf8_is_encoded() {
    let fixture = fixture("invalid-title");
    let dir = &fixture.0;
    let copy = ["-map_metadata", "-1", "-c", "copy", "-fflags", "+bitexact"];
    let pipe = ["-f", "matroska", "-"];
    let file = oracle(
        dir,
        &[&["-i", "in.mkv", "-map", "0:a"], &copy[..], &pipe].concat(),
    );
    let title = b"\xC0\x80".repeat(1 << 20);
    std::fs::write(dir.join("x.mkv"), with_title(&file, &title)).unwrap();
    success(coreav(dir, &["-i", "x.mkv", "-c:a", "libopus", "out.ogg"]));
    let read = ffprobe(dir, "out.ogg");
    let read = &read["streams"][0]["tags"]["title"];
    assert!(read.as_str().is_some_and(|title| title.len() > 2 << 20));
}

/// Long tags of more elements than one read may visit are left out, and the
/// file is encoded with the rest.
#[test]
fn long_tags_of_too_many_elements_are_left_out() {
    let fixture = fixture("many-elements");
    let dir = &fixture.0;
    let copy = ["-map", "0:a", "-c", "copy", "-fflags", "+bitexact"];
    let pipe = ["-f", "matroska", "-"];
    let file = oracle(dir, &[&["-i", "in.mkv"], &copy[..], &pipe].concat());
    let empty = tag(&[], &[0xEC, 0x80].repeat(600_000));
    let mut tags = vec![empty; 8];
    tags.push(tag(&[], &simple_tag("ARTIST", &tag_string(b"Name"))));
    std::fs::write(dir.join("x.mkv"), with_tags(&file, &tags)).unwrap();
    success(coreav(dir, &["-i", "x.mkv", "-c:a", "libopus", "out.ogg"]));
    let read = ffprobe(dir, "out.ogg");
    assert_eq!(read["streams"][0]["tags"]["ARTIST"], "Name");
}

/// Each invalid byte is three as text, which is what counts.
#[test]
fn invalid_text_counts_at_the_size_it_is_kept_in() {
    let fixture = fixture("invalid-text");
    let dir = &fixture.0;
    let copy = ["-map", "0:a", "-c", "copy", "-fflags", "+bitexact"];
    let pipe = ["-f", "matroska", "-"];
    let mkv = oracle(dir, &[&["-i", "in.mkv"], &copy[..], &pipe].concat());
    let mp4 = std::fs::read(dir.join("in.mp4")).unwrap();
    for (mib, kept) in [(5, true), (6, false)] {
        let text = vec![0xFF; mib << 20];
        let comment = tag(&[], &simple_tag("COMMENT", &tag_string(&text)));
        std::fs::write(dir.join("x.mkv"), with_tags(&mkv, &[comment])).unwrap();
        let comment = mp4_list(&mp4_box(b"\xa9cmt", &mp4_data(1, &text)));
        std::fs::write(dir.join("x.mp4"), grown(&mp4, MOVIE, &comment)).unwrap();
        for source in ["x.mkv", "x.mp4"] {
            let run = coreav(dir, &["-i", source, "-vn", "-c:a", "libopus", "out.webm"]);
            let code = if kept { 0 } else { 4 };
            assert_eq!(run.status.code(), Some(code), "{source} {mib}: {run:?}");
        }
    }
}

/// Nested tags repeat their parents' names, so another track's can use up
/// what the report holds before the audio's own tags.
#[test]
fn tags_past_the_reports_limit_are_refused_before_any_output() {
    let fixture = fixture("tag-budget");
    let dir = &fixture.0;
    // A piped segment states no size, so it can grow.
    let copy = ["-map", "0", "-c", "copy", "-fflags", "+bitexact"];
    let pipe = ["-f", "matroska", "-"];
    let file = oracle(dir, &[&["-i", "in.mp4"], &copy[..], &pipe].concat());
    let comment = simple_tag("COMMENT", &tag_string("x".repeat(128 << 10).as_bytes()));
    for (children, code) in [(1, 0), (300, 4)] {
        let nested = simple_tag(
            &"P".repeat(64 << 10),
            &simple_tag("C", &tag_string(b"v")).repeat(children),
        );
        let tags = [tag(&[1], &nested), tag(&[2], &comment)];
        std::fs::write(dir.join("x.mkv"), with_tags(&file, &tags)).unwrap();
        std::fs::write(dir.join("out.webm"), "before").unwrap();
        let run = coreav(dir, &["-i", "x.mkv", "-vn", "out.webm"]);
        assert_eq!(
            run.status.code(),
            Some(code),
            "{children}: {:?}",
            run.stderr
        );
        if code == 0 {
            let read = probe(dir, "out.webm");
            let kept = read["streams"][0]["tags"]["COMMENT"].as_str().unwrap();
            assert_eq!(kept.len(), 128 << 10);
        } else {
            assert_eq!(std::fs::read(dir.join("out.webm")).unwrap(), b"before");
            let strip = ["-i", "x.mkv", "-vn", "-map_metadata", "-1", "out.webm"];
            success(coreav(dir, &strip));
        }
    }
}

/// ISO/IEC 14496-12 8.6.1.2: without an edit list the sample durations give
/// the length.
#[test]
fn a_short_last_packet_ends_webm_output_where_it_declares() {
    let fixture = fixture("short-last");
    let dir = &fixture.0;
    let tone = "sine=440:r=48000,atrim=end_sample=50368";
    let encode = ["-c:a", "aac", "-use_editlist", "0", "last.mp4"];
    oracle(dir, &[&["-f", "lavfi", "-i", tone], &encode[..]].concat());
    compare(dir, &["-i", "last.mp4", "-c:a", "libopus"], "webm");
    assert_eq!(samples(dir, "mine.webm"), 51_392 * 2);
}

#[test]
fn late_audio_keeps_its_start_in_webm() {
    let fixture = fixture("late");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-itsoffset", "0.6789", "-i", "in.mkv"];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mkv"];
    oracle(dir, &[&inputs[..], &maps].concat());
    let read = compare(dir, &["-i", "late.mkv", "-vn"], "webm");
    assert_eq!(read["packets"][0]["pts"], 673);
}

/// WebM has no FlagOriginal. MP4 states a dub in a box of its own, for which
/// the whole command goes to the fallback.
#[test]
fn a_dub_from_matroska_is_encoded() {
    let fixture = fixture("dub");
    let dir = &fixture.0;
    let copy = ["-c", "copy", "-disposition:a", "dub", "dub.mkv"];
    oracle(dir, &[&["-i", "in.mkv"], &copy[..]].concat());
    compare(dir, &["-i", "dub.mkv"], "webm");
    let copy = ["-vn", "-c", "copy", "-disposition:a", "dub", "dub.mp4"];
    oracle(dir, &[&["-i", "in.mp4"], &copy[..]].concat());
    let refused = coreav(dir, &["-i", "dub.mp4", "refused.webm"]);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("source dispositions"));
    assert!(!dir.join("refused.webm").exists());
}

/// `ffprobe` prints 48 kHz for every Opus stream, but encodes are planned with
/// the input rate that the track states.
#[test]
fn a_low_rate_opus_track_is_encoded_with_the_rate_it_states() {
    let fixture = fixture("low-rate");
    let dir = &fixture.0;
    let encode = ["-c:a", "libopus", "-ar", "16000", "low.webm"];
    oracle(dir, &[&["-i", "in.mkv"], &encode[..]].concat());
    let aac = ["-map_metadata", "-1", "-c:a", "aac", "-ar", "16000"];
    let args = [&["-i", "low.webm"], &aac[..], &["out.m4a"]].concat();
    success(coreav_encoding(dir, &args));
    let args = ["-i", "low.webm", "-c:a", "libopus", "out.opus"];
    success(coreav(dir, &args));
    let ogg = std::fs::read(dir.join("out.opus")).unwrap();
    let head = ogg.windows(8).position(|at| at == b"OpusHead").unwrap();
    assert_eq!(ogg[head + 12..][..4], 16_000u32.to_le_bytes());
}

/// The oracle cannot go back to write the encoded duration into a pipe.
#[test]
fn webm_goes_to_standard_output_whole() {
    let fixture = fixture("pipe");
    let dir = &fixture.0;
    success(coreav(dir, &["-i", "in.mkv", "file.webm"]));
    let file = std::fs::read(dir.join("file.webm")).unwrap();
    for name in ["-", "pipe:1"] {
        let args = ["-i", "in.mkv", "-f", "webm", name];
        assert!(success(coreav(dir, &args)) == file, "{name}");
    }
}

#[test]
fn matroska_audio_output_refuses_what_it_does_not_write() {
    let fixture = fixture("refused");
    let dir = &fixture.0;
    let suffixed = [
        "-i",
        "in.mkv",
        "-c",
        "copy",
        "-metadata",
        "x-eng=y",
        "tag.mkv",
    ];
    oracle(dir, &suffixed);
    for args in [
        &["-i", "in.mp4", "out.webm"][..],
        &["-i", "in.mkv", "out.mka"],
        &["-i", "tag.mkv", "out.webm"],
        &["-i", "in.mp4", "-c:v", "copy", "out.webm"],
        &["-i", "in.mp4", "-vn", "-c:a", "aac", "out.mka"],
        &["-i", "in.mkv", "-t", "1", "out.webm"],
        &["-i", "in.mkv", "-ar", "44100", "out.webm"],
        &["-i", "in.mkv", "-c", "copy", "-f", "matroska", "-"],
        &["-i", "in.mp4", "-c:a", "libopus", "-f", "matroska", "-"],
    ] {
        let run = coreav(dir, args);
        assert_eq!(run.status.code(), Some(4), "{args:?}: {run:?}");
        assert!(run.stdout.is_empty(), "{args:?}");
        for name in ["out.webm", "out.mka", "-"] {
            assert!(!dir.join(name).exists(), "{args:?}");
        }
    }
}
