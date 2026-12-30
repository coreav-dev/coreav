//! HLS playlists and their MPEG-TS segments against the pinned FFmpeg.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The stream, times, flags and bytes of a packet.
type Packet = (u64, Value, Value, Value, Value);

impl Files {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ffmpeg-hls-{}-{name}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn make(&self, name: &str, args: &[&str]) -> String {
        let path = self.0.join(name).to_str().unwrap().to_owned();
        let output = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error"])
            .args(args)
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        path
    }

    /// A copy of `source` with two chapters, in a list and in a track.
    fn chaptered(&self, name: &str, source: &str) -> String {
        let list = self.0.join("chapters.txt");
        let chapter = |start: u32| {
            format!(
                "[CHAPTER]\nTIMEBASE=1/1\nSTART={start}\nEND={}\ntitle=c\n",
                start + 2
            )
        };
        std::fs::write(&list, format!(";FFMETADATA1\n{}{}", chapter(0), chapter(2))).unwrap();
        let inputs = ["-i", source, "-i", list.to_str().unwrap()];
        let maps = ["-map", "0", "-map_chapters", "1", "-c", "copy"];
        self.make(name, &[&inputs[..], &maps].concat())
    }

    /// H.264 with B-frames, a keyframe every 15 frames at most, and audio.
    fn encoded(&self, name: &str, picture: &str, options: &[&str]) -> String {
        let picture = format!("testsrc2=size=96x64:duration=4:{picture}");
        let sources = ["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i"];
        let sound = ["sine=sample_rate=48000:duration=8", "-fps_mode", "vfr"];
        let video = ["-c:v", "libx264", "-threads:v", "1", "-g", "15"];
        self.make(name, &[&sources[..], &sound, &video, options].concat())
    }

    /// Runs `program` in a new folder with an output `o.m3u8`.
    fn output(&self, program: Command, name: &str, source: &str, options: &[&str]) -> PathBuf {
        let mut program = program;
        let dir = self.0.join(name);
        std::fs::create_dir(&dir).unwrap();
        let output = program.current_dir(&dir).args(["-i", source]).args(options);
        let output = output.arg("o.m3u8").output().unwrap();
        assert!(output.status.success(), "{options:?}: {output:?}");
        dir
    }

    /// The folders with the outputs of the two programs, whose playlists and
    /// file names must be equal.
    fn both(&self, name: &str, source: &str, options: &[&str]) -> [PathBuf; 2] {
        let mut reference = Command::new(test_oracle::require().ffmpeg());
        reference.args(["-nostdin", "-v", "error"]);
        let ours = self.output(coreav(), &format!("{name}-ours"), source, options);
        let theirs = self.output(reference, &format!("{name}-theirs"), source, options);
        assert_eq!(playlist(&ours), playlist(&theirs), "{name} {options:?}");
        assert_eq!(names(&ours), names(&theirs), "{name} {options:?}");
        [ours, theirs]
    }
}

fn coreav() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.arg("ffmpeg").env("COREAV_FALLBACK", "none");
    command.env("COREAV_FFMPEG", test_oracle::require().ffmpeg());
    command.env("COREAV_X264", "/nonexistent/x264");
    command.env_remove("COREAV_STRICT_SAFE");
    command
}

fn playlist(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("o.m3u8")).unwrap()
}

/// The files of `dir`, in the order of their numbers.
fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let name = |entry: std::io::Result<std::fs::DirEntry>| entry.unwrap().file_name();
    let mut names: Vec<_> = entries
        .map(|entry| name(entry).into_string().unwrap())
        .collect();
    names.sort_by_key(|name| (name.len(), name.clone()));
    names
}

/// The packets of each segment.
fn segments(dir: &Path) -> Vec<Vec<Packet>> {
    let segments = names(dir)
        .into_iter()
        .filter(|name| Path::new(name).extension().is_some_and(|end| end == "ts"));
    let read = |name: String| {
        let output = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-show_data_hash", "sha256", "-show_packets"])
            .args(["-of", "json"])
            .arg(dir.join(name))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let packets = value["packets"].as_array_mut().unwrap().iter_mut();
        packets
            .map(|packet| {
                let mut take = |name: &str| packet[name].take();
                let stream = take("stream_index").as_u64().unwrap();
                let (pts, dts) = (take("pts"), take("dts"));
                (stream, pts, dts, take("flags"), take("data_hash"))
            })
            .collect()
    };
    segments.map(read).collect()
}

fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let read = |name: String| {
        let bytes = std::fs::read(dir.join(&name)).unwrap();
        (name, bytes)
    };
    names(dir).into_iter().map(read).collect()
}

/// Cuts and durations count from the first frame of either stream, and with
/// the first frame's duration; see docs/design/hls-output.md.
#[test]
fn copies_match_the_pinned_ffmpeg() {
    let files = Files::new("copies");
    let plain = files.encoded("plain.mp4", "rate=25", &[]);
    let unedited = files.encoded("unedited.mp4", "rate=25", &["-an", "-use_editlist", "0"]);
    let uneven = "rate=25,setpts='if(lt(N,20),PTS,PTS*1.7)'";
    let uneven = files.encoded("uneven.mp4", uneven, &["-g", "4"]);
    let args = ["-i", &plain, "-itsoffset", "-0.7", "-i", &plain];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let early = files.make("early.mp4", &[&args[..], &maps].concat());
    // Without a list of sync samples, every sample counts as one.
    let unlisted = files.encoded("unlisted.mp4", "rate=25", &[]);
    let mut bytes = std::fs::read(&unlisted).unwrap();
    let list = bytes.windows(4).position(|kind| kind == b"stss").unwrap();
    bytes[list..list + 4].copy_from_slice(b"free");
    std::fs::write(&unlisted, bytes).unwrap();
    let chapters = files.chaptered("chapters.mp4", &plain);
    let options: [&[&str]; 5] = [
        &[],
        &["-hls_time", "1", "-hls_list_size", "0"],
        &["-hls_time", "0", "-hls_list_size", "3"],
        &["-f", "hls", "-hls_time", "00:00:01.5", "-start_number", "9"],
        &["-an", "-hls_time", "0.5", "-hls_list_size", "1"],
    ];
    let mut most = 0;
    for (name, source) in [
        ("plain", &plain),
        ("unedited", &unedited),
        ("uneven", &uneven),
        ("early", &early),
        ("unlisted", &unlisted),
        ("chapters", &chapters),
    ] {
        for (number, options) in options.iter().enumerate() {
            let options = [&["-c", "copy"], *options].concat();
            let [ours, theirs] = files.both(&format!("{name}{number}"), source, &options);
            let (ours, theirs) = (segments(&ours), segments(&theirs));
            assert!(ours == theirs, "{name} {options:?}");
            most = most.max(ours.len());
        }
    }
    assert!(most > 9, "{most}");
}

/// The names of the service and of its provider in each segment, and what it
/// says of the streams.
fn services(dir: &Path) -> Vec<String> {
    let segments = names(dir)
        .into_iter()
        .filter(|name| Path::new(name).extension().is_some_and(|end| end == "ts"));
    let read = |name: String| {
        let output = Command::new(test_oracle::require().ffprobe())
            .args([
                "-v",
                "error",
                "-show_entries",
                "program_tags:stream_disposition",
            ])
            .args(["-of", "csv=p=0"])
            .arg(dir.join(name))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    segments.map(read).collect()
}

#[test]
fn a_title_names_the_service_of_every_segment() {
    let files = Files::new("titled");
    let marked = [
        "-metadata",
        "title=Title 제목",
        "-disposition:a:0",
        "hearing_impaired",
    ];
    let source = files.encoded("source.mp4", "rate=25", &marked);
    let copy = ("copy", &["-c", "copy", "-hls_time", "1"][..]);
    let encode = &["-an", "-g", "25", "-threads", "1", "-hls_time", "1"][..];
    let decodes = cfg!(feature = "native-h264");
    for (name, options) in [copy]
        .into_iter()
        .chain(decodes.then_some(("encode", encode)))
    {
        let [ours, theirs] = files.both(name, &source, options);
        assert!(segments(&ours) == segments(&theirs), "{name}");
        assert_eq!(services(&ours), services(&theirs), "{name}");
        let named = services(&ours);
        assert!(named.len() > 1, "{name}");
        assert!(
            named.iter().all(|line| line.contains("Title 제목")),
            "{named:?}"
        );
    }
}

/// How many pictures a decoder gets that has only this segment.
fn decoded_alone(segment: &Path) -> usize {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command.args(["-nostdin", "-v", "quiet", "-i"]).arg(segment);
    command.args(["-map", "0:v", "-fps_mode", "passthrough"]);
    let output = command.args(["-f", "framemd5", "-"]).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().filter(|line| !line.starts_with('#')).count()
}

/// Cuts are where FFmpeg has them, whatever the list of sync samples says. Its
/// own segments have no parameter sets there, and no picture on their own.
#[test]
fn each_segment_decodes_alone() {
    let files = Files::new("alone");
    let held = "nal-hrd=vbr:vbv-maxrate=500:vbv-bufsize=500:keyint=1";
    let intra = "ref=1:bframes=0:keyint=250:min-keyint=100";
    let referred = "ref=2:bframes=0:keyint=250:min-keyint=125:scenecut=80";
    let turned = "rate=25,negate=enable='gte(t,2)'";
    let encoded = |name: &str, picture: &str, params: &str| {
        files.encoded(name, picture, &["-an", "-x264-params", params])
    };
    let listing = |name: &str, params: &str, numbers: &[u32]| {
        let path = encoded(name, "rate=25", params);
        let mut bytes = std::fs::read(&path).unwrap();
        let list = bytes.windows(4).position(|kind| kind == b"stss").unwrap();
        let (count, entries) = bytes[list + 8..].split_at_mut(4);
        let old = u32::from_be_bytes((&*count).try_into().unwrap());
        assert!(numbers.len() <= old as usize, "{name}");
        count.copy_from_slice(&(numbers.len() as u32).to_be_bytes());
        for (entry, number) in entries.chunks_exact_mut(4).zip(numbers) {
            entry.copy_from_slice(&number.to_be_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        path
    };
    for (name, source, expected) in [
        ("held", encoded("held.mp4", "rate=25", held), 5),
        ("open", encoded("open.mp4", "rate=25", "open-gop=1"), 5),
        ("intra", encoded("intra.mp4", turned, intra), 2),
        ("referred", encoded("referred.mp4", turned, referred), 1),
        ("wrong", listing("wrong.mp4", "", &[1, 20, 41, 62]), 5),
        ("empty", listing("empty.mp4", "open-gop=1", &[]), 5),
    ] {
        let options = ["-c", "copy", "-hls_time", "0.9", "-hls_list_size", "0"];
        let [ours, theirs] = files.both(name, &source, &options);
        let count = names(&ours).len() - 1;
        assert_eq!(count, expected, "{name}");
        for number in 0..count {
            let pictures = decoded_alone(&ours.join(format!("o{number}.ts")));
            assert!(pictures > 0, "{name} {number}");
        }
        for (ours, theirs) in segments(&ours).iter().zip(segments(&theirs)) {
            assert!(ours[1..] == theirs[1..], "{name}");
            assert_eq!(ours[0].1, theirs[0].1, "{name}");
        }
    }
}

/// Only a command that is stopped while it moves the files can fail here. One
/// that ends before that proves nothing, but does not fail either.
#[test]
fn a_stopped_command_leaves_no_playlist_of_two_runs() {
    let files = Files::new("stopped");
    let old = files.encoded("old.mp4", "rate=25", &["-an"]);
    let new = files.encoded("new.mp4", "rate=250", &["-an", "-g", "1"]);
    let options = ["-c", "copy", "-hls_list_size", "0", "-hls_time"];
    for run in 0..5 {
        let name = format!("out{run}");
        let dir = files.output(coreav(), &name, &old, &[&options[..], &["1"]].concat());
        let before = contents(&dir);
        let mut command = coreav();
        command.current_dir(&dir).args(["-i", &new]).args(options);
        let mut child = command.args(["0", "o.m3u8"]).spawn().unwrap();
        while child.try_wait().unwrap().is_none() {
            if std::fs::read(dir.join("o0.ts")).unwrap() != before["o0.ts"] {
                child.kill().unwrap();
            }
        }
        if let Ok(list) = std::fs::read(dir.join("o.m3u8")) {
            let replaced = std::fs::read(dir.join("o0.ts")).unwrap() != before["o0.ts"];
            assert!(!replaced || list != before["o.m3u8"], "{run}");
        }
    }
}

#[test]
fn existing_files_are_replaced_together_or_not_at_all() {
    let files = Files::new("replaced");
    let source = files.encoded("source.mp4", "rate=25", &["-movflags", "+faststart"]);
    let options = ["-c", "copy", "-hls_time", "1"];
    let dir = files.output(coreav(), "out", &source, &options);
    let written = contents(&dir);
    for name in written.keys() {
        std::fs::write(dir.join(name), b"old").unwrap();
    }
    std::fs::write(dir.join("o99.ts"), b"old").unwrap();
    let run = |source: &str| -> Output {
        let mut command = coreav();
        command.current_dir(&dir).args(["-n", "-i", source]);
        command.args(options).arg("o.m3u8").output().unwrap()
    };

    // A sample past the end of the file is found after some segments.
    let whole = std::fs::read(&source).unwrap();
    let cut = files.0.join("cut.mp4");
    std::fs::write(&cut, &whole[..whole.len() * 3 / 4]).unwrap();
    let before = contents(&dir);
    let result = run(cut.to_str().unwrap());
    assert!(!result.status.success());
    assert!(contents(&dir) == before, "{result:?}");

    // An input in the place of a segment.
    std::fs::copy(&source, dir.join("o2.ts")).unwrap();
    let before = contents(&dir);
    let result = run("o2.ts");
    assert!(!result.status.success());
    assert!(contents(&dir) == before, "{result:?}");

    // The option -n does not keep them, as with FFmpeg.
    let result = run(&source);
    assert!(result.status.success(), "{result:?}");
    let mut expected = written;
    expected.insert("o99.ts".into(), b"old".into());
    assert!(contents(&dir) == expected);
}

#[test]
fn what_would_differ_is_left_to_the_fallback() {
    let files = Files::new("refused");
    let source = files.encoded("source.mp4", "rate=25", &[]);
    let long = format!("title={}", "x".repeat(247));
    let titled = files.make(
        "titled.mp4",
        &["-i", &source, "-c", "copy", "-metadata", &long],
    );
    let chaptered = files.chaptered("chaptered.mp4", &source);
    let list = files.0.join("list.txt").to_str().unwrap().to_owned();
    std::fs::write(&list, format!("file '{source}'\n")).unwrap();
    let dir = files.0.join("out");
    std::fs::create_dir(&dir).unwrap();
    let copy = |options: &[&'static str]| [&["-c", "copy"], options].concat();
    for (source, options, output) in [
        (
            &source,
            copy(&["-hls_segment_filename", "a%d.ts"]),
            "o.m3u8",
        ),
        (&source, copy(&["-hls_flags", "single_file"]), "o.m3u8"),
        (&source, copy(&["-hls_time", "-1"]), "o.m3u8"),
        (&source, copy(&["-start_number", "-1"]), "o.m3u8"),
        (&source, copy(&["-hls_list_size", "-1"]), "o.m3u8"),
        (&source, copy(&["-hls_list_size", "2147483648"]), "o.m3u8"),
        (&source, copy(&["-hls_time", "1"]), "o.ts"),
        (&source, copy(&["-ss", "1"]), "o.m3u8"),
        (&source, copy(&["-t", "1"]), "o.m3u8"),
        (&source, copy(&["-vn"]), "o.m3u8"),
        (&source, copy(&["-movflags", "+faststart"]), "o.m3u8"),
        (&source, copy(&[]), "o%d.m3u8"),
        (&source, copy(&[]), "#o.m3u8"),
        (&source, copy(&[]), "o?.m3u8"),
        (&source, copy(&[]), "file:o.m3u8"),
        (&source, copy(&["-f", "hls"]), "./o"),
        (&source, copy(&["-f", "hls"]), "../out/o"),
        (&source, copy(&["-c:a", "aac"]), "o.m3u8"),
        (&titled, copy(&[]), "o.m3u8"),
        (&chaptered, copy(&["-map", "0"]), "o.m3u8"),
        (&titled, vec!["-an"], "o.m3u8"),
        (&source, vec!["-an", "-ss", "1"], "o.m3u8"),
        (&source, vec!["-an", "-map_metadata", "-1"], "o.m3u8"),
        (&list, vec!["-an"], "o.m3u8"),
    ] {
        let mut command = coreav();
        command.current_dir(&dir);
        if source.ends_with(".txt") {
            command.args(["-f", "concat", "-safe", "0"]);
        }
        command.args(["-i", source]);
        let result = command.args(&options).arg(output).output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
    // FFmpeg leaves out the frames before the first keyframe.
    let late = ["-i", &source, "-ss", "0.3", "-an", "-c", "copy"];
    let late = [&late[..], &["-copyinkf", "-use_editlist", "0"]].concat();
    let late = files.make("late.mp4", &late);
    for (source, options) in [
        (&late, &["-hls_time", "1"][..]),
        (&source, &["-level", "bogus"]),
        (&source, &["-profile:v", "high"]),
    ] {
        let mut command = coreav();
        command.current_dir(&dir).args(["-i", source, "-c", "copy"]);
        let result = command.args(options).arg("o.m3u8").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
    for (before, codec) in [
        (&["-re"][..], ["-c", "copy"]),
        (&["-re"], ["-c:v", "libx264"]),
        (&["-f", "matroska"], ["-c", "copy"]),
    ] {
        let mut command = coreav();
        command.current_dir(&dir).args(before);
        command.args(["-i", &source, "-an"]).args(codec);
        let result = command.arg("o.m3u8").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{before:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{before:?}");
    }
}

#[cfg(feature = "native-h264")]
fn shape(dir: &Path) -> String {
    shape_of(&dir.join("o0.ts"))
}

#[cfg(feature = "native-h264")]
fn shape_of(file: &Path) -> String {
    let output = Command::new(test_oracle::require().ffprobe())
        .args(["-v", "error", "-select_streams", "v", "-show_entries"])
        .args(["stream=sample_aspect_ratio", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().next().unwrap().to_owned()
}

/// FFmpeg gives the packets of the two streams of an encode another order
/// from run to run, so each stream is compared on its own.
#[cfg(feature = "native-h264")]
#[test]
fn encodes_match_the_pinned_ffmpeg() {
    let files = Files::new("encodes");
    let lossless = ["-c:a", "flac", "-strict", "-2", "-ac", "2"];
    let source = files.encoded("source.mp4", "rate=100,setsar=10/11", &lossless);
    let held = ["-level", "3.0", "-profile:v", "baseline"];
    let options: [&[&str]; 3] = [
        &[&held[..], &["-hls_time", "1", "-hls_list_size", "0"]].concat(),
        &["-c:v", "libx264", "-c:a", "aac", "-hls_time", "1"],
        &[
            "-an",
            "-preset",
            "veryfast",
            "-profile:v",
            "main",
            "-level:v",
            "31",
        ],
    ];
    for (number, options) in options.iter().enumerate() {
        let options = [&["-threads", "1"], *options].concat();
        let [ours, theirs] = files.both(&number.to_string(), &source, &options);
        let streams = |dir: &Path, stream: u64| -> Vec<Vec<Packet>> {
            let of = |packets: Vec<Packet>| {
                let packets = packets.into_iter();
                packets.filter(|packet| packet.0 == stream).collect()
            };
            segments(dir).into_iter().map(of).collect()
        };
        let video = streams(&ours, 0);
        assert!(video == streams(&theirs, 0), "{options:?}");
        assert_eq!((video.len(), video.concat().len()), (2, 400));
        let sound = streams(&ours, 1).concat();
        assert!(sound == streams(&theirs, 1).concat(), "{options:?}");
        assert_eq!(sound.is_empty(), options.contains(&"-an"));
        assert_eq!(shape(&ours), "10:11");
    }
    // The encoder is told the rate, which the times of these frames do not show.
    for (name, rate, scale) in [
        ("slow", "1", "16384"),
        ("coarse", "1", "25"),
        ("fast", "120000/1001", "120000"),
    ] {
        let picture = format!("testsrc2=size=96x64:rate={rate}:duration=2,setsar=1");
        let encode = [
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-video_track_timescale",
            scale,
        ];
        let made = [&["-f", "lavfi", "-i", &picture], &encode[..]].concat();
        let made = files.make(&format!("{name}.mp4"), &made);
        let [ours, theirs] = files.both(name, &made, &["-threads", "1"]);
        assert!(segments(&ours) == segments(&theirs), "{name}");
    }
    // The profile holds 8-bit 4:2:0 only.
    let dir = files.0.join("refused");
    std::fs::create_dir(&dir).unwrap();
    for options in [["-profile:v", "high10"], ["-level", "7"]] {
        let mut command = coreav();
        command.current_dir(&dir).args(["-i", &source]);
        let result = command.args(options).arg("o.m3u8").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
}

/// FFmpeg gives HLS a constant frame rate, unlike MP4: the frames of a Matroska
/// file are written again in its gaps and before a late start.
#[cfg(feature = "native-h264")]
#[test]
fn encodes_of_matroska_files_fill_their_gaps() {
    let files = Files::new("gaps");
    let picture = "testsrc2=size=96x64:rate=30000/1001:duration=3";
    let gaps = "select='not(eq(mod(n,7),3))*not(between(n,20,75))'";
    let made = ["-f", "lavfi", "-i", picture, "-c:v", "libx264"];
    let even = files.make("even.mkv", &made);
    let gaps = files.make(
        "gaps.mkv",
        &[&made[..], &["-vf", gaps, "-fps_mode", "vfr"]].concat(),
    );
    let sound = ["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=3"];
    let late = [
        "-itsoffset",
        "0.5",
        "-i",
        &gaps,
        "-c:v",
        "copy",
        "-c:a",
        "aac",
    ];
    let late = files.make(
        "late.mkv",
        &[&sound[..], &late, &["-map", "1", "-map", "0"]].concat(),
    );
    // The second gap is longer than a segment.
    for (name, source, sound, frames) in [
        ("even", &even, &["-an"][..], 90),
        ("gaps", &gaps, &["-an"], 90),
        ("late", &late, &["-an"], 105),
        ("copied", &late, &["-c:a", "copy"], 105),
        ("sound", &late, &["-c:a", "aac"], 105),
    ] {
        let options = ["-threads", "1", "-hls_time", "1", "-g", "30"];
        let [ours, theirs] = files.both(name, source, &[&options, sound].concat());
        let (ours, theirs) = (segments(&ours), segments(&theirs));
        let of = |segments: &[Vec<Packet>], stream| {
            let mut kept = segments.to_vec();
            for packets in &mut kept {
                packets.retain(|packet| packet.0 == stream);
            }
            kept
        };
        assert!(of(&ours, 0) == of(&theirs, 0), "{name}");
        assert_eq!(of(&ours, 0).concat().len(), frames, "{name}");
        // The sound stands within a millisecond of FFmpeg's place, as it does
        // for a source without gaps.
        for (ours, theirs) in of(&ours, 1).iter().zip(&of(&theirs, 1)) {
            assert_eq!(ours.len(), theirs.len(), "{name}");
            for (ours, theirs) in ours.iter().zip(theirs) {
                let (ours, theirs) = (ours.1.as_u64().unwrap(), theirs.1.as_u64().unwrap());
                assert!(ours.abs_diff(theirs) < 90, "{name}: {ours} {theirs}");
            }
        }
        assert_eq!(of(&ours, 1).concat().is_empty(), sound == ["-an"]);
    }
}

/// Two gaps of 700,000 frames together pass the million frames that an output
/// takes beyond the source's, and so does one of 3,250,000, after which FFmpeg
/// leaves the frames out. All stay open.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_leaves_gaps_open_that_take_too_many_frames() {
    let files = Files::new("wide-gaps");
    let picture = "testsrc2=size=16x16:rate=50:duration=0.3";
    for (name, gaps, seconds) in [
        ("two", "(gte(N,5)+gte(N,10))*14000", 28_000),
        ("one", "gte(N,5)*65000", 65_000),
    ] {
        let gaps = format!("setpts='PTS+{gaps}/TB'");
        let args = ["-f", "lavfi", "-i", picture, "-vf", &gaps];
        let coded = ["-fps_mode", "passthrough", "-c:v", "libx264"];
        let source = files.make(&format!("{name}.mkv"), &[&args[..], &coded].concat());
        let ours = files.output(coreav(), name, &source, &["-hls_list_size", "0"]);
        let packets = segments(&ours).concat();
        assert_eq!(packets.len(), 15, "{name}");
        let time = |packet: &Packet| packet.1.as_u64().unwrap();
        let length = packets.iter().map(time).max().unwrap() - time(&packets[0]);
        assert_eq!(length / 90_000, seconds, "{name}");
    }
}

/// The ratio in an MP4 file's `pasp` box and the display size in the header
/// of its only track.
#[cfg(feature = "native-h264")]
fn mp4_shape(file: &Path) -> (Option<(u32, u32)>, [u32; 2]) {
    let bytes = std::fs::read(file).unwrap();
    let find = |kind: &[u8]| bytes.windows(4).position(|w| w == kind);
    let term = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let ratio = find(b"pasp").map(|at| (term(at + 4), term(at + 8)));
    let size = find(b"tkhd").unwrap() + 80;
    (ratio, [term(size), term(size + 4)])
}

/// The files themselves state the shape that FFmpeg's do. FFmpeg may round
/// the width in the track header up. In Matroska it takes a shape that moves
/// the width by less than half a pixel for square, and writes an unknown one.
#[cfg(feature = "native-h264")]
fn same_in_container(ours: &Path, theirs: &Path, stated: Option<&str>) {
    if ours.ends_with("o.mp4") {
        let (ours, theirs) = (mp4_shape(ours), mp4_shape(theirs));
        assert_eq!(ours.0, theirs.0);
        assert_eq!(ours.1[1], theirs.1[1]);
        assert!(ours.1[0].abs_diff(theirs.1[0]) <= 1, "{ours:?} {theirs:?}");
    } else if ours.ends_with("o.mkv") {
        let (ours, theirs) = (shape_of(ours), shape_of(theirs));
        match (theirs.as_str(), stated) {
            ("1:1", Some(stated)) => assert_eq!(ours, stated),
            (_, stated) => assert!(ours == theirs && stated.is_none(), "{ours} {theirs}"),
        }
    }
}

/// Encodes to files, of a size or unscaled, have the given shapes in their
/// H.264 streams, and FFmpeg's in the files. A scaled picture may differ by
/// rounding.
#[cfg(feature = "native-h264")]
fn in_files(name: &str, source: &str, dirs: [&Path; 2], encodes: [(Option<&str>, &str); 2]) {
    let oracle = || {
        let mut command = Command::new(test_oracle::require().ffmpeg());
        command.args(["-nostdin", "-v", "error"]);
        command
    };
    let stream = |mut program: Command, dir: &Path, options: &[&str], file: &str| {
        let encode = program.current_dir(dir).args(["-y", "-i", source]);
        let encode = encode.args(["-c:v", "libx264", "-threads", "1"]);
        let output = encode.args(options).arg(file).output().unwrap();
        assert!(output.status.success(), "{name} {file}: {output:?}");
        let stream = dir.join("stream.h264");
        let mut copy = oracle();
        copy.current_dir(dir).args(["-y", "-i", file, "-c", "copy"]);
        assert!(copy.arg(&stream).status().unwrap().success());
        (shape_of(&stream), std::fs::read(stream).unwrap())
    };
    for file in ["o.mp4", "o.mkv", "o.flv"] {
        if file == "o.flv" && source.ends_with(".mkv") {
            continue;
        }
        for (size, expected) in encodes {
            let filter = size.map(|size| format!("scale={size}"));
            let options = filter.iter().flat_map(|filter| ["-vf", filter]);
            let options: Vec<_> = options.collect();
            let ours = stream(coreav(), dirs[0], &options, file);
            let theirs = stream(oracle(), dirs[1], &options, file);
            assert_eq!(ours.0, expected, "{name} {file} {options:?}");
            assert_eq!(theirs.0, expected, "{name} {file} {options:?}");
            assert!(!options.is_empty() || ours.1 == theirs.1, "{name} {file}");
            let stated = match (name, size) {
                ("long", None) => Some("5000:4999"),
                ("resized", Some(_)) => Some(expected),
                _ => None,
            };
            let [ours, theirs] = dirs.map(|dir| dir.join(file));
            same_in_container(&ours, &theirs, stated);
        }
    }
}

/// Only the H.264 stream says how wide a pixel is in HLS. The source says it
/// in the file, in its own stream, or nowhere.
#[cfg(feature = "native-h264")]
#[test]
fn a_stream_states_the_pixel_shape_that_ffmpeg_finds() {
    let files = Files::new("shapes");
    let source =
        |name: &str, shape: &str| files.encoded(name, &format!("rate=25,setsar={shape}"), &["-an"]);
    let patched = |name: &str, shape: &str, pasp: Option<[u32; 2]>, sized: bool| {
        let path = source(name, shape);
        let mut bytes = std::fs::read(&path).unwrap();
        let find = |bytes: &[u8], kind: &[u8]| bytes.windows(4).position(|w| w == kind).unwrap();
        let at = find(&bytes, b"pasp");
        match pasp {
            Some([h, v]) => {
                bytes[at + 4..at + 8].copy_from_slice(&h.to_be_bytes());
                bytes[at + 8..at + 12].copy_from_slice(&v.to_be_bytes());
            }
            None => bytes[at..at + 4].copy_from_slice(b"free"),
        }
        if sized {
            let at = find(&bytes, b"tkhd") + 80;
            bytes[at..at + 4].copy_from_slice(&(96u32 << 16).to_be_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&(64u32 << 16).to_be_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let matroska = |name: &str, shape: &str| {
        let source = source(&format!("{name}.mp4"), shape);
        files.make(&format!("{name}.mkv"), &["-i", &source, "-c", "copy"])
    };
    for (name, source, expected, scaled) in [
        // A track header 87.27 pixels wide.
        (
            "header",
            patched("header.mp4", "10/11", None, false),
            "29:32",
            "29:16",
        ),
        (
            "stream",
            patched("stream.mp4", "4/3", None, true),
            "4:3",
            "8:3",
        ),
        (
            "unusable",
            patched("unusable.mp4", "4/3", Some([0, 1]), true),
            "4:3",
            "8:3",
        ),
        // FFmpeg shortens the terms to 4096, and ignores a shape that leaves
        // no pixel of the height.
        (
            "long",
            patched("long.mp4", "4/3", Some([5000, 4999]), false),
            "4096:4095",
            "4095:2047",
        ),
        (
            "extreme",
            patched("extreme.mp4", "4/3", Some([100_000, 3]), false),
            "N/A",
            "N/A",
        ),
        ("square", matroska("square", "1"), "1:1", "2:1"),
        ("unknown", matroska("unknown", "0"), "N/A", "N/A"),
    ] {
        let [ours, theirs] = files.both(name, &source, &["-threads", "1"]);
        assert!(segments(&ours) == segments(&theirs), "{name}");
        assert_eq!(shape(&ours), expected, "{name}");
        for (size, expected) in [("48:64", scaled), ("48:32", expected)] {
            let filter = format!("scale={size}");
            let options = ["-c:v", "libx264", "-threads", "1", "-vf", &filter];
            let name = format!("{name}-{}", &size[3..]);
            let [ours, theirs] = files.both(&name, &source, &options);
            assert_eq!(shape(&theirs), expected, "{name}");
            assert_eq!(shape(&ours), expected, "{name}");
        }
        let encodes = [(None, expected), (Some("48:64"), scaled)];
        in_files(name, &source, [&ours, &theirs], encodes);
    }
    // The height is rounded to a whole pixel, so the pixels are not quite
    // square.
    let picture = ["-f", "lavfi", "-i", "testsrc2=size=320x180:duration=1"];
    let source = files.make(
        "resized.mp4",
        &[&picture[..], &["-c:v", "libx264"]].concat(),
    );
    let dirs = ["resized-ours", "resized-theirs"].map(|name| files.0.join(name));
    for dir in &dirs {
        std::fs::create_dir(dir).unwrap();
    }
    let encodes = [(None, "1:1"), (Some("316:178"), "712:711")];
    in_files("resized", &source, [&dirs[0], &dirs[1]], encodes);
    // FFmpeg ignores a shape by the size of the output, not of the source.
    for (shape_in, scale, expected) in [
        ([100, 1], "scale=192:64", "50:1"),
        ([40, 1], "scale=48:64", "N/A"),
        ([40, 1], "scale=96:128", "80:1"),
    ] {
        let name = format!("wide-{}", expected[..2].replace('/', "-"));
        let source = patched(&format!("{name}.mp4"), "4/3", Some(shape_in), false);
        let options = ["-c:v", "libx264", "-threads", "1", "-vf", scale];
        for dir in files.both(&name, &source, &options) {
            assert_eq!(shape(&dir), expected, "{name}");
        }
    }
}

/// The encoder program is FFmpeg, which gets the pixel shape apart from the
/// pictures.
#[cfg(feature = "native-h264")]
#[test]
fn a_lossless_encode_keeps_every_picture() {
    let files = Files::new("lossless");
    let pictures = |path: &Path| {
        let output = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v", "-f", "rawvideo", "-"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    for (name, shape) in [("square", "1"), ("wide", "4/3"), ("unknown", "0")] {
        let picture = format!("rate=25,setsar={shape}");
        let encoded = files.encoded(&format!("{name}.mp4"), &picture, &["-an"]);
        let source = files.make(&format!("{name}.mkv"), &["-i", &encoded, "-c", "copy"]);
        let expected = pictures(Path::new(&source));
        assert!(!expected.is_empty());
        let output = files.0.join(format!("{name}-lossless.mp4"));
        let run = coreav()
            .args(["-i", &source, "-c:v", "libx264", "-crf", "0"])
            .arg(&output)
            .output()
            .unwrap();
        assert!(run.status.success(), "{name}: {run:?}");
        assert!(pictures(&output) == expected, "{name}");
    }
}

/// Only the HEVC stream states the shape. The encodes need the HEVC decoder,
/// which is not in the default build.
#[cfg(feature = "native-h264")]
#[test]
fn an_hevc_stream_states_the_pixel_shape() {
    let files = Files::new("hevc-shapes");
    let picture = ["-f", "lavfi", "-i", "testsrc2=size=128x96:duration=0.6"];
    let codec = ["-vf", "setsar=0", "-pix_fmt", "yuv420p", "-c:v", "libx265"];
    for (index, expected, scaled) in [
        ("1", "1:1", "16:9"),
        ("7", "20:11", "320:99"),
        ("0", "N/A", "N/A"),
    ] {
        for container in ["mkv", "mp4"] {
            let name = format!("{container}-{index}");
            let params = format!("log-level=none:sar={index}");
            let options = [&picture[..], &codec, &["-x265-params", &params]].concat();
            let source = files.make(&format!("{name}.{container}"), &options);
            assert_eq!(shape_of(Path::new(&source)), expected, "{name}");
            let mut probe = Command::new(env!("CARGO_BIN_EXE_coreav"));
            probe.args(["ffprobe", "-v", "error", "-show_entries"]);
            probe.args(["stream=sample_aspect_ratio", "-of", "csv=p=0", &source]);
            let output = probe.env("COREAV_FALLBACK", "none").output().unwrap();
            assert!(output.status.success(), "{name}: {output:?}");
            assert_eq!(output.stdout, format!("{expected}\n").as_bytes(), "{name}");
            if cfg!(feature = "native-hevc") {
                let dirs = ["ours", "theirs"].map(|side| files.0.join(format!("{name}-{side}")));
                for dir in &dirs {
                    std::fs::create_dir(dir).unwrap();
                }
                let encodes = [(None, expected), (Some("48:64"), scaled)];
                in_files(&name, &source, [&dirs[0], &dirs[1]], encodes);
            }
        }
    }
}

/// The shell keeps its process ID, which the temporary name has, for `coreav`.
#[cfg(feature = "native-h264")]
#[test]
fn a_file_with_the_temporary_name_of_an_encode_is_kept() {
    let files = Files::new("temporary");
    let source = files.encoded("source.mp4", "rate=25", &["-an"]);
    let dir = files.0.join("out");
    std::fs::create_dir(&dir).unwrap();
    let script = "echo kept > .o.m3u8.coreav-$$-mp4.part; exec \"$0\" ffmpeg -i \"$1\" o.m3u8";
    let mut command = Command::new("sh");
    command.current_dir(&dir).args(["-c", script]);
    command.args([env!("CARGO_BIN_EXE_coreav"), &source]);
    command.env("COREAV_FALLBACK", "none");
    command.env("COREAV_FFMPEG", test_oracle::require().ffmpeg());
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let left = contents(&dir);
    assert_eq!(left.len(), 1, "{:?}", left.keys());
    assert!(left.values().all(|bytes| bytes == b"kept\n"), "{output:?}");
}
