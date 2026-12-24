//! What `ffprobe` states of an MP4 or MOV file's tags, time codes, chapters
//! and edited packets agrees with the pinned FFmpeg, on disk and, where a
//! pipe gives it less, on standard input.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("iso-tags-{name}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn make(&self, name: &str, options: &[&str]) -> Vec<u8> {
        let path = self.0.join(name);
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(options)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        std::fs::read(path).unwrap()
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

const SUMMARY: [&str; 4] = ["-of", "json", "-show_streams", "-show_format"];

/// The command's output by both tools, on the file, or on a pipe that carries
/// it.
fn same(label: &str, options: &[&str], path: &Path, piped: bool) -> String {
    let mut native = Command::new(env!("CARGO_BIN_EXE_coreav"));
    native.arg("ffprobe").env("COREAV_STRICT_SAFE", "1");
    let mut reference = Command::new(test_oracle::require().ffprobe());
    reference.arg("-hide_banner");
    let run = |mut command: Command| -> Output {
        command.args(["-v", "error"]).args(options);
        if !piped {
            return command.arg(path).output().unwrap();
        }
        let mut child = command
            .arg("pipe:0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A probe may stop reading early.
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(&std::fs::read(path).unwrap());
        child.wait_with_output().unwrap()
    };
    let (native, reference) = (run(native), run(reference));
    assert!(reference.status.success(), "{label}: {reference:?}");
    assert!(native.status.success(), "{label}: {native:?}");
    let text = String::from_utf8(native.stdout).unwrap();
    assert_eq!(text, String::from_utf8_lossy(&reference.stdout), "{label}");
    text
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(body.len() + 8).unwrap();
    [&length.to_be_bytes()[..], kind, body].concat()
}

/// `file`, whose movie box is last, with `movie` at the end of that box and
/// `track` at the end of its last track.
fn with_boxes(file: &[u8], movie: &[u8], track: &[u8]) -> Vec<u8> {
    let find = |kind: &[u8; 4]| file.windows(4).rposition(|w| w == kind).unwrap() - 4;
    let grown = |at: usize, by: usize| {
        let length = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        (length + u32::try_from(by).unwrap()).to_be_bytes()
    };
    let (moov, trak) = (find(b"moov"), find(b"trak"));
    let end = trak + usize::try_from(u32::from_be_bytes(grown(trak, 0))).unwrap();
    let mut out = file[..end].to_vec();
    out[moov..moov + 4].copy_from_slice(&grown(moov, movie.len() + track.len()));
    out[trak..trak + 4].copy_from_slice(&grown(trak, track.len()));
    [&out[..], track, &file[end..], movie].concat()
}

/// An iTunes-style list in a user data box.
fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let handler = boxed(b"hdlr", &[&[0; 8][..], b"mdirappl", &[0; 9]].concat());
    let meta = [&[0; 4][..], &handler, &boxed(b"ilst", &items.concat())].concat();
    boxed(b"udta", &boxed(b"meta", &meta))
}

fn data(kind: u32, value: &[u8]) -> Vec<u8> {
    boxed(b"data", &[&kind.to_be_bytes()[..], &[0; 4], value].concat())
}

fn text(kind: &[u8; 4], values: &[&str]) -> Vec<u8> {
    let values: Vec<_> = values.iter().map(|v| data(1, v.as_bytes())).collect();
    boxed(kind, &values.concat())
}

/// QuickTime metadata whose one key, `name`, has `values`.
fn key(name: &str, values: &[&str]) -> Vec<u8> {
    let handler = boxed(b"hdlr", &[&[0; 8][..], b"mdta", &[0; 13]].concat());
    let keys = [
        &[0, 0, 0, 0, 0, 0, 0, 1][..],
        &boxed(b"mdta", name.as_bytes()),
    ]
    .concat();
    let items = boxed(b"ilst", &text(&[0, 0, 0, 1], values));
    boxed(b"meta", &[handler, boxed(b"keys", &keys), items].concat())
}

fn free(name: &str, value: &str) -> Vec<u8> {
    let named = |kind, text: &str| boxed(kind, &[&[0; 4][..], text.as_bytes()].concat());
    let parts = [
        named(b"mean", "com.apple.iTunes"),
        named(b"name", name),
        data(1, value.as_bytes()),
    ];
    boxed(b"----", &parts.concat())
}

#[test]
fn tags_with_several_values_and_in_tracks_go_where_the_pinned_ffmpeg_puts_them() {
    let fixtures = Fixtures::new("places");
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=1", "-c:a", "aac"];
    let file = fixtures.make("sound.mp4", &sound);
    let (artist, number) = (b"\xa9ART", b"trkn");
    let position = |at: u8| boxed(number, &data(0, &[0, 0, 0, at, 0, 9, 0, 0]));
    let names = [&[0, 5, 0x55, 0xc4][..], b"Quick"].concat();
    let user = |kind| boxed(b"udta", &boxed(kind, &names));
    for (name, movie, track, stated) in [
        (
            "two values",
            list(&[text(artist, &["One", "Two"])]),
            vec![],
            "TAG:artist=One;Two",
        ),
        (
            "a key with two values",
            key("com.example.place", &["One", "Two"]),
            vec![],
            "TAG:com.example.place=One;Two",
        ),
        (
            "the same item twice, one value empty",
            list(&[text(artist, &["One"]), text(artist, &["", "Three"])]),
            vec![],
            "TAG:artist=One;;Three",
        ),
        (
            "a number twice",
            list(&[position(1), position(2)]),
            vec![],
            "TAG:track=2/9",
        ),
        (
            "text in the movie and in the track",
            list(&[text(artist, &["Movie"])]),
            list(&[text(artist, &["Track", "Second"])]),
            "TAG:artist=Track;Second",
        ),
        (
            "a number and a free name in the track",
            vec![],
            list(&[position(3), free("LABEL", "Free")]),
            "TAG:LABEL=Free",
        ),
        (
            "QuickTime text in the track",
            vec![],
            user(b"\xa9nam"),
            "TAG:title=Quick",
        ),
    ] {
        let path = fixtures.write("tags.mp4", &with_boxes(&file, &movie, &track));
        let options = ["-show_entries", "stream_tags:format_tags"];
        let found = same(name, &options, &path, false);
        assert!(found.contains(stated), "{name}: {found}");
    }
}

#[test]
fn a_time_code_counts_frames_in_the_digits_its_rate_needs() {
    let fixtures = Fixtures::new("digits");
    for (rate, frames) in [("5", "4"), ("10", "4"), ("11", "04"), ("101", "004")] {
        let source = format!("testsrc2=s=64x48:r={rate}:d=1");
        let options = ["-f", "lavfi", "-i", &source, "-c:v", "mpeg4"];
        let options = [&options[..], &["-timecode", "01:02:03:04"]].concat();
        let name = format!("{rate}.mov");
        fixtures.make(&name, &options);
        let found = same(&name, &SUMMARY, &fixtures.0.join(&name), false);
        let stated = format!("\"timecode\": \"01:02:03:{frames}\"");
        assert!(found.contains(&stated), "{rate}: {found}");
    }
}

/// `file`, whose movie box is before its media, with its chunks stored in the
/// opposite order.
fn reversed(file: &[u8]) -> Vec<u8> {
    let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    // Where each chunk is, and where that is stated.
    let mut chunks = Vec::new();
    for at in file.windows(4).enumerate().filter(|(_, w)| w == b"stco") {
        let at = at.0;
        chunks.extend((0..word(at + 8) as usize).map(|i| {
            let entry = at + 12 + 4 * i;
            (word(entry) as usize, entry)
        }));
    }
    chunks.sort_unstable();
    let start = chunks[0].0;
    let mut out = file[..start].to_vec();
    for (i, (from, entry)) in chunks.iter().enumerate().rev() {
        let to = chunks.get(i + 1).map_or(file.len(), |(next, _)| *next);
        let moved = u32::try_from(out.len()).unwrap();
        out[*entry..entry + 4].copy_from_slice(&moved.to_be_bytes());
        out.extend_from_slice(&file[*from..to]);
    }
    out
}

#[test]
fn a_pipe_lacks_what_ffprobe_would_have_to_go_back_for() {
    let fixtures = Fixtures::new("pipe");
    let first = ["-movflags", "+faststart"];
    let video = ["-f", "lavfi", "-i", "testsrc2=s=160x120:r=25:d=6"];
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=6"];
    let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"];
    let timed = [&video[..], &coded, &["-timecode", "01:02:03:04"], &first].concat();
    fixtures.make("timed.mov", &timed);
    let list = "[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=1\ntitle=A\n[CHAPTER]\nTIMEBASE=1/1\nSTART=1\nEND=6\ntitle=B\n";
    let list = fixtures.write("list.txt", format!(";FFMETADATA1\n{list}").as_bytes());
    let named = ["-i", list.to_str().unwrap(), "-map_metadata", "1"];
    fixtures.make(
        "chapters.mp4",
        &[&video[..], &named, &coded, &first].concat(),
    );
    let both = fixtures.make("both.mp4", &[&video[..], &sound, &coded, &first].concat());
    fixtures.write("reversed.mp4", &reversed(&both));
    // Each file, and what only the file on disk and only the pipe states.
    for (name, disk, pipe) in [
        ("timed.mov", "\"timecode\": \"01:02:03:04\"", ""),
        (
            "chapters.mp4",
            "\"codec_name\": \"bin_data\"",
            "\"codec_name\": \"mov_text\"",
        ),
        ("reversed.mp4", "\"pix_fmt\": \"yuv420p\"", "\"level\": -99"),
    ] {
        let path = fixtures.0.join(name);
        let stored = same(name, &SUMMARY, &path, false);
        let piped = same(name, &SUMMARY, &path, true);
        assert!(stored.contains(disk) && !piped.contains(disk), "{piped}");
        assert!(piped.contains(pipe), "{piped}");
    }
    // `ffprobe` can still go back in what it holds of a pipe, 32 KiB.
    let small = ["-f", "lavfi", "-i", "color=s=64x48:r=25:d=1"];
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=1", "-b:a", "32k"];
    let short = fixtures.make("short.mp4", &[&small[..], &sound, &coded, &first].concat());
    assert!(short.len() < 32 << 10);
    let short = fixtures.write("short.mp4", &reversed(&short));
    let found = same("short.mp4", &SUMMARY, &short, true);
    assert!(found.contains("\"pix_fmt\": \"yuv420p\""), "{found}");
}

#[test]
fn one_edit_is_listed_between_the_key_frames_shown_around_it() {
    let fixtures = Fixtures::new("edit");
    // Two pictures stored after each key frame are shown before it.
    let coded = ["-c:v", "mpeg4", "-threads:v", "1", "-bf", "2", "-g", "10"];
    let source = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=2"];
    let ticks = ["-video_track_timescale", "12800"];
    let file = fixtures.make("open.mp4", &[&source[..], &coded, &ticks].concat());
    let list = file.windows(4).position(|w| w == b"elst").unwrap();
    assert_eq!(file[list + 4..list + 12], [0, 0, 0, 0, 0, 0, 0, 1]);
    let mut counts = Vec::new();
    for start in [0, 10, 11, 12, 13] {
        for shown in 10..=16 {
            let (length, start): (u32, u32) = (shown * 40, start * 512);
            let mut bytes = file.clone();
            bytes[list + 12..list + 16].copy_from_slice(&length.to_be_bytes());
            bytes[list + 16..list + 20].copy_from_slice(&start.to_be_bytes());
            let path = fixtures.write("edit.mp4", &bytes);
            let name = format!("{shown} pictures from {start}");
            let found = same(&name, &["-show_packets"], &path, false);
            counts.push(found.matches("[PACKET]").count());
        }
    }
    counts.sort_unstable();
    counts.dedup();
    assert!(counts.len() > 2, "{counts:?}");
}

/// A key frame composed before its own decode time does not begin the listing
/// of an edit that starts between the two.
#[test]
fn one_edit_is_not_listed_from_a_key_frame_decoded_after_its_start() {
    let fixtures = Fixtures::new("early");
    let source = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=2"];
    let coded = ["-c:v", "mpeg4", "-threads:v", "1", "-bf", "2", "-g", "10"];
    let signed = ["-video_track_timescale", "12800"];
    let signed = [&signed[..], &["-movflags", "negative_cts_offsets"]].concat();
    let mut file = fixtures.make("signed.mp4", &[&source[..], &coded, &signed].concat());
    let find = |kind: &[u8; 4]| file.windows(4).position(|w| w == kind).unwrap();
    let (offsets, list) = (find(b"ctts"), find(b"elst"));
    let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    // The run of the third key frame, the twentieth sample.
    let (mut run, mut sample) = (offsets + 12, 0);
    while sample < 19 {
        sample += word(run);
        run += 8;
    }
    assert_eq!((sample, word(run)), (19, 1));
    file[run + 4..run + 8].copy_from_slice(&(-4096_i32).to_be_bytes());
    file[list + 12..list + 16].copy_from_slice(&400_u32.to_be_bytes());
    file[list + 16..list + 20].copy_from_slice(&5632_u32.to_be_bytes());
    let path = fixtures.write("early.mp4", &file);
    let found = same("early.mp4", &["-show_packets"], &path, false);
    assert_eq!(found.matches("[PACKET]").count(), 38);
}
