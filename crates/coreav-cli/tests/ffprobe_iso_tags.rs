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

/// How a command gets its file.
#[derive(Clone, Copy, PartialEq)]
enum From {
    Disk,
    /// A pipe that gets the whole file in one write.
    Write,
    /// A pipe that `cat` writes.
    Cat,
}

fn run(mut command: Command, options: &[&str], path: &Path, from: From) -> Output {
    command.args(["-v", "error"]).args(options);
    if from == From::Disk {
        return command.arg(path).output().unwrap();
    }
    command.arg("pipe:0");
    if from == From::Cat {
        let mut cat = Command::new("cat");
        let mut cat = cat.arg(path).stdout(Stdio::piped()).spawn().unwrap();
        let output = command.stdin(cat.stdout.take().unwrap()).output().unwrap();
        // The pipe closes with the command's own end of it.
        drop(command);
        cat.wait().unwrap();
        return output;
    }
    let mut child = command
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
}

/// `coreav ffprobe`, which may not hand the command to FFmpeg.
fn native() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.arg("ffprobe").env("COREAV_STRICT_SAFE", "1");
    command
}

/// The command's output by both tools.
fn same(label: &str, options: &[&str], path: &Path, from: From) -> String {
    let mut reference = Command::new(test_oracle::require().ffprobe());
    reference.arg("-hide_banner");
    let [native, reference] =
        [native(), reference].map(|command| run(command, options, path, from));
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

/// QuickTime metadata with the one key `name`, whose value is `data`.
fn key(name: &[u8], data: &[u8]) -> Vec<u8> {
    keyed(&[name], &[(1, data)])
}

/// QuickTime metadata with the keys `names`, whose items are each the number
/// of a key and its value.
fn keyed(names: &[&[u8]], items: &[(u8, &[u8])]) -> Vec<u8> {
    let handler = boxed(b"hdlr", &[&[0; 8][..], b"mdta", &[0; 13]].concat());
    let count = u32::try_from(names.len()).unwrap().to_be_bytes();
    let names: Vec<_> = names.iter().map(|name| boxed(b"mdta", name)).collect();
    let keys = [&[0; 4][..], &count, &names.concat()].concat();
    let items: Vec<_> = items
        .iter()
        .map(|(number, data)| boxed(&[0, 0, 0, *number], data))
        .collect();
    let items = boxed(b"ilst", &items.concat());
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
    let (one, two) = (|| data(1, b"One"), || data(1, b"Two"));
    let cover = || data(13, b"\x89PNG\r\n\x1a\n");
    let artists = |values: &[Vec<u8>]| list(&[boxed(artist, &values.concat())]);
    for (name, movie, track, stated) in [
        (
            "two values",
            list(&[text(artist, &["One", "Two"])]),
            vec![],
            "TAG:artist=One;Two",
        ),
        (
            "a key with two values",
            key(b"com.example.place", &[one(), two()].concat()),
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
            "a number with two values",
            list(&[boxed(
                number,
                &[data(0, &[0, 0, 0, 1, 0, 9]), data(0, &[0, 0, 0, 2, 0, 9])].concat(),
            )]),
            vec![],
            "TAG:track=1/9",
        ),
        (
            "a cover between two values",
            artists(&[one(), cover(), two()]),
            vec![],
            "TAG:artist=One\n",
        ),
        (
            "a cover between two values of a key",
            key(b"com.example.place", &[one(), cover(), two()].concat()),
            vec![],
            "TAG:com.example.place=One\n",
        ),
        (
            "another box between two values",
            artists(&[one(), boxed(b"free", &[0; 4]), two()]),
            vec![],
            "TAG:artist=One\n",
        ),
        (
            "another box before the value of the first of two items",
            list(&[
                boxed(artist, &[boxed(b"free", &[0; 4]), one()].concat()),
                boxed(artist, &two()),
            ]),
            vec![],
            "TAG:artist=Two\n",
        ),
        (
            "a last value without a size",
            artists(&[one(), [&[0; 4][..], &two()[4..]].concat()]),
            vec![],
            "TAG:artist=One\n",
        ),
        (
            "an integer and text",
            artists(&[data(21, &[0, 0, 0, 7]), two()]),
            vec![],
            "TAG:artist=7;Two",
        ),
        (
            "an integer of no bytes and text",
            artists(&[data(21, b""), two()]),
            vec![],
            "TAG:artist=0;Two",
        ),
        (
            "a second value whose size takes 64 bits",
            artists(&[
                one(),
                [
                    &[0, 0, 0, 1][..],
                    b"data",
                    &27_u64.to_be_bytes(),
                    &two()[8..],
                ]
                .concat(),
            ]),
            vec![],
            "TAG:artist=One\n",
        ),
        (
            "an integer of eight bytes and text",
            artists(&[data(21, &[1; 8]), two()]),
            vec![],
            "TAG:artist=0\n",
        ),
        (
            "a number with a fraction of eight bytes and text",
            artists(&[data(23, &[0; 8]), two()]),
            vec![],
            "TAG:artist=0.000000\n",
        ),
        (
            "a firmware in Mac text",
            list(&[boxed(b"FIRM", &data(3, b"Mac")), boxed(b"FIRM", &one())]),
            vec![],
            "TAG:firmware=One\n",
        ),
        (
            "a key in the track",
            artists(&[one()]),
            key(b"com.example.place", &two()),
            "TAG:artist=One\n",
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
        let found = same(name, &options, &path, From::Disk);
        assert!(found.contains(stated), "{name}: {found}");
    }
}

/// Two boxes in one place break Apple's rule. The pinned FFmpeg reads the
/// second with the numbered keys of the first
/// (docs/known-divergences-ffprobe9.md).
#[test]
fn each_quicktime_metadata_box_has_its_own_keys() {
    let fixtures = Fixtures::new("keys");
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=1", "-c:a", "aac"];
    let file = fixtures.make("sound.mov", &sound);
    let (one, two) = (data(1, b"One"), data(1, b"Two"));
    let first = || key(b"a", &one);
    for (name, second, own, oracle) in [
        ("the same key", key(b"a", &two), "a=One;Two", "a=One;Two"),
        ("another key", key(b"b", &two), "a=One b=Two", "a=One;Two"),
        (
            "the key in another place",
            keyed(&[b"b", b"a"], &[(2, &one)]),
            "a=One;One",
            "a=One",
        ),
        (
            "two keys",
            keyed(&[b"b", b"a"], &[(1, &two), (2, &one)]),
            "b=Two a=One;One",
            "a=One;Two",
        ),
    ] {
        let movie = [first(), second].concat();
        let path = fixtures.write("keys.mov", &with_boxes(&file, &movie, &[]));
        let tags = |command: Command| {
            let options = ["-show_entries", "format_tags=a,b", "-of", "default=nw=1"];
            let output = run(command, &options, &path, From::Disk);
            assert!(output.status.success(), "{name}: {output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<_> = text.lines().map(|line| line.replace("TAG:", "")).collect();
            lines.join(" ")
        };
        let reference = Command::new(test_oracle::require().ffprobe());
        assert_eq!(
            (&*tags(native()), &*tags(reference)),
            (own, oracle),
            "{name}"
        );
    }
}

/// Copying the key for each value would take minutes here.
#[test]
fn many_values_of_a_long_key_are_joined_once() {
    let fixtures = Fixtures::new("long-key");
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=1", "-c:a", "aac"];
    let file = fixtures.make("sound.mp4", &sound);
    let movie = key(&[b'k'; 900_000], &data(1, b"").repeat(60_000));
    let path = fixtures.write("long.mp4", &with_boxes(&file, &movie, &[]));
    let options = ["-show_entries", "format_tags"];
    let found = run(native(), &options, &path, From::Disk);
    let found = String::from_utf8(found.stdout).unwrap();
    assert!(found.contains(&format!("k={}\n", ";".repeat(59_999))));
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
        let found = same(&name, &SUMMARY, &fixtures.0.join(&name), From::Disk);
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

/// `file`, whose movie box is before its media and describes video and then
/// sound, with the second chunk of the sound stored before the first one. A
/// reader of the file has read `read` bytes at the end of the first one, and
/// finds the second `back` bytes behind.
fn stepped_back(file: &[u8], read: usize, back: usize) -> Vec<u8> {
    let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    let mut tables = file.windows(4).enumerate().filter(|(_, w)| w == b"stco");
    let mut entries = || {
        let at = tables.next().unwrap().0;
        (0..word(at + 8)).map(move |i| at + 12 + 4 * i)
    };
    let (video, sound): (Vec<_>, Vec<_>) = (entries().collect(), entries().collect());
    let mut starts: Vec<_> = video.iter().chain(&sound).map(|at| word(*at)).collect();
    starts.sort_unstable();
    let chunk = |entry: usize| {
        let next = starts.iter().find(|start| **start > word(entry));
        &file[word(entry)..next.copied().unwrap_or(file.len())]
    };
    let mut out = file[..starts[0]].to_vec();
    let first = read - chunk(sound[0]).len();
    let order = [sound[1], sound[0]].into_iter().chain(video);
    for entry in order.chain(sound[2..].iter().copied()) {
        if entry == sound[1] {
            out.resize(read - back, 0);
        } else if entry == sound[0] {
            assert!(out.len() <= first);
            out.resize(first, 0);
        }
        let moved = u32::try_from(out.len()).unwrap();
        out[entry..entry + 4].copy_from_slice(&moved.to_be_bytes());
        out.extend_from_slice(chunk(entry));
    }
    let media = file.windows(4).position(|w| w == b"mdat").unwrap() - 4;
    let length = u32::try_from(out.len() - media).unwrap();
    out[media..media + 4].copy_from_slice(&length.to_be_bytes());
    out
}

#[test]
fn a_pipe_that_cat_writes_can_be_read_again_in_part() {
    let fixtures = Fixtures::new("cat");
    let video = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=4"];
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=4", "-b:a", "32k"];
    let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"];
    let first = ["-movflags", "+faststart"];
    let file = fixtures.make("both.mp4", &[&video[..], &sound, &coded, &first].concat());
    let stated = |found: &str| found.contains("\"pix_fmt\": \"yuv420p\"");
    for (read, back, goes_on) in [(65_536, 40_000, true), (200_000, 65_537, false)] {
        let path = fixtures.write("back.mp4", &stepped_back(&file, read, back));
        let name = format!("{back} bytes back from {read}");
        let found = same(&name, &SUMMARY, &path, From::Cat);
        assert_eq!(stated(&found), goes_on, "{name}");
    }
    // Here the pinned FFmpeg's answer varies from run to run, and the one for
    // the file on disk is kept.
    for back in [40_000, 65_536] {
        let path = fixtures.write("back.mp4", &stepped_back(&file, 200_000, back));
        let found = run(native(), &SUMMARY, &path, From::Cat);
        let found = String::from_utf8(found.stdout).unwrap();
        assert!(stated(&found), "{back} bytes back: {found}");
    }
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
        let stored = same(name, &SUMMARY, &path, From::Disk);
        let piped = same(name, &SUMMARY, &path, From::Write);
        assert!(stored.contains(disk) && !piped.contains(disk), "{piped}");
        assert!(piped.contains(pipe), "{piped}");
    }
    // `ffprobe` can still go back in what it holds of a pipe.
    let small = ["-f", "lavfi", "-i", "color=s=64x48:r=25:d=1"];
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=1", "-b:a", "32k"];
    let short = fixtures.make("short.mp4", &[&small[..], &sound, &coded, &first].concat());
    assert!(short.len() < 32 << 10);
    let short = fixtures.write("short.mp4", &reversed(&short));
    let found = same("short.mp4", &SUMMARY, &short, From::Write);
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
    // Also from a tick after a picture, so that the edit ends a tick after one.
    for start in [0, 5120, 5121, 5632, 6144, 6145, 6656] {
        for shown in 10..=16_u32 {
            let (length, start): (u32, u32) = (shown * 40, start);
            let mut bytes = file.clone();
            bytes[list + 12..list + 16].copy_from_slice(&length.to_be_bytes());
            bytes[list + 16..list + 20].copy_from_slice(&start.to_be_bytes());
            let path = fixtures.write("edit.mp4", &bytes);
            let name = format!("{shown} pictures from tick {start}");
            let found = same(&name, &["-show_packets"], &path, From::Disk);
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
    let found = same("early.mp4", &["-show_packets"], &path, From::Disk);
    assert_eq!(found.matches("[PACKET]").count(), 38);
}

#[test]
fn a_nero_chapter_stands_where_the_text_track_has_none() {
    let fixtures = Fixtures::new("nero");
    let list = "[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=1\ntitle=A\n[CHAPTER]\nTIMEBASE=1/1\nSTART=1\nEND=2\ntitle=B\n";
    let list = fixtures.write("list.txt", format!(";FFMETADATA1\n{list}").as_bytes());
    let video = ["-f", "lavfi", "-i", "color=s=64x48:r=25:d=2", "-i"];
    let named = [list.to_str().unwrap(), "-map_metadata", "1"];
    let file = fixtures.make("two.mp4", &[&video[..], &named].concat());
    let at = |kind: &[u8; 4]| file.windows(4).rposition(|w| w == kind).unwrap() - 4;
    let length = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    let (moov, udta, chpl) = (at(b"moov"), at(b"udta"), at(b"chpl"));
    let end = chpl + usize::try_from(length(chpl)).unwrap();
    let chapters = "-show_chapters";
    for (name, texts) in [
        ("three.mp4", &[(0_u64, "a"), (10, "b"), (15, "c")][..]),
        ("one.mp4", &[(5, "a")]),
        // The third ends where the second starts, which the text track says.
        ("before.mp4", &[(0, "a"), (8, "b"), (9, "c")]),
    ] {
        let mut body = [
            &[1, 0, 0, 0, 0, 0, 0, 0][..],
            &[u8::try_from(texts.len()).unwrap()],
        ]
        .concat();
        for (tenths, text) in texts {
            body.extend((tenths * 1_000_000).to_be_bytes());
            body.push(u8::try_from(text.len()).unwrap());
            body.extend(text.as_bytes());
        }
        let list = boxed(b"chpl", &body);
        let mut out = [&file[..chpl], &list, &file[end..]].concat();
        for parent in [moov, udta] {
            let length = length(parent) + u32::try_from(list.len()).unwrap() - length(chpl);
            out[parent..parent + 4].copy_from_slice(&length.to_be_bytes());
        }
        let path = fixtures.write(name, &out);
        let found = same(name, &["-of", "json", chapters], &path, From::Disk);
        assert_eq!(
            found.matches("\"id\"").count(),
            texts.len().max(2),
            "{found}"
        );
        assert!(found.contains("\"title\": \"A\""), "{found}");
    }
}
