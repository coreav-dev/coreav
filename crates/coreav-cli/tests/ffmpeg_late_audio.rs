//! Audio-only outputs of files whose audio starts after time 0 start where
//! the pinned FFmpeg starts them, and `coreav ffprobe` reports that start.
//! Outputs of MP4 files with a short last packet end where it does.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RATE: usize = 44_100;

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

fn policy() -> impl Iterator<Item = &'static str> {
    include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace()
}

fn ffmpeg(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(policy())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    )
}

fn native(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y"])
        .args(args)
        .current_dir(dir)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

/// The audio's samples, as the pinned FFmpeg decodes them.
fn samples(dir: &Path, file: &str) -> Vec<u8> {
    ffmpeg(dir, &["-i", file, "-map", "0:a", "-f", "s16le", "-"])
}

fn probe(program: &mut Command, dir: &Path, args: &[&str], file: &str) -> String {
    String::from_utf8(success(
        program
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "csv=p=0", file])
            .current_dir(dir)
            .output()
            .unwrap(),
    ))
    .unwrap()
}

fn start(dir: &Path, file: &str) -> f64 {
    probe(
        &mut Command::new(test_oracle::require().ffprobe()),
        dir,
        &["-select_streams", "a", "-show_entries", "stream=start_time"],
        file,
    )
    .trim()
    .parse()
    .unwrap()
}

/// Only a seek or a limit can leave an output without its audio: a source
/// whose audio track is empty is refused before any output.
#[test]
fn an_empty_audio_track_is_refused() {
    let fixture = fixture("empty");
    let dir = &fixture.0;
    let video = ["-f", "lavfi", "-i", "color=s=64x48:r=25:d=1"];
    let audio = ["-f", "lavfi", "-i", "sine=d=1", "-c:v", "libx264"];
    ffmpeg(
        dir,
        &[&video[..], &audio, &["-c:a", "aac", "full.mp4"]].concat(),
    );
    emptied(dir, "full.mp4", 1, "empty.mp4");
    for codec in ["aac", "libmp3lame"] {
        let args = ["-i", "empty.mp4", "-c:v", "libx264", "-c:a", codec, "o.mp4"];
        let result = native(dir, &args);
        assert_eq!(result.status.code(), Some(4), "{codec}: {result:?}");
        let message = String::from_utf8_lossy(&result.stderr);
        assert!(message.contains("no samples"), "{codec}: {message}");
        assert!(!dir.join("o.mp4").exists(), "{codec}");
    }
}

/// A copy of part of a file keeps the audio that plays before a late video and
/// after the video ends.
#[test]
fn a_copy_of_a_range_keeps_the_audio_outside_the_video() {
    let fixture = fixture("range");
    let dir = &fixture.0;
    let late = [(1500, None), (2500, Some(0.0))];
    edited(dir, "both.mp4", 0, &late, "late.mp4");
    let short = [(1000, None), (1000, Some(0.0))];
    edited(dir, "both.mp4", 0, &short, "short.mp4");
    let whole = samples(dir, "clean.mp4");
    let at = |tenths: usize| tenths * RATE / 10 * 2;
    let times = |file| {
        let mut program = Command::new(test_oracle::require().ffprobe());
        let entries = "stream=codec_type,start_time";
        probe(&mut program, dir, &["-show_entries", entries], file)
    };
    for (source, range, from, to) in [
        ("late.mp4", &["-t", "1"][..], 0, 10),
        ("late.mp4", &["-to", "0.8"], 0, 8),
        ("short.mp4", &["-t", "2.5"], 0, 25),
        ("short.mp4", &["-t", "9"], 0, 30),
    ] {
        let copy = [&["-i", source][..], range, &["-c", "copy"]].concat();
        let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{source} {range:?}: {result:?}");
        let kept = samples(dir, "mine.mp4");
        assert!(kept == whole[at(from)..at(to)], "{source} {range:?}");
        ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
        assert_eq!(times("mine.mp4"), times("theirs.mp4"), "{range:?}");
    }
    // From a later start on, the audio starts with the first packet in the
    // range. FFmpeg's ends with a whole packet, up to 1024 samples later.
    for range in [&["-ss", "0.2"][..], &["-ss", "0.2", "-t", "1"]] {
        let copy = [&["-i", "late.mp4"][..], range, &["-c", "copy"]].concat();
        let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{range:?}: {result:?}");
        ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
        assert_eq!(times("mine.mp4"), times("theirs.mp4"), "{range:?}");
        let (mine, theirs) = (samples(dir, "mine.mp4"), samples(dir, "theirs.mp4"));
        assert!(theirs.starts_with(&mine), "{range:?}");
        assert!(theirs.len() - mine.len() < 1024 * 2, "{range:?}");
    }
    // A break in the decode times of the audio after the video ends its part
    // of the clip with the video, which is still copied.
    let fragments = "empty_moov+default_base_moof";
    let video = "testsrc2=size=64x48:rate=25:duration=1";
    let inputs = ["-f", "lavfi", "-i", video, "-i", "clean.mp4"];
    let codecs = ["-c:v", "libx264", "-bf", "0", "-c:a", "copy"];
    let split = ["-frag_duration", "500000", "-movflags", fragments];
    ffmpeg(
        dir,
        &[&inputs[..], &codecs, &split, &["broken.mp4"]].concat(),
    );
    let mut bytes = std::fs::read(dir.join("broken.mp4")).unwrap();
    let last = bytes.windows(4).rposition(|kind| kind == b"tfdt").unwrap();
    bytes[last + 8 + 5] += 1;
    std::fs::write(dir.join("broken.mp4"), bytes).unwrap();
    let copy = ["-i", "broken.mp4", "-ss", "0", "-c", "copy", "mine.mp4"];
    let result = native(dir, &copy);
    assert!(result.status.success(), "{result:?}");
    assert!(samples(dir, "mine.mp4") == whole[..at(10)]);
}

/// The times of a cut count from the start of the file, which a subtitle or
/// chapter less than a second ahead of the audio and video sets.
#[test]
fn a_cut_counts_from_a_subtitle_or_chapter_ahead() {
    let fixture = fixture("ahead");
    let dir = &fixture.0;
    let text = "1\n00:00:00,000 --> 00:00:01,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    let chapter = ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1500\ntitle=a\n";
    std::fs::write(dir.join("chapter.txt"), chapter).unwrap();
    let video = "testsrc2=size=64x48:rate=25:duration=2";
    let inputs = ["-itsoffset", "1", "-f", "lavfi", "-i", video];
    let audio = ["-itsoffset", "0.5", "-i", "clean.mp4"];
    let codecs = ["-c:v", "libx264", "-bf", "0", "-c:a", "copy"];
    let subtitle = ["-i", "text.srt", "-map", "2", "-c:s", "mov_text"];
    let chapters = ["-i", "chapter.txt", "-map_chapters", "2"];
    for (ahead, source) in [(&subtitle[..], "subtitle.mp4"), (&chapters, "chapter.mp4")] {
        let maps = ["-map", "0", "-map", "1"];
        let (input, options) = ahead.split_at(2);
        let args = [&inputs[..], &audio, input, &maps, options, &codecs].concat();
        ffmpeg(dir, &[&args[..], &[source]].concat());
        let listing = |file| {
            let mut program = Command::new(test_oracle::require().ffprobe());
            let entries = "stream=codec_type,start_time,nb_read_packets";
            let args = ["-count_packets", "-show_entries", entries];
            let listed = probe(&mut program, dir, &args, file);
            let media = listed.lines().filter(|line| !line.starts_with("data"));
            media.collect::<Vec<_>>().join("\n")
        };
        for range in [
            &["-ss", "0.25"][..],
            &["-ss", "0.7"],
            &["-t", "1.5"],
            &["-to", "1.24"],
            &["-ss", "0.25", "-t", "1.2"],
        ] {
            let copy = [&["-i", source][..], range, &["-c", "copy", "-sn"]].concat();
            let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
            assert!(result.status.success(), "{source} {range:?}: {result:?}");
            ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
            let (mine, theirs) = (listing("mine.mp4"), listing("theirs.mp4"));
            assert_eq!(mine, theirs, "{source} {range:?}");
        }
        // The range ends before the video starts.
        let copy = ["-i", source, "-t", "0.7", "-c", "copy", "mine.mp4"];
        let result = native(dir, &copy);
        assert!(result.status.success(), "{source}: {result:?}");
        assert!(listing("mine.mp4").contains("video,0.500000,5"), "{source}");
    }
}

/// `ffprobe` states the streams of a file with fragments before it has read
/// all of them, and so without the start of text that it has not reached.
#[test]
fn text_in_fragments_sets_the_start_only_where_ffprobe_reads_it() {
    let fixture = fixture("fragments");
    let dir = &fixture.0;
    let text = "1\n00:00:00,000 --> 00:00:02,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    let chapter = ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=a\n";
    std::fs::write(dir.join("chapter.txt"), chapter).unwrap();
    let audio = ["-itsoffset", "0.3", "-i", "clean.mp4"];
    let subtitle = &["-i", "text.srt", "-c:s", "mov_text"][..];
    let chapters = &["-i", "chapter.txt"][..];
    let written = "frag_keyframe+empty_moov";
    let delayed = "frag_keyframe+delay_moov";
    // The movie box holds the only group of pictures, so no fragment follows.
    let single = "frag_keyframe";
    // The text, whether audio comes too, the pictures of a fragment, those of
    // a second, the video's timescale, the flags and the start of the file.
    for (text, sound, pictures, rate, timescale, flags, starts) in [
        (subtitle, false, "20", "30", "15360", written, "0.000000"),
        (subtitle, false, "21", "30", "15360", written, "0.066667"),
        (subtitle, false, "40", "60", "1500", written, "0.000000"),
        (subtitle, false, "41", "60", "1500", written, "0.033333"),
        (chapters, false, "25", "30", "15360", written, "0.066667"),
        (chapters, false, "60", "30", "15360", single, "0.066667"),
        (subtitle, false, "25", "30", "15360", delayed, "0.000000"),
        (subtitle, true, "25", "30", "15360", delayed, "0.000000"),
        (chapters, true, "25", "30", "15360", delayed, "0.300000"),
    ] {
        let video = format!("testsrc2=size=64x48:rate={rate}:duration=2");
        let late = if flags == delayed { "0.4" } else { "0" };
        let mut args = vec!["-itsoffset", late, "-f", "lavfi", "-i", &video];
        if sound {
            args.extend(audio);
        }
        let (input, codec) = text.split_at(2);
        args.extend(input);
        let last = if sound { "2" } else { "1" };
        args.extend(["-map", "0"]);
        if sound {
            args.extend(["-map", "1"]);
        }
        if codec.is_empty() {
            args.extend(["-map_chapters", last]);
        } else {
            args.extend(["-map", last]);
            args.extend(codec);
        }
        let frames = if flags == delayed { "0" } else { "2" };
        args.extend(["-c:v", "libx264", "-c:a", "copy", "-sc_threshold", "0"]);
        args.extend(["-g", pictures, "-bf", frames, "-movflags", flags]);
        args.extend(["-video_track_timescale", timescale, "source.mp4"]);
        ffmpeg(dir, &args);
        let case = format!("{pictures} {timescale} {flags} {text:?} {sound}");
        let listing = |program: &mut Command, entries: &str, file: &str| {
            let args = ["-count_packets", "-show_entries", entries];
            let listed = probe(program, dir, &args, file);
            let media = listed.lines().filter(|line| !line.starts_with("data"));
            media.collect::<Vec<_>>().join("\n")
        };
        let theirs = || Command::new(test_oracle::require().ffprobe());
        let mut mine = Command::new(env!("CARGO_BIN_EXE_coreav"));
        mine.arg("ffprobe");
        let entries = "stream=codec_type,start_pts,start_time:format=start_time,duration";
        let stated = listing(&mut theirs(), entries, "source.mp4");
        assert!(stated.contains(&format!("\n{starts},")), "{case}: {stated}");
        assert_eq!(listing(&mut mine, entries, "source.mp4"), stated, "{case}");
        let copy = ["-i", "source.mp4", "-t", "1.02", "-c", "copy", "-sn"];
        let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{case}: {result:?}");
        ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
        let entries = "stream=codec_type,start_time";
        assert_eq!(
            listing(&mut theirs(), entries, "mine.mp4"),
            listing(&mut theirs(), entries, "theirs.mp4"),
            "{case}"
        );
    }
}

/// A file written for fragments, but so short that the movie box holds all of
/// it, is cut like one with fragments.
#[test]
fn a_cut_of_a_short_file_without_a_fragment_starts_with_the_video() {
    let fixture = fixture("single");
    let dir = &fixture.0;
    let text = "1\n00:00:00,000 --> 00:00:03,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    let chapter = ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=3000\ntitle=a\n";
    std::fs::write(dir.join("chapter.txt"), chapter).unwrap();
    let video = ["-f", "lavfi", "-i", "testsrc2=s=96x64:r=30:d=3", "-i"];
    let codecs = ["-c:v", "libx264", "-bf", "2", "-c:s", "mov_text"];
    let chapters = ["chapter.txt", "-map", "0", "-map_chapters", "1"];
    let subtitle = ["text.srt", "-map", "0", "-map", "1"];
    for (input, source) in [
        (&chapters[..], "chapters.mp4"),
        (&chapters, "chapters.mov"),
        (&subtitle, "subtitle.mp4"),
        (&subtitle, "subtitle.mov"),
    ] {
        let output = ["-movflags", "frag_keyframe", source];
        ffmpeg(dir, &[&video[..], input, &codecs, &output].concat());
        let bytes = std::fs::read(dir.join(source)).unwrap();
        assert!(!bytes.windows(4).any(|kind| kind == b"moof"), "{source}");
        let cut = ["-i", source, "-t", "1", "-c", "copy", "-sn"];
        let result = native(dir, &[&cut[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{source}: {result:?}");
        ffmpeg(dir, &[&cut[..], &["theirs.mp4"]].concat());
        let video = ["mine.mp4", "theirs.mp4"].map(|file| {
            let entries = "stream=start_time,nb_read_packets";
            let args = ["-select_streams", "v", "-count_packets", "-show_entries"];
            let program = &mut Command::new(test_oracle::require().ffprobe());
            probe(program, dir, &[&args[..], &[entries]].concat(), file)
        });
        assert_eq!(video[0], video[1], "{source}");
        assert!(video[0].starts_with("0.000000,"), "{source}: {}", video[0]);
    }
}

/// The start that `ffprobe` and `coreav ffprobe` state for a file.
fn stated_starts(dir: &Path, file: &str) -> [String; 2] {
    let args = ["-show_entries", "format=start_time"];
    let theirs = &mut Command::new(test_oracle::require().ffprobe());
    let mine = &mut Command::new(env!("CARGO_BIN_EXE_coreav"));
    mine.arg("ffprobe");
    [theirs, mine].map(|program| probe(program, dir, &args, file).trim().to_owned())
}

/// A video whose next packet is due more than a second after a text packet
/// lets it be read, also where another video has had too few packets.
#[test]
fn text_behind_two_videos_in_fragments_can_set_the_start() {
    let fixture = fixture("videos");
    let dir = &fixture.0;
    let text = "1\n00:00:00,000 --> 00:00:02,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    let video = ["-itsoffset", "0.3", "-f", "lavfi", "-i"];
    let input = [&video[..], &["testsrc2=s=64x48:r=30:d=2", "-i"]].concat();
    let maps = ["text.srt", "-map", "0", "-map", "0", "-map", "1"];
    let codecs = ["-c:s", "mov_text", "-c:v", "libx264", "-bf", "2"];
    let flags = [
        "-sc_threshold",
        "0",
        "-movflags",
        "frag_keyframe+empty_moov",
    ];
    for (pictures, start) in [("21", "0.066667"), ("25", "0.000000")] {
        let args = [&input[..], &maps, &codecs, &flags].concat();
        ffmpeg(dir, &[&args[..], &["-g", pictures, "source.mp4"]].concat());
        assert_eq!(stated_starts(dir, "source.mp4"), [start; 2], "{pictures}");
    }
}

/// `ffprobe` reads no further ahead than 5,000,000 bytes of packets.
#[test]
fn text_behind_many_bytes_in_fragments_does_not_set_the_start() {
    let fixture = fixture("bytes");
    let dir = &fixture.0;
    let text = "1\n00:00:00,000 --> 00:00:01,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    // Noise, about 500,000 bytes a picture.
    let noise = "color=gray:s=640x360:r=30:d=1,noise=alls=100:allf=t";
    let input = ["-f", "lavfi", "-i", noise, "-i", "text.srt", "-map", "0"];
    let codecs = ["-map", "1", "-c:s", "mov_text", "-c:v", "libx264"];
    let video = ["-preset", "ultrafast", "-qp", "1", "-bf", "2"];
    let flags = [
        "-sc_threshold",
        "0",
        "-movflags",
        "frag_keyframe+empty_moov",
    ];
    for (pictures, start) in [("9", "0.000000"), ("10", "0.066667")] {
        let args = [&input[..], &codecs, &video, &flags].concat();
        ffmpeg(dir, &[&args[..], &["-g", pictures, "source.mp4"]].concat());
        let first = "stream=codec_type:packet=size";
        let args = [
            "-select_streams",
            "v",
            "-show_entries",
            first,
            "-read_intervals",
        ];
        let interval = format!("%+#{pictures}");
        let oracle = &mut Command::new(test_oracle::require().ffprobe());
        let sizes = probe(
            oracle,
            dir,
            &[&args[..], &[&interval]].concat(),
            "source.mp4",
        );
        let sizes = sizes
            .lines()
            .filter_map(|line| line.trim_end_matches(',').parse::<u64>().ok());
        let bytes = sizes.sum::<u64>();
        assert_eq!(
            bytes > 5_000_000,
            start != "0.000000",
            "{pictures}: {bytes}"
        );
        assert_eq!(stated_starts(dir, "source.mp4"), [start; 2], "{pictures}");
    }
}

/// The offset of the box `kind`, the `nth` one in the box at `parent`.
fn child(bytes: &[u8], parent: usize, kind: &[u8; 4], nth: usize) -> usize {
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut at = parent + 8;
    let mut seen = 0;
    while at < parent + word(parent) {
        if &bytes[at + 4..at + 8] == kind {
            if seen == nth {
                return at;
            }
            seen += 1;
        }
        at += word(at);
    }
    panic!("no {}", String::from_utf8_lossy(kind));
}

/// Writes `source` with no samples in its track `track`.
fn emptied(dir: &Path, source: &str, track: usize, output: &str) {
    let mut bytes = std::fs::read(dir.join(source)).unwrap();
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += u32::from_be_bytes(bytes[moov..moov + 4].try_into().unwrap()) as usize;
    }
    let mut table = child(&bytes, moov, b"trak", track);
    for kind in [b"mdia", b"minf", b"stbl"] {
        table = child(&bytes, table, kind, 0);
    }
    for (kind, count) in [(b"stts", 12), (b"stsc", 12), (b"stco", 12), (b"stsz", 16)] {
        let at = child(&bytes, table, kind, 0) + count;
        bytes[at..at + 4].fill(0);
    }
    std::fs::write(dir.join(output), bytes).unwrap();
}

/// Writes `source` with the edit list of its track `track` replaced by
/// `edits`, each a duration in milliseconds (at most 2^63 ticks)
/// and a media time in seconds, or `None` for an empty edit. After the movie box come at most fragments, which
/// count from their own start.
fn edited(dir: &Path, source: &str, track: usize, edits: &[(u64, Option<f64>)], output: &str) {
    let mut bytes = std::fs::read(dir.join(source)).unwrap();
    let word = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += word(&bytes, moov) as usize;
    }
    let next = moov + word(&bytes, moov) as usize;
    assert!(next == bytes.len() || &bytes[next + 4..next + 8] == b"moof");
    let scale = word(&bytes, child(&bytes, moov, b"mvhd", 0) + 20);
    let trak = child(&bytes, moov, b"trak", track);
    let media = word(
        &bytes,
        child(&bytes, child(&bytes, trak, b"mdia", 0), b"mdhd", 0) + 20,
    );
    let edts = child(&bytes, trak, b"edts", 0);
    let elst = child(&bytes, edts, b"elst", 0);
    let old = word(&bytes, elst) as usize;
    let mut list = u32::try_from(16 + 20 * edits.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    list.extend(b"elst\x01\0\0\0");
    list.extend(u32::try_from(edits.len()).unwrap().to_be_bytes());
    for (milliseconds, time) in edits {
        let duration = u128::from(*milliseconds) * u128::from(scale) / 1000;
        let duration = u64::try_from(duration.min(1 << 63)).unwrap();
        list.extend(duration.to_be_bytes());
        list.extend(
            time.map_or(-1, |t| (t * f64::from(media)).round() as i64)
                .to_be_bytes(),
        );
        list.extend(0x10000u32.to_be_bytes());
    }
    for at in [moov, trak, edts] {
        let size = word(&bytes, at) as usize + list.len() - old;
        bytes[at..at + 4].copy_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
    }
    bytes.splice(elst..elst + old, list);
    std::fs::write(dir.join(output), bytes).unwrap();
}

/// Three seconds of FLAC audio: from time 0 (`clean`), one second late alone
/// and with its video (`alone`, `both`), and one second after its video
/// (`apart`).
fn fixture(name: &str) -> Fixture {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("late-audio-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let video = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=25:duration=3",
    ];
    let audio = [
        "-f",
        "lavfi",
        "-i",
        "aevalsrc='0.4*sin(2000*t)+0.1*sin(900*t*t)':s=44100:d=3",
    ];
    let codecs = [
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-bf", "0", "-c:a", "flac",
    ];
    let late = ["-output_ts_offset", "1"];
    let alone = [&audio[..], &codecs].concat();
    let both = [&video[..], &audio, &codecs].concat();
    ffmpeg(&dir, &[&alone[..], &["clean.mp4"]].concat());
    for file in ["alone.mp4", "alone.mkv"] {
        ffmpeg(&dir, &[&alone[..], &late, &[file]].concat());
    }
    ffmpeg(&dir, &[&both[..], &late, &["both.mp4"]].concat());
    for file in ["apart.mp4", "apart.mkv"] {
        ffmpeg(
            &dir,
            &[&video[..], &["-itsoffset", "1"], &audio, &codecs, &[file]].concat(),
        );
    }
    Fixture(dir)
}

#[test]
fn lossless_outputs_have_no_silence_before_late_audio() {
    let fixture = fixture("lossless");
    let dir = &fixture.0;
    for source in [
        "alone.mp4",
        "both.mp4",
        "apart.mp4",
        "alone.mkv",
        "apart.mkv",
    ] {
        for limit in [
            &[][..],
            &["-t", "2"],
            &["-to", "1.5"],
            &["-t", "0.5"],
            &["-ss", "0", "-t", "2"],
            &["-ss", "0", "-to", "0.5"],
        ] {
            for output in ["wav", "flac"] {
                let case = format!("{source} {limit:?} {output}");
                let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
                let args = [
                    &["-i", source, "-vn", "-map_metadata", "-1"],
                    limit,
                    &[&mine],
                ]
                .concat();
                let result = native(dir, &args);
                assert!(result.status.success(), "{case}: {result:?}");
                ffmpeg(
                    dir,
                    &[&["-i", source, "-vn"], limit, &[theirs.as_str()]].concat(),
                );
                let (mine, theirs) = (samples(dir, &mine), samples(dir, &theirs));
                assert!(mine == theirs, "{case}: {} {}", mine.len(), theirs.len());
            }
        }
    }
}

#[test]
fn a_subtitle_less_than_a_second_ahead_sets_the_files_start() {
    let fixture = fixture("subtitle");
    let dir = &fixture.0;
    std::fs::write(
        dir.join("text.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\ntext\n",
    )
    .unwrap();
    for (delay, placed) in [("0.5", 0.5), ("1.5", 0.0)] {
        let source = format!("subtitle-{delay}.mp4");
        ffmpeg(
            dir,
            &[
                "-itsoffset",
                delay,
                "-i",
                "clean.mp4",
                "-i",
                "text.srt",
                "-map",
                "0",
                "-map",
                "1",
                "-c",
                "copy",
                "-c:s",
                "mov_text",
                "-copyts",
                &source,
            ],
        );
        for (options, output) in [
            (&["-t", "2", "-map_metadata", "-1"][..], "wav"),
            (&["-map_metadata", "-1"], "wav"),
            (&["-c:a", "pcm_s16le"], "avi"),
            (&["-c:a", "aac", "-map_metadata", "-1"], "m4a"),
        ] {
            let case = format!("{source} {options:?} {output}");
            let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
            let command = [&["-i", &source, "-map", "0:a"], options].concat();
            let result = native(dir, &[&command[..], &[&mine]].concat());
            assert!(result.status.success(), "{case}: {result:?}");
            ffmpeg(dir, &[&command[..], &[&theirs]].concat());
            if output == "m4a" {
                assert_eq!(start(dir, &mine), placed, "{case}");
                let theirs = start(dir, &theirs);
                assert!(
                    (theirs - placed).abs() <= 1024.0 / RATE as f64 + 1e-6,
                    "{case}: {theirs}"
                );
            } else {
                // FFmpeg's AVI drops the delay; this one holds it as silence.
                let silence = if output == "avi" { placed } else { 0.0 };
                let mut expected = vec![0; 2 * (silence * RATE as f64) as usize];
                expected.extend(samples(dir, &theirs));
                assert!(samples(dir, &mine) == expected, "{case}");
            }
        }
    }
}

/// When the audio first passes half of full scale, in samples at 48 kHz from
/// the start of `file`'s timeline.
fn onset(dir: &Path, file: &str) -> usize {
    let filter = "aresample=async=1:first_pts=0,aresample=48000";
    let decoded = ffmpeg(
        dir,
        &[
            "-copyts", "-i", file, "-map", "0:a", "-af", filter, "-ac", "1", "-f", "s16le", "-",
        ],
    );
    let loud = |s: &[u8]| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1 << 14;
    decoded.chunks_exact(2).position(loud).unwrap()
}

/// Writes `312.mp4` and `3840.mp4`: Opus with that pre-skip and no edit list,
/// silent for 1.5 s, beside 25 frames a second.
fn opus_without_edits(dir: &Path) {
    let video = "testsrc2=size=64x48:rate=25:duration=3";
    let audio = "aevalsrc='gte(t,1.5)*0.9*sin(6000*t)':s=48000:d=3";
    ffmpeg(
        dir,
        &[
            "-f",
            "lavfi",
            "-i",
            video,
            "-f",
            "lavfi",
            "-i",
            audio,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
            "-c:a",
            "libopus",
            "-bsf:a",
            "setts=ts=TS+312",
            "-use_editlist",
            "0",
            "312.mp4",
        ],
    );
    let mut bytes = std::fs::read(dir.join("312.mp4")).unwrap();
    let dops = bytes.windows(4).position(|kind| kind == b"dOps").unwrap();
    assert_eq!(bytes[dops + 6..dops + 8], 312u16.to_be_bytes());
    bytes[dops + 6..dops + 8].copy_from_slice(&3840u16.to_be_bytes());
    std::fs::write(dir.join("3840.mp4"), bytes).unwrap();
}

/// Without an edit list the media keeps its times (ISO/IEC 14496-12 8.6.5):
/// leaving out Opus's pre-skip does not bring the rest forward.
#[test]
fn opus_without_an_edit_list_keeps_its_time() {
    let fixture = fixture("pre-skip");
    let dir = &fixture.0;
    opus_without_edits(dir);
    let encodes: &[(&[&str], f64, &str)] = &[
        (&["-c:v", "copy", "-c:a", "aac"], 0.0, "mp4"),
        (&["-c:v", "libx264", "-c:a", "aac"], 0.0, "mp4"),
        (
            &["-ss", "0.04", "-c:v", "libx264", "-c:a", "aac"],
            0.04,
            "mp4",
        ),
        (
            &["-ss", "1", "-t", "1", "-c:v", "libx264", "-c:a", "aac"],
            1.0,
            "mp4",
        ),
        (&["-c:v", "libx264", "-c:a", "libmp3lame"], 0.0, "mp4"),
        (
            &["-t", "2", "-c:v", "libx264", "-c:a", "libmp3lame"],
            0.0,
            "mp4",
        ),
        (&["-vn", "-c:a", "aac", "-map_metadata", "-1"], 0.0, "m4a"),
        #[cfg(feature = "libopus")]
        (&["-c:v", "libx264", "-c:a", "libopus"], 0.0, "mkv"),
        #[cfg(feature = "libopus")]
        (&["-vn", "-c:a", "libopus"], 0.0, "webm"),
        #[cfg(feature = "libopus")]
        (&["-vn", "-c:a", "libopus"], 0.0, "opus"),
    ];
    for source in ["312.mp4", "3840.mp4"] {
        for &(options, seek, output) in encodes {
            let case = format!("{source} {options:?} {output}");
            let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
            let command = [&["-i", source][..], options].concat();
            let result = native(dir, &[&command[..], &[&mine]].concat());
            assert!(result.status.success(), "{case}: {result:?}");
            ffmpeg(dir, &[&command[..], &[&theirs]].concat());
            let (mine, theirs) = (onset(dir, &mine), onset(dir, &theirs));
            // Matroska rounds a start to 48 samples.
            assert!(mine.abs_diff(theirs) <= 64, "{case}: {mine}, {theirs}");
            // The encoder's 312 samples come before the source's first one.
            let place = ((1.5 - seek) * 48_000.0) as usize + 312;
            assert!(mine.abs_diff(place) <= 128, "{case}: {mine}, {place}");
        }
    }
}

/// Where the edit list of `file`'s second track ends, in samples at 48 kHz.
fn edits_end(dir: &Path, file: &str) -> u64 {
    let bytes = std::fs::read(dir.join(file)).unwrap();
    let word = |at: usize| u64::from(u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()));
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += word(moov) as usize;
    }
    let scale = word(child(&bytes, moov, b"mvhd", 0) + 20);
    let edts = child(&bytes, child(&bytes, moov, b"trak", 1), b"edts", 0);
    let elst = child(&bytes, edts, b"elst", 0);
    assert_eq!(bytes[elst + 8], 0);
    let ticks: u64 = (0..word(elst + 12) as usize)
        .map(|n| word(elst + 16 + 12 * n))
        .sum();
    (ticks * 48_000 + scale / 2) / scale
}

/// Before the input, a limit without a seek counts from the first sample, as it
/// does from the first picture. After a seek it counts from there.
#[test]
fn a_limit_before_the_input_counts_from_the_first_sample() {
    let fixture = fixture("input-limit");
    let dir = &fixture.0;
    opus_without_edits(dir);
    let pictures = |file| {
        let mut program = Command::new(test_oracle::require().ffprobe());
        let entries = ["-select_streams", "v", "-show_entries", "stream=nb_frames"];
        probe(&mut program, dir, &entries, file)
    };
    let limits: [&[&str]; 6] = [
        &["-t", "0.05"],
        &["-t", "0.3"],
        &["-t", "1"],
        &["-ss", "0", "-t", "0.3"],
        &["-ss", "0.04", "-t", "0.3"],
        &["-ss", "1", "-t", "0.3"],
    ];
    for source in ["312.mp4", "3840.mp4"] {
        for limit in limits {
            for codec in ["aac", "libmp3lame"] {
                let case = format!("{limit:?} {source} {codec}");
                let input = [limit, &["-i", source, "-c:v", "libx264", "-c:a", codec]].concat();
                let result = native(dir, &[&input[..], &["mine.mp4"]].concat());
                assert!(result.status.success(), "{case}: {result:?}");
                ffmpeg(dir, &[&input[..], &["theirs.mp4"]].concat());
                assert_eq!(pictures("mine.mp4"), pictures("theirs.mp4"), "{case}");
                let (mine, theirs) = (edits_end(dir, "mine.mp4"), edits_end(dir, "theirs.mp4"));
                // FFmpeg's edit list counts milliseconds.
                assert!(mine.abs_diff(theirs) <= 48, "{case}: {mine}, {theirs}");
            }
        }
        // After the input it counts from time 0.
        let command = ["-i", source, "-t", "0.3", "-c:v", "libx264", "-c:a", "aac"];
        let result = native(dir, &[&command[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{source}: {result:?}");
        assert_eq!(edits_end(dir, "mine.mp4"), 14_400, "{source}");
    }
}

#[test]
fn encoded_outputs_place_late_audio_after_the_files_start() {
    let fixture = fixture("encoded");
    let dir = &fixture.0;
    let encodes: &[(&[&str], &str)] = &[
        (&["-c:a", "aac", "-map_metadata", "-1"], "m4a"),
        #[cfg(feature = "libopus")]
        (&["-c:a", "libopus"], "mp4"),
        (&["-c:a", "libmp3lame"], "mp4"),
        (&["-map_metadata", "-1"], "mp3"),
        (&[], "avi"),
        (&["-c:a", "pcm_s16le"], "avi"),
    ];
    for &(options, output) in encodes {
        let encode = |source: &str| {
            let name = format!("{source}.{output}");
            let result = native(dir, &[&["-i", source, "-vn"], options, &[&name]].concat());
            assert!(
                result.status.success(),
                "{source} {options:?} {output}: {result:?}"
            );
            (std::fs::read(dir.join(&name)).unwrap(), name)
        };
        let clean = encode("clean.mp4").0;
        for source in ["alone.mp4", "both.mp4"] {
            assert!(
                encode(source).0 == clean,
                "{source} {options:?} {output}: not the encode of the same audio from 0"
            );
        }
        let (bytes, name) = encode("apart.mp4");
        match output {
            "mp3" => assert!(bytes == clean, "an MP3 file has no start"),
            "m4a" | "mp4" => {
                assert_eq!(start(dir, &name), 1.0, "{options:?}");
                let theirs = format!("theirs.{output}");
                ffmpeg(
                    dir,
                    &["-i", "apart.mp4", "-vn", "-c:a", options[1], &theirs],
                );
                let theirs = start(dir, &theirs);
                let priming = match options[1] {
                    "libopus" => 312.0 / 48_000.0,
                    "libmp3lame" => 1105.0 / RATE as f64,
                    _ => 1024.0 / RATE as f64,
                };
                assert!(
                    (theirs - 1.0).abs() <= priming + 1e-6,
                    "{options:?}: {theirs}"
                );
            }
            _ if !options.is_empty() => {
                let mut late = vec![0; 2 * RATE];
                late.extend(samples(dir, "clean.mp4"));
                assert!(
                    samples(dir, &name) == late,
                    "AVI keeps the delay as silence"
                );
            }
            _ => {}
        }
    }
    for (source, expected) in [("alone.mkv", 0.0), ("apart.mkv", 1.0)] {
        for (options, output) in [
            (&["-c:a", "aac", "-map_metadata", "-1"][..], "m4a"),
            (&[], "mp3"),
        ] {
            let name = format!("{source}.{output}");
            let result = native(
                dir,
                &[&["-i", source, "-vn"], options, &[name.as_str()]].concat(),
            );
            assert!(result.status.success(), "{source} {output}: {result:?}");
            if output == "m4a" {
                assert_eq!(start(dir, &name), expected, "{source}");
            }
        }
    }
}

/// The times of the packets of `file`'s audio, in seconds.
fn packet_times(dir: &Path, file: &str) -> Vec<f64> {
    let shown = ["-select_streams", "a", "-show_entries", "packet=pts_time"];
    let mut ffprobe = Command::new(test_oracle::require().ffprobe());
    let args = [&["-v", "error"], &shown[..], &["-of", "csv=p=0", file]].concat();
    let times = success(ffprobe.args(args).current_dir(dir).output().unwrap());
    let times = String::from_utf8(times).unwrap();
    let time = |line: &str| line.trim_end_matches(',').parse().unwrap();
    times.lines().map(time).collect()
}

/// Audio that starts after the video has the packets and times of FFmpeg's, and
/// none for the time before it.
#[test]
fn late_audio_beside_encoded_video_starts_late() {
    let fixture = fixture("beside");
    let dir = &fixture.0;
    let encodes: &[(&[&str], &str)] = &[
        (&["-c:a", "aac"], "mp4"),
        (&["-c:a", "aac"], "mkv"),
        (&["-c:a", "aac"], "flv"),
        (&["-c:a", "aac"], "m3u8"),
        (&["-c:a", "libmp3lame"], "mp4"),
        #[cfg(feature = "libopus")]
        (&["-c:a", "libopus"], "mp4"),
        #[cfg(feature = "libopus")]
        (&["-c:a", "libopus"], "mkv"),
        (&["-c:a", "aac", "-fps_mode", "passthrough"], "mp4"),
    ];
    let video = ["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=30:d=2"];
    let tone = "aevalsrc='0.9*sin(3000*t)':s=48000:d=2";
    for seconds in ["0", "0.01", "0.03", "0.5", "30"] {
        let audio = ["-itsoffset", seconds, "-f", "lavfi", "-i", tone];
        let codecs = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"];
        ffmpeg(dir, &[&video[..], &audio, &codecs, &["in.mp4"]].concat());
        for &(options, output) in encodes {
            let case = format!("{seconds} {options:?} {output}");
            let [mine, theirs] = ["mine", "theirs"].map(|name| format!("{name}.{output}"));
            let args = [&["-i", "in.mp4", "-c:v", "libx264"], options].concat();
            let result = native(dir, &[&args[..], &[&mine]].concat());
            assert!(result.status.success(), "{case}: {result:?}");
            ffmpeg(dir, &[&args[..], &[&theirs]].concat());
            let times = [&mine, &theirs].map(|file| packet_times(dir, file));
            // FFmpeg leaves out a last packet of padding where the encoder's
            // delay reaches before time 0.
            let more = usize::from(seconds == "0.03" && options[1] != "aac");
            assert_eq!(times[0].len(), times[1].len() + more, "{case}");
            // MPEG-TS states only the time of a PES packet, and FFmpeg's reader
            // can place the frames in it one frame early.
            let off = if output == "m3u8" { 0.0225 } else { 0.0015 };
            for (mine, theirs) in times[0].iter().zip(&times[1]) {
                assert!((mine - theirs).abs() < off, "{case}: {mine} {theirs}");
            }
            let heard = [&mine, &theirs].map(|file| onset(dir, file));
            assert!(heard[0].abs_diff(heard[1]) < 72, "{case}: {heard:?}");
        }
    }
}

/// Where the edit list presents nothing after the delay, the delay is all there
/// is to encode. FFmpeg writes no packets, so FLV and MP3 go to it.
#[test]
fn a_delay_without_audio_after_it_stays_silence() {
    let fixture = fixture("nothing");
    let dir = &fixture.0;
    let copy = ["-i", "both.mp4", "-c:v", "copy", "-c:a", "aac", "aac.mp4"];
    ffmpeg(dir, &copy);
    let encode = ["-i", "in.mp4", "-c:v", "libx264", "-c:a"];
    let nothing = (1000, Some(60.0));
    for edits in [
        &[(500, None), nothing][..],
        &[(400, None), (100, None), nothing],
    ] {
        edited(dir, "aac.mp4", 1, edits, "in.mp4");
        // Matroska output takes one empty edit at most.
        let outputs = ["out.mp4", "out.mkv"];
        for output in &outputs[..4 - edits.len()] {
            let result = native(dir, &[&encode[..], &["aac", output]].concat());
            assert!(result.status.success(), "{output} {edits:?}: {result:?}");
            assert!(packet_times(dir, output).len() > 20, "{output} {edits:?}");
        }
        for options in [["aac", "out.flv"], ["libmp3lame", "mp3.mp4"]] {
            let result = native(dir, &[&encode[..], &options].concat());
            let code = result.status.code();
            assert_eq!(code, Some(4), "{options:?} {edits:?}: {result:?}");
        }
    }
}

/// Where such edits fall into gaps between packets, the gaps do not move the
/// silence.
#[test]
fn silence_of_edits_in_gaps_starts_with_the_file() {
    let fixture = fixture("gaps");
    let dir = &fixture.0;
    let gap = "setts=ts=if(gte(N\\,47)\\,TS+48000\\,TS)";
    let aac = ["-i", "both.mp4", "-c:v", "copy", "-c:a", "aac", "aac.mp4"];
    ffmpeg(dir, &aac);
    let copy = ["-i", "aac.mp4", "-c", "copy", "-bsf:a", gap, "gap.mp4"];
    ffmpeg(dir, &copy);
    // The sound has no packets from 0.98 s to 1.98 s.
    let edits = [(500, None), (400, Some(1.25)), (200, Some(60.0))];
    edited(dir, "gap.mp4", 1, &edits, "in.mp4");
    let encode = ["-i", "in.mp4", "-c:v", "libx264", "-c:a", "aac", "out.mp4"];
    let result = native(dir, &encode);
    assert!(result.status.success(), "{result:?}");
    let first = packet_times(dir, "out.mp4")[0];
    assert!(first <= 0.0, "{first}");
}

/// `FFmpeg` starts this file at its video, half a second later than `CoreAV`: the
/// sound has no edit list, and with the long pause ten frames are enough for
/// `FFmpeg` to stop before it reads any.
#[test]
fn a_given_rate_beside_sound_that_is_read_late_goes_to_ffmpeg() {
    let fixture = fixture("read-late");
    let dir = &fixture.0;
    for (pause, left) in [("60", true), ("1", false)] {
        let filter = format!("setts=ts=TS+gte(N\\,40)*{pause}/TB");
        let copy = ["-c", "copy", "-bsf:v", &filter, "paused.mp4"];
        let sound = ["-itsoffset", "0.4", "-i", "both.mp4"];
        let inputs = ["-i", "both.mp4"];
        let maps = ["-map", "0:v", "-map", "1:a"];
        ffmpeg(dir, &[&inputs[..], &sound, &maps, &copy].concat());
        edited(
            dir,
            "paused.mp4",
            0,
            &[(500, None), (70_000, Some(0.0))],
            "in.mp4",
        );
        let mut bytes = std::fs::read(dir.join("in.mp4")).unwrap();
        let edits = bytes.windows(4).rposition(|name| name == b"edts").unwrap();
        bytes[edits..edits + 4].copy_from_slice(b"free");
        std::fs::write(dir.join("in.mp4"), bytes).unwrap();
        let encode = ["-i", "in.mp4", "-c:v", "libx264", "-r", "25", "-an"];
        let result = native(dir, &[&encode[..], &["out.mp4"]].concat());
        let shown = ["-show_entries", "stream=nb_frames"];
        let ffprobe = test_oracle::require().ffprobe();
        let count = |file| probe(&mut Command::new(ffprobe), dir, &shown, file);
        ffmpeg(dir, &[&encode[..], &["oracle.mp4"]].concat());
        if left {
            assert_eq!(result.status.code(), Some(4), "{result:?}");
            assert!(!dir.join("out.mp4").exists());
        } else {
            assert!(result.status.success(), "{result:?}");
            assert_eq!(count("out.mp4"), count("oracle.mp4"));
        }
    }
}

/// `-fps_mode passthrough` keeps the times of the frames, counted from the
/// start of the whole file: the same streams give the same output wherever
/// they start.
#[test]
fn passthrough_encodes_count_from_the_files_start() {
    let fixture = fixture("passthrough");
    let dir = &fixture.0;
    ffmpeg(dir, &["-i", "both.mp4", "-c", "copy", "both.mkv"]);
    let packets = |file: &str, stream: &str| {
        let shown = [
            "-select_streams",
            stream,
            "-show_entries",
            "packet=pts_time",
        ];
        let ffprobe = test_oracle::require().ffprobe();
        probe(&mut Command::new(ffprobe), dir, &shown, file)
    };
    let times = |file: &str| packets(file, "v");
    let passthrough = ["-c:v", "libx264", "-fps_mode", "passthrough"];
    let audio: [&[&str]; 3] = [&["-an"], &["-c:a", "copy"], &["-c:a", "aac"]];
    for (video, sound) in [("0", "0"), ("0.52", "0"), ("0", "0.52")] {
        for source in ["mp4", "mkv"] {
            for (file, start) in [("now", "0"), ("late", "1")] {
                let shift = ["-output_ts_offset", start];
                let inputs = ["-itsoffset", video, "-i", "both.mkv"];
                let sounds = ["-itsoffset", sound, "-i", "both.mkv"];
                let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
                let file = format!("{file}.{source}");
                ffmpeg(
                    dir,
                    &[&inputs[..], &sounds, &maps, &shift, &[&file]].concat(),
                );
            }
            for audio in audio {
                for output in ["mkv", "mp4"] {
                    // The MP4 writer copies no FLAC beside new video.
                    if audio.contains(&"copy") && output == "mp4" {
                        continue;
                    }
                    let name = format!("{video} {sound} {source} {audio:?} {output}");
                    let [now, late, theirs] =
                        ["mine-now", "mine-late", "theirs"].map(|file| format!("{file}.{output}"));
                    for (file, mine) in [("now", &now), ("late", &late)] {
                        let input = format!("{file}.{source}");
                        let args = [&["-i", &input][..], &passthrough, audio, &[mine]].concat();
                        let result = native(dir, &args);
                        assert!(result.status.success(), "{name}: {result:?}");
                    }
                    let input = format!("late.{source}");
                    ffmpeg(
                        dir,
                        &[&["-i", &input][..], &passthrough, audio, &[&theirs]].concat(),
                    );
                    assert_eq!(times(&late), times(&theirs), "{name}");
                    if audio.contains(&"copy") {
                        // The copied track has the source's tags, which can
                        // state where it ends.
                        assert_eq!(times(&now), times(&late), "{name}");
                        assert_eq!(packets(&now, "a"), packets(&late, "a"), "{name}");
                    } else {
                        let bytes = |file: &str| std::fs::read(dir.join(file)).unwrap();
                        assert!(bytes(&now) == bytes(&late), "{name}");
                    }
                }
            }
        }
    }
    // Copied AAC, whose priming comes before the first frame.
    let aac = ["-c:v", "copy", "-c:a", "aac", "-output_ts_offset", "1"];
    ffmpeg(dir, &[&["-i", "both.mkv"][..], &aac, &["aac.mp4"]].concat());
    let first = |file: &str| {
        let time = |stream| -> f64 {
            let shown = packets(file, stream);
            shown
                .lines()
                .next()
                .unwrap()
                .trim_matches(',')
                .parse()
                .unwrap()
        };
        (time("v"), time("a"))
    };
    let (video, sound) = first("aac.mp4");
    for output in ["aac-out.mp4", "aac-out.mkv"] {
        let copy = ["-c:a", "copy", output];
        success(native(
            dir,
            &[&["-i", "aac.mp4"][..], &passthrough, &copy].concat(),
        ));
        let (new_video, new_sound) = first(output);
        assert!(new_sound.abs() < 0.001, "{output}: {new_sound}");
        let moved = (new_video - new_sound) - (video - sound);
        assert!(moved.abs() < 0.0015, "{output}: {moved}");
    }
    // A video without an edit list, whose first frame comes after the sound.
    let reordered = ["-c:v", "libx264", "-bf", "2", "-c:a", "aac"];
    let input = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=1"];
    let tone = ["-f", "lavfi", "-i", "sine=r=48000:d=1"];
    ffmpeg(dir, &[&input[..], &tone, &reordered, &["b.mp4"]].concat());
    let delayed = [(50, None), (1000, Some(1024.0 / 48_000.0))];
    edited(dir, "b.mp4", 1, &delayed, "plain.mp4");
    let mut bytes = std::fs::read(dir.join("plain.mp4")).unwrap();
    let list = bytes.windows(4).position(|name| name == b"edts").unwrap();
    bytes[list..list + 4].copy_from_slice(b"free");
    std::fs::write(dir.join("plain.mp4"), bytes).unwrap();
    // Sound copied out of fragments, whose samples aren't in the movie box.
    let late = ["-itsoffset", "0.7", "-i", "b.mp4", "-c", "copy", "-copyts"];
    let flags = ["-movflags", "frag_keyframe+empty_moov+delay_moov"];
    ffmpeg(dir, &[&late[..], &flags, &["parts.mp4"]].concat());
    for (file, video) in [("plain.mp4", 0.03), ("parts.mp4", 0.7)] {
        let copy = ["-c:a", "copy", "mine.mp4"];
        let encode = [&["-i", file][..], &passthrough, &copy].concat();
        success(native(dir, &encode));
        let count = |file: &str| packets(file, "a").lines().count();
        assert_eq!(count("mine.mp4"), count(file), "{file}");
        let (new_video, new_sound) = first("mine.mp4");
        assert!((new_video - video).abs() < 0.0015, "{file}: {new_video}");
        let (video, sound) = first(file);
        let moved = (new_video - new_sound) - (video - sound);
        assert!(moved.abs() < 0.0015, "{file}: {moved}");
    }
    // A subtitle a second or more ahead doesn't set the file's start.
    std::fs::write(dir.join("s.srt"), "1\n00:00:00,000 --> 00:00:00,500\na\n").unwrap();
    for (file, start, output) in [("early.mkv", "0", "0"), ("near.mkv", "0.8", "0.7")] {
        let video = ["-itsoffset", "1.5", "-i", "both.mkv", "-itsoffset", start];
        let maps = ["-i", "s.srt", "-map", "0:v", "-map", "1", "-c", "copy"];
        ffmpeg(dir, &[&video[..], &maps, &["-copyts", file]].concat());
        let encode = [&["-i", file, "-an"][..], &passthrough, &["mine.mp4"]].concat();
        success(native(dir, &encode));
        let first: f64 = times("mine.mp4").lines().next().unwrap().parse().unwrap();
        assert!(
            (first - output.parse::<f64>().unwrap()).abs() < 0.001,
            "{file}: {first}"
        );
    }
    // Starts at both sides of 2^63 nanoseconds, and past 2^64.
    for start in ["9223372036", "9223372037", "18446744074"] {
        let shift = ["-c", "copy", "-an", "-output_ts_offset", start, "far.mp4"];
        ffmpeg(dir, &[&["-i", "both.mkv"][..], &shift].concat());
        for (file, output) in [("far.mp4", "far-out.mp4"), ("now.mp4", "now-out.mp4")] {
            let encode = [&["-i", file, "-an"][..], &passthrough, &[output]].concat();
            success(native(dir, &encode));
        }
        assert_eq!(times("far-out.mp4"), times("now-out.mp4"), "{start}");
    }
    // Encoded sound counts from a start of up to 2^64 nanoseconds.
    for (start, code) in [("18446744073", 0), ("18446744074", 4)] {
        for (offset, output) in [("1", "now-out.mp4"), (start, "far-out.mp4")] {
            let shift = ["-c", "copy", "-output_ts_offset", offset, "far.mp4"];
            ffmpeg(dir, &[&["-i", "b.mp4"][..], &shift].concat());
            let encode = [&["-i", "far.mp4"][..], &passthrough, &["-c:a", "aac"]].concat();
            std::fs::remove_file(dir.join(output)).unwrap();
            let result = native(dir, &[&encode[..], &[output]].concat());
            let expected = if offset == "1" { 0 } else { code };
            assert_eq!(result.status.code(), Some(expected), "{start}: {result:?}");
        }
        let output = |file: &str| std::fs::read(dir.join(file)).ok();
        let far = output("far-out.mp4");
        assert!(
            far == output("now-out.mp4").filter(|_| code == 0),
            "{start}"
        );
    }
    // The track's clock can't hold the start that its edit list states.
    let coarse = [
        "-video_track_timescale",
        "600",
        "-output_ts_offset",
        "0.112",
    ];
    ffmpeg(
        dir,
        &[
            &["-i", "both.mkv", "-an", "-c", "copy"][..],
            &coarse,
            &["coarse.mp4"],
        ]
        .concat(),
    );
    let args = [&["-i", "coarse.mp4"][..], &passthrough, &["coarse.mkv"]].concat();
    success(native(dir, &args));
    assert!(times("coarse.mkv").starts_with("0.000000"));
}

/// The packets of the audio show another start than its edit list.
#[test]
fn a_late_copy_to_matroska_beside_several_edits_keeps_the_tags_and_chapters() {
    let fixture = fixture("edits-tags");
    let dir = &fixture.0;
    let metadata =
        ";FFMETADATA1\ntitle=T\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2000\ntitle=c\n";
    std::fs::write(dir.join("tags.txt"), metadata).unwrap();
    let tagged = "-i both.mp4 -i tags.txt -map 0 -map_metadata 1 -c copy tagged.mp4";
    ffmpeg(dir, &tagged.split(' ').collect::<Vec<_>>());
    let later = [(2000, None), (1000, Some(0.0))];
    edited(dir, "tagged.mp4", 0, &later, "later.mp4");
    let again = [(1000, None), (500, Some(1.0)), (500, Some(0.0))];
    edited(dir, "later.mp4", 1, &again, "source.mp4");
    let copy = ["-i", "source.mp4", "-map", "0:v", "-c", "copy"];
    let result = native(dir, &[&copy[..], &["mine.mkv"]].concat());
    assert!(result.status.success(), "{result:?}");
    ffmpeg(dir, &[&copy[..], &["theirs.mkv"]].concat());
    let entries = "format=start_time:format_tags=title:chapter=start,end:chapter_tags=title";
    let read = |file: &str| {
        let mut ffprobe = Command::new(test_oracle::require().ffprobe());
        probe(&mut ffprobe, dir, &["-show_entries", entries], file)
    };
    assert_eq!(read("mine.mkv"), read("theirs.mkv"));
}

/// FFmpeg takes a movie timescale above 31 bits for 1, and every start and
/// duration in the file for seconds.
#[test]
fn copies_from_fine_clocks_have_a_movie_clock_ffmpeg_reads() {
    let fixture = fixture("clocks");
    let dir = &fixture.0;
    let made = |output: &str, options: &[&str]| {
        let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=3"];
        let sound = ["-f", "lavfi", "-i", "sine=r=44100:d=3"];
        let codecs = ["-c:v", "libx264", "-g", "12", "-c:a", "aac"];
        ffmpeg(
            dir,
            &[&picture[..], &sound, &codecs, options, &[output]].concat(),
        );
    };
    made("fine.mp4", &["-video_track_timescale", "5000000"]);
    made("plain.mp4", &[]);
    let late = ["-itsoffset", "1.5", "-i", "plain.mp4", "-c", "copy"];
    let clock = ["-movie_timescale", "441000000", "late.mp4"];
    ffmpeg(dir, &[&late[..], &clock].concat());
    // The sound starts 5 microseconds before the cut ends.
    let edge = ["-i", "plain.mp4", "-itsoffset", "0.7", "-i", "plain.mp4"];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let clocks = ["-video_track_timescale", "50003", "-movie_timescale"];
    let args = [&edge[..], &maps, &clocks, &["1000000", "edge.mp4"]].concat();
    ffmpeg(dir, &args);
    // The sound starts at a whole sample, after an odd number of them.
    let odd = [
        "-i",
        "plain.mp4",
        "-itsoffset",
        "0.700023",
        "-i",
        "plain.mp4",
    ];
    let args = [&odd[..], &maps, &clocks, &["44100", "odd.mp4"]].concat();
    ffmpeg(dir, &args);
    let list = "file 'fine.mp4'\nfile 'fine.mp4'\n";
    std::fs::write(dir.join("list.txt"), list).unwrap();
    for (input, output) in [
        (&["-i", "fine.mp4"][..], &["-to", "0.7"][..]),
        (&["-ss", "0.5", "-i", "fine.mp4"], &["-t", "0.7"]),
        (&["-f", "concat", "-i", "list.txt"], &[]),
        (&["-i", "late.mp4"], &[]),
        (&["-i", "edge.mp4"], &["-to", "0.676785"]),
        (&["-i", "odd.mp4"], &["-to", "1"]),
    ] {
        let copy = [input, output, &["-c", "copy"]].concat();
        let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
        assert!(result.status.success(), "{copy:?}: {result:?}");
        ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
        let [mine, theirs] = ["mine.mp4", "theirs.mp4"].map(|file| {
            let read = Command::new(test_oracle::require().ffprobe())
                .args(["-v", "error", "-show_entries", "stream=start_time"])
                .args(["-of", "csv=p=0", file])
                .current_dir(dir)
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&read.stderr).into_owned();
            assert_eq!(error, "", "{copy:?}: {file}");
            let starts = String::from_utf8(success(read)).unwrap();
            let starts = starts.lines().map(|start| start.parse::<f64>().unwrap());
            starts.collect::<Vec<_>>()
        });
        assert_eq!((mine.len(), theirs.len()), (2, 2), "{copy:?}");
        // FFmpeg starts the video of joined files after the audio's priming.
        for (mine, theirs) in mine.iter().zip(&theirs) {
            assert!((mine - theirs).abs() < 0.0235, "{copy:?}: {mine} {theirs}");
        }
    }
    // Its clock is half of the exact one, and it can still be copied.
    let result = native(dir, &["-i", "mine.mp4", "-c", "copy", "again.mp4"]);
    assert!(result.status.success(), "{result:?}");
}

/// The common denominator of these two clocks has 64 bits, so the cut goes to
/// FFmpeg.
#[test]
fn a_cut_past_the_arithmetic_is_refused_before_it_writes() {
    let fixture = fixture("arithmetic");
    let dir = &fixture.0;
    let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=30:d=6"];
    let sound = ["-f", "lavfi", "-i", "sine=r=44100:d=6"];
    let codecs = ["-c:v", "libx264", "-g", "24", "-c:a", "aac"];
    let clock = ["-video_track_timescale", "12800", "fine.mp4"];
    ffmpeg(dir, &[&picture[..], &sound, &codecs, &clock].concat());
    let mut file = std::fs::read(dir.join("fine.mp4")).unwrap();
    let headers = file.windows(4).enumerate();
    let headers = headers.filter(|(_, name)| *name == b"mdhd");
    let headers: Vec<_> = headers.map(|(at, _)| at + 16).collect();
    assert_eq!(headers.len(), 2);
    for (at, clock) in headers.into_iter().zip([4_294_967_291_u32, 4_294_967_279]) {
        file[at..at + 4].copy_from_slice(&clock.to_be_bytes());
    }
    std::fs::write(dir.join("fine.mp4"), file).unwrap();
    let cut = ["-i", "fine.mp4", "-ss", "0.000003", "-to", "0.000009"];
    let result = native(dir, &[&cut[..], &["-c", "copy", "mine.mp4"]].concat());
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    assert!(!dir.join("mine.mp4").exists());
}

#[test]
fn a_late_edit_list_with_several_edits_starts_after_its_empty_edits() {
    let fixture = fixture("edits");
    let dir = &fixture.0;
    let two = [(1000, None), (1000, Some(0.0)), (1000, Some(1.5))];
    edited(dir, "alone.mp4", 0, &two, "edits.mp4");
    let far = [(400, None), (600, None), (500, Some(2.0)), (500, Some(2.5))];
    edited(dir, "alone.mp4", 0, &far, "far.mp4");
    edited(
        dir,
        "both.mp4",
        1,
        &[(2000, None), two[1], two[2]],
        "track.mp4",
    );
    edited(
        dir,
        "both.mp4",
        0,
        &[(500, None), two[1], two[2]],
        "video.mp4",
    );
    // Each empty edit is rounded to the track's clock on its own: 5 ms are
    // 220.5 samples and 3 ms are 132.3.
    let clock = ["-movie_timescale", "1000"];
    ffmpeg(
        dir,
        &[
            &["-i", "alone.mp4", "-c", "copy", "-copyts"][..],
            &clock,
            &["clock.mp4"],
        ]
        .concat(),
    );
    edited(
        dir,
        "clock.mp4",
        0,
        &[(5, None), (5, None), two[1], two[2]],
        "half.mp4",
    );
    edited(
        dir,
        "clock.mp4",
        0,
        &[(3, None), (3, None), two[1]],
        "down.mp4",
    );
    // A repeated edit and a list without media, which CoreAV does not apply.
    let again = [(500, None), (500, Some(1.0)), (500, Some(0.0))];
    edited(dir, "both.mp4", 0, &again, "again.mp4");
    edited(dir, "both.mp4", 0, &[(500, None)], "empty.mp4");
    emptied(dir, "again.mp4", 0, "none.mp4");
    let result = native(
        dir,
        &[
            "-i",
            "again.mp4",
            "-vn",
            "-c:a",
            "aac",
            "-map_metadata",
            "-1",
            "again.m4a",
        ],
    );
    assert!(result.status.success(), "{result:?}");
    assert_eq!(start(dir, "again.m4a"), 0.5);
    // FFmpeg reads such a duration as negative and does not open the file. The
    // copy keeps its edits.
    let endless = [(u64::MAX, None), (3000, Some(0.0))];
    edited(dir, "both.mp4", 1, &again, "beside.mp4");
    edited(dir, "beside.mp4", 0, &endless, "endless.mp4");
    let copy = ["-i", "endless.mp4", "-map", "0:v", "-c", "copy", "kept.mp4"];
    let result = native(dir, &copy);
    assert!(result.status.success(), "{result:?}");
    let entries = [
        "-show_entries",
        "stream=start_pts,start_time:format=start_time",
    ];
    for file in [
        "edits.mp4",
        "far.mp4",
        "track.mp4",
        "video.mp4",
        "half.mp4",
        "down.mp4",
        "again.mp4",
        "empty.mp4",
    ] {
        let mine = probe(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .arg("ffprobe")
                .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback")),
            dir,
            &entries,
            file,
        );
        let theirs = probe(
            &mut Command::new(test_oracle::require().ffprobe()),
            dir,
            &entries,
            file,
        );
        assert_eq!(mine, theirs, "{file}");
    }
    // A track without samples does not set the file's start.
    let copy = ["-i", "none.mp4", "-map", "0:a", "-c", "copy", "kept.mp4"];
    let result = native(dir, &copy);
    assert!(result.status.success(), "{result:?}");
    let file = ["-show_entries", "format=start_time"];
    let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
    let mine = probe(coreav.arg("ffprobe"), dir, &file, "none.mp4");
    let mut ffprobe = Command::new(test_oracle::require().ffprobe());
    assert_eq!(mine, probe(&mut ffprobe, dir, &file, "none.mp4"));

    let result = native(
        dir,
        &["-i", "down.mp4", "-vn", "-c:a", "pcm_s16le", "down.avi"],
    );
    assert!(result.status.success(), "{result:?}");
    let whole = samples(dir, "clean.mp4");
    assert!(samples(dir, "down.avi") == whole[..2 * RATE]);
    // A limit on the input counts the audio's own samples.
    let limited = ["-t", "1", "-i", "apart.mp4", "-vn", "-map_metadata", "-1"];
    let result = native(dir, &[&limited[..], &["mine.wav"]].concat());
    assert!(result.status.success(), "{result:?}");
    ffmpeg(dir, &[&limited[..5], &["theirs.wav"]].concat());
    assert!(samples(dir, "mine.wav") == samples(dir, "theirs.wav"));
    // Edits past the end of the media leave only the delay, as silence.
    let past = [(500, None), (500, None), (1000, Some(5.0))];
    edited(dir, "alone.mp4", 0, &past, "past.mp4");
    for (options, output) in [
        (&["-c:a", "aac", "-map_metadata", "-1"][..], "m4a"),
        (&["-map_metadata", "-1"], "mp3"),
        (&["-c:a", "pcm_s16le"], "avi"),
    ] {
        let name = format!("past.{output}");
        let result = native(
            dir,
            &[&["-i", "past.mp4", "-vn"], options, &[name.as_str()]].concat(),
        );
        assert!(result.status.success(), "{output}: {result:?}");
        assert!(!samples(dir, &name).is_empty(), "{output}");
    }
    // One empty edit before such an edit is refused, however long.
    let hours = [(36_000_000, None), (1000, Some(5.0))];
    edited(dir, "clock.mp4", 0, &hours, "hours.mp4");
    // At 1 Hz the edit starts one second into the media, and the decoder
    // finds nothing to present there.
    let seconds = [(1000, None), (1000, None), (3000, Some(1.0 / RATE as f64))];
    edited(dir, "clock.mp4", 0, &seconds, "hertz.mp4");
    let mut bytes = std::fs::read(dir.join("hertz.mp4")).unwrap();
    let kind = bytes.windows(4).position(|kind| kind == b"mdhd").unwrap();
    bytes[kind + 16..kind + 20].copy_from_slice(&1u32.to_be_bytes());
    std::fs::write(dir.join("hertz.mp4"), bytes).unwrap();
    for (source, output) in [
        ("hours.mp4", "delay.m4a"),
        ("hours.mp4", "delay.mp3"),
        ("hertz.mp4", "delay.m4a"),
    ] {
        let codec: &[_] = if output == "delay.m4a" {
            &["-c:a", "aac"]
        } else {
            &[]
        };
        let args = [
            &["-i", source, "-vn"],
            codec,
            &["-map_metadata", "-1", output],
        ];
        let result = native(dir, &args.concat());
        assert_eq!(result.status.code(), Some(4), "{source}: {result:?}");
        assert!(!dir.join(output).exists(), "{source}");
    }
    let kept = [&whole[..2 * RATE], &whole[3 * RATE..5 * RATE]].concat();
    for (options, output) in [
        (&["-map_metadata", "-1"][..], "wav"),
        (&["-c:a", "pcm_s16le"], "avi"),
    ] {
        let name = format!("edits.{output}");
        let result = native(
            dir,
            &[&["-i", "edits.mp4", "-vn"], options, &[name.as_str()]].concat(),
        );
        assert!(result.status.success(), "{output}: {result:?}");
        assert!(samples(dir, &name) == kept, "{output}");
    }
    let result = native(
        dir,
        &[
            "-i",
            "edits.mp4",
            "-vn",
            "-c:a",
            "aac",
            "-map_metadata",
            "-1",
            "edits.m4a",
        ],
    );
    assert!(result.status.success(), "{result:?}");
    assert_eq!(start(dir, "edits.m4a"), 0.0);
    assert_eq!(
        probe(
            &mut Command::new(test_oracle::require().ffprobe()),
            dir,
            &["-show_entries", "stream=duration"],
            "edits.m4a"
        )
        .trim(),
        "2.000000"
    );

    // The subtitle starts this file at 0, so the video keeps its delay of
    // 977 ms, which ends between two of its ticks, and is refused. Where that
    // subtitle has the repeated edits, the packets alone do not show its
    // start, and the video is copied, with its delay.
    let text = "1\n00:00:00,000 --> 00:00:01,000\ntext\n";
    std::fs::write(dir.join("text.srt"), text).unwrap();
    let apart = ["-i", "both.mp4", "-i", "text.srt", "-map", "0", "-map", "1"];
    let codecs = ["-c", "copy", "-c:s", "mov_text"];
    ffmpeg(dir, &[&apart[..], &codecs, &clock, &["ticks.mp4"]].concat());
    let late = [(977, None), (3000, Some(0.0))];
    let twice = [(500, Some(1.0)), (500, Some(0.0))];
    let once = [(0, None), (3000, Some(0.0))];
    // The video's start does not fit 63 bits, and the audio's repeated edits
    // start more than a second after the subtitle.
    let far = [(1 << 62, None), (3000, Some(0.0))];
    edited(dir, "ticks.mp4", 0, &far, "wraps.mp4");
    let apart = [(1500, None), again[1], again[2]];
    edited(dir, "wraps.mp4", 1, &apart, "wraps.mp4");
    let copy = ["-i", "wraps.mp4", "-map", "0:v", "-c", "copy", "kept.mp4"];
    let result = native(dir, &copy);
    assert!(result.status.success(), "{result:?}");
    edited(dir, "ticks.mp4", 0, &late, "ticks.mp4");
    for (sound, subtitle, copied) in [
        (twice, once, false),
        (late, twice, true),
        (once, once, false),
    ] {
        edited(dir, "ticks.mp4", 1, &sound, "between.mp4");
        edited(dir, "between.mp4", 2, &subtitle, "between.mp4");
        let copy = [
            "-i",
            "between.mp4",
            "-map",
            "0:v",
            "-map",
            "0:v",
            "-c",
            "copy",
        ];
        let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
        assert_eq!(result.status.success(), copied, "{result:?}");
        if !copied {
            let error = String::from_utf8_lossy(&result.stderr).into_owned();
            assert!(error.contains("an exact edit delay"), "{error}");
            continue;
        }
        ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
        let [mine, theirs] = ["mine.mp4", "theirs.mp4"].map(|file| {
            let mut program = Command::new(test_oracle::require().ffprobe());
            let packets = ["-show_entries", "packet=stream_index,pts,dts,duration,size"];
            probe(&mut program, dir, &packets, file)
        });
        assert_eq!(mine, theirs);
    }

    let video = [
        "-i",
        "both.mp4",
        "-an",
        "-c",
        "copy",
        "-timecode",
        "01:00:00:00",
    ];
    ffmpeg(dir, &[&video[..], &clock, &["timecode.mp4"]].concat());
    let beside = ["-i", "timecode.mp4", "-i", "half.mp4"];
    for map in ["0:v", "1:a"] {
        let copy = ["-map", map, "-c", "copy", "beside.mp4"];
        let result = native(dir, &[&beside[..], &copy].concat());
        assert!(result.status.success(), "{map}: {result:?}");
    }
    assert_eq!(start(dir, "beside.mp4"), 0.0);

    // The first video is refused for its delay, whatever starts the second.
    edited(dir, "ticks.mp4", 1, &late, "second.mp4");
    edited(dir, "second.mp4", 2, &twice, "second.mp4");
    let inputs = ["-i", "between.mp4", "-i", "second.mp4", "-map", "0:v"];
    let copy = ["-map", "1:v", "-c", "copy", "pair.mp4"];
    let result = native(dir, &[&inputs[..], &copy].concat());
    let error = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(error.contains("an exact edit delay"), "{error}");
    // A list of files is placed by the starts their packets show.
    edited(dir, "ticks.mp4", 1, &twice, "listed.mp4");
    std::fs::write(dir.join("list.txt"), "file 'listed.mp4'\n".repeat(2)).unwrap();
    let list = ["-f", "concat", "-i", "list.txt", "-map", "0:v"];
    let result = native(dir, &[&list[..], &["-c", "copy", "list.mp4"]].concat());
    let error = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(error.contains("starts at a nonzero time"), "{error}");

    // The video starts 6/7 s late, which is less in its ticks than in the
    // microseconds of the file's start. The repeated edits of the audio start
    // the file earlier, but the copy is refused as it is without them.
    let copied = ["-i", "both.mp4", "-c", "copy", "-movie_timescale", "7"];
    let ticks = ["-video_track_timescale", "10000000", "seven.mp4"];
    ffmpeg(dir, &[&copied[..], &ticks].concat());
    edited(
        dir,
        "seven.mp4",
        0,
        &[(858, None), (3000, Some(0.0))],
        "seven.mp4",
    );
    edited(dir, "seven.mp4", 1, &again, "seven.mp4");
    let copy = ["-i", "seven.mp4", "-map", "0:v", "-c", "copy", "sixth.mp4"];
    let result = native(dir, &copy);
    let error = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(error.contains("starts before the origin"), "{error}");
    assert!(!dir.join("sixth.mp4").exists());

    // Video whose first of several edits begins inside a frame seems, from its
    // packets, to start before 0, which refuses a copy of the audio beside it.
    let source = "testsrc2=size=64x48:rate=25:duration=3";
    let reordered = ["-f", "lavfi", "-i", source, "-i", "clean.mp4"];
    let codecs = ["-c:v", "libx264", "-bf", "2", "-c:a", "copy"];
    ffmpeg(
        dir,
        &[&reordered[..], &codecs, &clock, &["order.mp4"]].concat(),
    );
    let ahead = [(1000, Some(0.1)), (1000, Some(1.5))];
    edited(dir, "order.mp4", 0, &ahead, "order.mp4");
    let copy = ["-i", "order.mp4", "-map", "0:a", "-c", "copy", "ahead.mp4"];
    let result = native(dir, &copy);
    let error = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(error.contains("this nonzero input origin"), "{error}");
    assert!(!dir.join("ahead.mp4").exists());

    // An edit that ends after its media is refused beside a late input.
    edited(dir, "clock.mp4", 0, &[(4000, Some(0.0))], "long.mp4");
    let joined = ["-i", "long.mp4", "-i", "clock.mp4"];
    let maps = ["-map", "0:a", "-map", "1:a", "-c", "copy"];
    let result = native(dir, &[&joined[..], &maps, &["joined.mp4"]].concat());
    let error = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(error.contains("beyond the copied media"), "{error}");
    assert!(!dir.join("joined.mp4").exists());

    // `ffprobe` states no such start of a fragmented movie's video.
    let fragments = "frag_keyframe+default_base_moof+delay_moov";
    ffmpeg(
        dir,
        &[
            "-i",
            "apart.mp4",
            "-c",
            "copy",
            "-movflags",
            fragments,
            "fragments.mp4",
        ],
    );
    edited(dir, "fragments.mp4", 0, &again, "unknown.mp4");
    let encode = ["-i", "unknown.mp4", "-vn", "-c:a", "aac", "unknown.m4a"];
    let result = native(dir, &encode);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.code() == Some(4) && stderr.contains("whose start is unknown"),
        "{result:?}"
    );

    let copy = ["-i", "track.mp4", "-map", "0:v", "-c", "copy"];
    let result = native(dir, &[&copy[..], &["mine.mp4"]].concat());
    assert!(result.status.success(), "{result:?}");
    ffmpeg(dir, &[&copy[..], &["theirs.mp4"]].concat());
    let packets = |file| {
        probe(
            &mut Command::new(test_oracle::require().ffprobe()),
            dir,
            &["-show_entries", "packet=pts,dts,duration,size"],
            file,
        )
    };
    assert_eq!(packets("mine.mp4"), packets("theirs.mp4"));
}

/// Writes `source` with the last packet of its track `track` `ticks` shorter,
/// and without its edit lists unless `edits`.
fn shortened(dir: &Path, source: &str, track: usize, ticks: u32, edits: bool, output: &str) {
    let mut bytes = std::fs::read(dir.join(source)).unwrap();
    let word = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += word(&bytes, moov) as usize;
    }
    let mut stts = child(&bytes, moov, b"trak", track);
    for kind in [b"mdia", b"minf", b"stbl", b"stts"] {
        stts = child(&bytes, stts, kind, 0);
    }
    let last = stts + 8 + 8 * word(&bytes, stts + 12) as usize;
    assert_eq!(word(&bytes, last), 1, "{source}: the last entry's packets");
    let duration = word(&bytes, last + 4) - ticks;
    bytes[last + 4..last + 8].copy_from_slice(&duration.to_be_bytes());
    for nth in 0..if edits { 0 } else { 2 } {
        let trak = child(&bytes, moov, b"trak", nth);
        let list = child(&bytes, trak, b"edts", 0);
        bytes[list + 4..list + 8].copy_from_slice(b"free");
    }
    std::fs::write(dir.join(output), bytes).unwrap();
}

/// An edit list that starts after the last packet's declared end, but inside
/// its samples, presents the samples from there on, as in FFmpeg.
#[test]
fn an_edit_past_the_declared_end_keeps_the_last_packet() {
    let fixture = fixture("past");
    let dir = &fixture.0;
    let tone = ["-f", "lavfi", "-i", "sine=440:r=48000:d=0.03"];
    for codec in ["aac", "libmp3lame"] {
        ffmpeg(dir, &[&tone[..], &["-c:a", codec, "whole.mp4"]].concat());
        shortened(dir, "whole.mp4", 0, 200, true, "past.mp4");
        let mut bytes = std::fs::read(dir.join("past.mp4")).unwrap();
        let list = bytes.windows(4).position(|kind| kind == b"elst").unwrap();
        let start = &mut bytes[list + 16..list + 20];
        let priming = u32::from_be_bytes((&*start).try_into().unwrap());
        // 100 samples before the end of the whole file and 100 after the end
        // of the shortened one.
        let edit = priming + 1440 - 100;
        start.copy_from_slice(&edit.to_be_bytes());
        std::fs::write(dir.join("past.mp4"), bytes).unwrap();
        let frame = if codec == "aac" { 1024 } else { 1152 };
        let expected = ((priming + 1440).next_multiple_of(frame) - edit) as usize;
        for (options, output) in [
            (&["-c:a", "aac"][..], "m4a"),
            (&["-c:a", "libmp3lame"], "mp3"),
            (&["-c:a", "pcm_s16le"], "avi"),
            (&["-c:a", "pcm_s16le", "-f", "s16le"], "raw"),
        ] {
            // Raw PCM from AAC refuses a source that starts with whole
            // packets before the edit.
            if (codec, output) == ("aac", "raw") {
                continue;
            }
            let case = format!("{codec}, {output}");
            let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
            let args = [&["-i", "past.mp4"], options].concat();
            let result = native(dir, &[&args[..], &[&mine]].concat());
            assert!(result.status.success(), "{case}: {result:?}");
            ffmpeg(dir, &[&args[..], &[&theirs]].concat());
            for file in [mine, theirs] {
                let count = if output == "raw" {
                    std::fs::read(dir.join(&file)).unwrap().len() / 2
                } else {
                    samples(dir, &file).len() / 2
                };
                assert_eq!(count, expected, "{case}: {file}");
            }
        }
    }
}

/// ISO/IEC 14496-12 8.6.1.2: the last packet lasts as long as its duration
/// says, with and without an edit list that ends later.
#[test]
fn a_short_last_packet_ends_every_output() {
    let fixture = fixture("short");
    let dir = &fixture.0;
    let video = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=25:duration=1",
    ];
    let tone = ["-f", "lavfi", "-i", "sine=440:r=48000:d=1.071"];
    let encode = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-bf", "0"];
    for codec in ["aac", "libmp3lame"] {
        let options = ["-c:a", codec, "whole.mp4"];
        ffmpeg(dir, &[&video[..], &tone, &encode, &options].concat());
        for edits in [false, true] {
            shortened(dir, "whole.mp4", 1, 0, edits, "long.mp4");
            shortened(dir, "whole.mp4", 1, 100, edits, "short.mp4");
            let declared = samples(dir, "short.mp4").len();
            assert_eq!(samples(dir, "long.mp4").len(), declared + 200);
            for (options, output) in [
                (&["-vn", "-c:a", "aac"][..], "m4a"),
                (&["-vn", "-c:a", "libmp3lame"], "mp4"),
                (&["-vn", "-c:a", "libmp3lame"], "mp3"),
                (&["-vn", "-c:a", "pcm_s16le"], "mp4"),
                (&["-vn", "-c:a", "pcm_s16le"], "avi"),
                (&["-c:v", "libx264", "-c:a", "aac"], "mp4"),
                (&["-c:v", "libx264", "-c:a", "aac"], "mkv"),
                (&["-c:v", "libx264", "-c:a", "pcm_s16le"], "mp4"),
                #[cfg(feature = "libopus")]
                (&["-vn", "-c:a", "libopus"], "mp4"),
                #[cfg(feature = "libopus")]
                (&["-vn", "-c:a", "libopus"], "ogg"),
                #[cfg(feature = "libopus")]
                (&["-c:v", "libx264", "-c:a", "libopus"], "mkv"),
            ] {
                let case = format!("{codec}, edit list {edits}, {options:?} {output}");
                let mine = format!("mine.{output}");
                let result = native(dir, &[&["-i", "short.mp4"], options, &[&mine]].concat());
                assert!(result.status.success(), "{case}: {result:?}");
                assert_eq!(samples(dir, &mine).len(), declared, "{case}");
            }
            for encoder in ["aac", "libmp3lame"] {
                let case = format!("{codec}, edit list {edits}, -ss 0.4 to {encoder}");
                let seek = ["-ss", "0.4", "-i", "short.mp4", "-c:a", encoder];
                let result = native(dir, &[&seek[..], &["mine.mp4"]].concat());
                assert!(result.status.success(), "{case}: {result:?}");
                assert_eq!(
                    samples(dir, "mine.mp4").len(),
                    declared - 2 * 19_200,
                    "{case}"
                );
            }
        }
    }
}

/// Writes `source` with Apple's gapless item (`iTunSMPB`) in its last box, the
/// movie box: `delay` samples of priming, `content` samples and the rest of
/// the audio track, plus `more`, as padding. Without `edits` no track keeps
/// its edit list.
fn tagged(dir: &Path, source: &str, [delay, content, more]: [u32; 3], edits: bool, output: &str) {
    let mut bytes = std::fs::read(dir.join(source)).unwrap();
    let word = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += word(&bytes, moov) as usize;
    }
    let tracks = bytes.windows(4).filter(|kind| kind == b"trak").count();
    let mut media = 0;
    for nth in 0..tracks {
        let trak = child(&bytes, moov, b"trak", nth);
        let mdia = child(&bytes, trak, b"mdia", 0);
        let handler = child(&bytes, mdia, b"hdlr", 0) + 16;
        if &bytes[handler..handler + 4] == b"soun" {
            media = mdia;
        }
        if !edits {
            let list = child(&bytes, trak, b"edts", 0);
            bytes[list + 4..list + 8].copy_from_slice(b"free");
        }
    }
    let user_data = child(&bytes, moov, b"udta", 0);
    bytes[user_data + 4..user_data + 8].copy_from_slice(b"free");
    let padding = word(&bytes, child(&bytes, media, b"mdhd", 0) + 24) - delay - content + more;
    let new = |kind: &[u8; 4], parts: &[&[u8]]| {
        let payload = parts.concat();
        let size = u32::try_from(payload.len() + 8).unwrap().to_be_bytes();
        [&size[..], kind, &payload].concat()
    };
    let text = format!(" 00000000 {delay:08X} {padding:08X} {content:016X}");
    let item = [
        new(b"mean", &[&[0; 4], b"com.apple.iTunes"]),
        new(b"name", &[&[0; 4], b"iTunSMPB"]),
        new(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()]),
    ];
    let list = new(b"ilst", &[&new(b"----", &[&item.concat()])]);
    let handler = new(b"hdlr", &[&[0; 8], b"mdirappl", &[0; 9]]);
    let tag = new(b"udta", &[&new(b"meta", &[&[0; 4], &handler, &list])]);
    let size = word(&bytes, moov) as usize;
    assert_eq!(moov + size, bytes.len());
    bytes.extend(&tag);
    let size = u32::try_from(size + tag.len()).unwrap().to_be_bytes();
    bytes[moov..moov + 4].copy_from_slice(&size);
    std::fs::write(dir.join(output), bytes).unwrap();
}

/// Apple's encoders can state the priming and the padding in a metadata item
/// alone. Every output leaves them out and starts where FFmpeg starts it, also
/// beside video, which keeps the audio's place.
#[test]
fn apples_priming_and_padding_are_left_out() {
    let fixture = fixture("gapless");
    let dir = &fixture.0;
    let tone = ["-f", "lavfi", "-i", "sine=440:r=48000:d=1"];
    let video = ["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=25:d=1"];
    let encode = ["-c:v", "libx264", "-bf", "0", "-c:a", "aac"];
    ffmpeg(dir, &[&tone[..], &encode, &["alone.m4a"]].concat());
    ffmpeg(dir, &[&video[..], &tone, &encode, &["both.mp4"]].concat());
    let content = 47_000;
    let copy = &["-vn", "-c:a", "copy"][..];
    let mp3 = &["-vn", "-c:a", "libmp3lame"];
    for source in ["alone.m4a", "both.mp4"] {
        tagged(dir, source, [1024, content, 0], false, "in.mp4");
        for (options, output) in [
            (copy, "mka"),
            (mp3, "mp3"),
            #[cfg(feature = "libopus")]
            (&["-vn", "-c:a", "libopus"], "opus"),
            #[cfg(feature = "libopus")]
            (&["-vn", "-c:a", "libopus"], "webm"),
        ] {
            let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
            let args = [&["-i", "in.mp4"], options].concat();
            let result = native(dir, &[&args[..], &[&mine]].concat());
            assert!(result.status.success(), "{source}, {output}: {result:?}");
            ffmpeg(dir, &[&args[..], &[&theirs]].concat());
            let count = samples(dir, &mine).len() / 2;
            assert_eq!(count, content as usize, "{source}: {mine}");
            if output == "opus" {
                // FFmpeg writes a second of Opus as one page, which can't
                // state a start. The end counts from the same place.
                let ends = [mine, theirs].map(|file| {
                    let bytes = std::fs::read(dir.join(file)).unwrap();
                    let page = bytes.windows(4).rposition(|four| four == b"OggS").unwrap();
                    u64::from_le_bytes(bytes[page + 6..page + 14].try_into().unwrap())
                });
                assert_eq!(ends[0], ends[1], "{source}, {output}");
                continue;
            }
            let count = samples(dir, &theirs).len() / 2;
            assert_eq!(count, content as usize, "{source}: {theirs}");
            let starts = [mine, theirs].map(|file| start(dir, &file));
            assert_eq!(starts[0], starts[1], "{source}, {output}");
        }
    }
    // The copied video starts at 0, and the audio 1,024 samples later.
    let args = ["-i", "in.mp4", "-c:v", "copy", "-c:a", "aac", "mine.mp4"];
    let result = native(dir, &args);
    assert!(result.status.success(), "{result:?}");
    let late = start(dir, "mine.mp4") - 1024.0 / 48_000.0;
    assert!(late.abs() < 1e-4, "{late}");
    // The item would cut the new packets once more.
    let count = samples(dir, "mine.mp4").len() / 2;
    assert_eq!(count, content as usize);
    // An encoded video keeps that place too, as in FFmpeg.
    let encode = ["-i", "in.mp4", "-c:v", "libx264", "-c:a", "aac"];
    let result = native(dir, &[&encode[..], &["mine.mkv"]].concat());
    assert!(result.status.success(), "{result:?}");
    ffmpeg(dir, &[&encode[..], &["theirs.mkv"]].concat());
    let count = samples(dir, "mine.mkv").len() / 2;
    assert_eq!(count, content as usize);
    assert_eq!(start(dir, "mine.mkv"), start(dir, "theirs.mkv"));
    // A limit beside an encoded video stays native.
    let limit = [
        "-i", "in.mp4", "-c:v", "libx264", "-c:a", "aac", "-t", "0.5",
    ];
    let result = native(dir, &[&limit[..], &["mine.mp4"]].concat());
    assert!(result.status.success(), "{result:?}");
    // An edit list decides alone. An item that doesn't add up to the track's
    // samples, or could belong to either of two tracks, says nothing.
    let twice = ["-i", "alone.m4a", "-map", "0", "-map", "0", "-c", "copy"];
    ffmpeg(dir, &[&twice[..], &["twice.m4a"]].concat());
    // CoreAV reads no ALAC, but its track counts.
    let mixed = ["-i", "alone.m4a", "-map", "0", "-map", "0", "-c", "copy"];
    let alac = ["-c:a:0", "alac", "mixed.m4a"];
    ffmpeg(dir, &[&mixed[..], &alac].concat());
    // One tick a second, and all but one tick a packet in the first packet.
    let mut slow = std::fs::read(dir.join("alone.m4a")).unwrap();
    let mdhd = slow.windows(4).position(|kind| kind == b"mdhd").unwrap();
    slow[mdhd + 16..mdhd + 20].copy_from_slice(&1u32.to_be_bytes());
    std::fs::write(dir.join("slow.m4a"), slow).unwrap();
    let mut uneven = std::fs::read(dir.join("alone.m4a")).unwrap();
    let stts = uneven.windows(4).position(|kind| kind == b"stts").unwrap();
    let words = [1u32, 49_024 - 47, 47, 1].map(u32::to_be_bytes).concat();
    assert_eq!(uneven[stts + 8..stts + 12], 2u32.to_be_bytes());
    uneven[stts + 12..stts + 28].copy_from_slice(&words);
    std::fs::write(dir.join("uneven.m4a"), uneven).unwrap();
    let opus = ["-c:a", "libopus", "-f", "mp4", "opus.m4a"];
    ffmpeg(dir, &[&tone[..], &opus].concat());
    for (source, output) in [
        ("alone.m4a", "plain.m4a"),
        ("twice.m4a", "plain2.m4a"),
        ("mixed.m4a", "plain3.m4a"),
        ("slow.m4a", "plain4.m4a"),
        ("uneven.m4a", "plain5.m4a"),
        ("opus.m4a", "plain6.m4a"),
    ] {
        let mut plain = std::fs::read(dir.join(source)).unwrap();
        while let Some(list) = plain.windows(4).rposition(|kind| kind == b"edts") {
            plain[list..list + 4].copy_from_slice(b"free");
        }
        std::fs::write(dir.join(output), plain).unwrap();
    }
    for (source, item, edits, plain, map) in [
        ("alone.m4a", [900, content, 0], true, "alone.m4a", "0:a:0"),
        ("alone.m4a", [1024, content, 5], false, "plain.m4a", "0:a:0"),
        (
            "twice.m4a",
            [1024, content, 0],
            false,
            "plain2.m4a",
            "0:a:0",
        ),
        (
            "mixed.m4a",
            [1024, content, 0],
            false,
            "plain3.m4a",
            "0:a:1",
        ),
        // The item counts samples: packets that don't last as long as their
        // frames, and codecs that Apple's item isn't written for, say nothing.
        ("slow.m4a", [48_000, 1_024, 0], false, "plain4.m4a", "0:a:0"),
        (
            "uneven.m4a",
            [48_000, 1_024, 0],
            false,
            "plain5.m4a",
            "0:a:0",
        ),
        ("opus.m4a", [47_000, 1, 0], false, "plain6.m4a", "0:a:0"),
    ] {
        tagged(dir, source, item, edits, "in.mp4");
        for (options, output) in [(copy, "mka"), (mp3, "mp3")] {
            let written = [plain, "in.mp4"].map(|input| {
                let args = [&["-i", input, "-map", map], options, &[output]].concat();
                let name = format!("mine.{output}");
                let args = [&args[..args.len() - 1], &[&name]].concat();
                let result = native(dir, &args);
                assert!(result.status.success(), "{input}, {output}: {result:?}");
                samples(dir, &name)
            });
            assert!(written[0] == written[1], "{item:?}, {output}");
        }
    }
}

/// Files as `fdkaac` and Apple's `afconvert` followed by `MP4Box` write them:
/// the priming and the padding in the metadata item alone, and the video after
/// the sound. FFmpeg would cut new packets by an item left in the output.
#[test]
fn encoded_audio_leaves_the_sources_gapless_item_out() {
    let fixture = fixture("item");
    let dir = &fixture.0;
    let video = ["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=25:d=1"];
    let streams = ["-map", "0:a", "-map", "1:v", "-c:v", "libx264"];
    let codecs = ["-bf", "0", "-c:a", "aac", "both.mp4"];
    let held = |file: &str| {
        let bytes = std::fs::read(dir.join(file)).unwrap();
        bytes.windows(8).any(|name| name == b"iTunSMPB")
    };
    let transcode = |audio: &str| {
        success(
            Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["transcode", "--force", "--encoder", "ffmpeg"])
                .args(["--audio", audio, "--ffmpeg"])
                .arg(test_oracle::require().ffmpeg())
                .args(["in.mp4", "encoded.mp4"])
                .current_dir(dir)
                .output()
                .unwrap(),
        )
    };
    for (rate, delay, padding) in [(48_000, 2048, 384), (44_100, 2112, 756)] {
        let packets = 40;
        let content = packets * 1024 - delay - padding;
        let tone = format!(
            "sine=440:r={rate}:d=2,atrim=end_sample={}",
            (packets - 1) * 1024
        );
        let tone = ["-f", "lavfi", "-i", &tone];
        ffmpeg(dir, &[&tone[..], &video, &streams, &codecs].concat());
        // Beside an edit list the item would cut the new packets as well.
        for edits in [false, true] {
            tagged(dir, "both.mp4", [delay, content, 0], edits, "in.mp4");
            let heard = if edits { (packets - 1) * 1024 } else { content };
            if !edits {
                // FFmpeg ignores the item where a video follows the sound.
                let mp3 = ["-i", "in.mp4", "-vn", "mine.mp3"];
                let result = native(dir, &mp3);
                assert!(result.status.success(), "{rate}: {result:?}");
                assert_eq!(samples(dir, "mine.mp3").len() as u32 / 2, content);
                ffmpeg(dir, &["-i", "in.mp4", "-vn", "theirs.mp3"]);
                let whole = samples(dir, "theirs.mp3").len() as u32 / 2;
                assert_eq!(whole, packets * 1024);
            }
            let copy = ["-i", "in.mp4", "-c:v", "copy", "-c:a", "aac", "mine.mp4"];
            let result = native(dir, &copy);
            assert!(result.status.success(), "{rate}, {edits}: {result:?}");
            assert!(!held("mine.mp4"), "{rate}, {edits}");
            let count = samples(dir, "mine.mp4").len() as u32 / 2;
            assert!(count >= heard, "{rate}, {edits}: {count} of {heard}");
            for audio in ["aac", "copy"] {
                transcode(audio);
                assert_eq!(held("encoded.mp4"), audio == "copy", "{rate}, {edits}");
                if audio == "aac" {
                    let count = samples(dir, "encoded.mp4").len() as u32 / 2;
                    assert!(count >= heard, "{rate}, {edits}: {count} of {heard}");
                }
            }
        }
        // The item can also stand in the sound's own track.
        let order = ["-map", "1:v", "-map", "0:a", "-c:v", "libx264"];
        ffmpeg(dir, &[&tone[..], &video, &order, &codecs].concat());
        tagged(dir, "both.mp4", [delay, content, 0], false, "in.mp4");
        let mut bytes = std::fs::read(dir.join("in.mp4")).unwrap();
        let place = |kind: &[u8]| bytes.windows(4).rposition(|four| four == kind).unwrap() - 4;
        let (trak, end) = (place(b"trak"), bytes.len());
        let size = u32::try_from(end - trak).unwrap().to_be_bytes();
        bytes[trak..trak + 4].copy_from_slice(&size);
        std::fs::write(dir.join("in.mp4"), bytes).unwrap();
        for audio in ["aac", "copy"] {
            transcode(audio);
            assert_eq!(held("encoded.mp4"), audio == "copy", "{rate}");
        }
        // A copy of all the audio keeps the item.
        let result = native(dir, &["-i", "in.mp4", "-c", "copy", "mine.mp4"]);
        assert!(result.status.success(), "{result:?}");
        assert!(held("mine.mp4"));
    }
}
