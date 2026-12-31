//! Command-level Matroska output checked with the pinned black-box oracle.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use covers::{compressed, covered, png, run, streams_and_data};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../coreav-mkv/tests/common/mod.rs"]
mod mkv;

#[path = "support/covers.rs"]
mod covers;

fn tools() -> Option<(PathBuf, PathBuf)> {
    let pair = test_oracle::require();
    Some((pair.ffmpeg().to_path_buf(), pair.ffprobe().to_path_buf()))
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ffmpeg-matroska-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(ffmpeg: &Path, path: &Path, video: &str, audio: &str) {
    run(Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=32x32:r=25:d=0.24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.24",
            "-c:v",
            video,
            "-threads:v",
            "1",
            "-c:a",
            audio,
            "-y",
        ])
        .arg(path));
}

fn core(
    input: &Path,
    output: &Path,
    args: &[&str],
    ffmpeg: &Path,
    strict: bool,
) -> std::process::Output {
    let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffmpeg")
        .arg("-i")
        .arg(input)
        .args(args)
        .arg(output)
        .env("COREAV_FFMPEG", ffmpeg)
        .env("COREAV_STRICT_SAFE", if strict { "1" } else { "0" })
        .env("COREAV_FALLBACK", "off")
        .output()
        .unwrap();
    if std::env::var_os("COREAV_TEST_MUTATE_MATROSKA").is_some()
        && output.extension().is_none_or(|s| s != "mp4")
        && output.file_name().is_none_or(|s| s != "explicit.mkv")
    {
        if result.status.success() {
            let mut bytes = std::fs::read(output).unwrap();
            let segment = coreav_mkv::probe(
                coreav_mkv::SliceSource::new(&bytes),
                &coreav_mkv::Limits::default(),
                &coreav_mkv::Allowlist::any(),
            )
            .unwrap();
            let packet = segment
                .packets(
                    coreav_mkv::SliceSource::new(&bytes),
                    &coreav_mkv::Limits::default(),
                )
                .next()
                .unwrap()
                .unwrap();
            bytes[packet.offset as usize] ^= 1;
            std::fs::write(output, bytes).unwrap();
        } else {
            std::fs::write(output, b"unexpected output").unwrap();
        }
    }
    result
}

fn payloads(ffprobe: &Path, path: &Path) -> std::collections::BTreeMap<u64, Vec<String>> {
    let value: Value = serde_json::from_slice(&run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=stream_index,data_hash:packet_side_data=",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap();
    let mut tracks = std::collections::BTreeMap::<u64, Vec<String>>::new();
    for packet in value["packets"].as_array().unwrap() {
        tracks
            .entry(packet["stream_index"].as_u64().unwrap())
            .or_default()
            .push(packet["data_hash"].as_str().unwrap().to_owned());
    }
    tracks
}

fn success(result: std::process::Output) {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stdout.is_empty());
    assert!(
        result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn decoded(ffmpeg: &Path, path: &Path, audio: bool) -> Vec<u8> {
    let mut command = Command::new(ffmpeg);
    command
        .args(["-v", "error"])
        .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
        .arg("-i")
        .arg(path);
    if audio {
        command.args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "-"]);
    } else {
        command.args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "-",
        ]);
    }
    run(&mut command)
}

fn fields(ffprobe: &Path, path: &Path) -> Value {
    serde_json::from_slice(&run(Command::new(ffprobe).args(["-v","error","-show_entries","stream=codec_name,codec_type,width,height,pix_fmt,sample_aspect_ratio,sample_fmt,sample_rate,channels,channel_layout,bits_per_raw_sample,extradata_size,time_base,r_frame_rate,color_range,color_space,color_transfer,color_primaries,chroma_location,field_order","-of","json"]).arg(path))).unwrap()
}

fn packets(ffprobe: &Path, path: &Path) -> Vec<String> {
    let bytes = run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,pts_time,duration_time,flags",
            "-of",
            "compact",
        ])
        .arg(path));
    let mut rows: Vec<_> = String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    rows.sort();
    rows
}

fn equivalent(ffmpeg: &Path, ffprobe: &Path, actual: &Path, expected: &Path, audio: bool) {
    assert_eq!(
        fields(ffprobe, actual),
        fields(ffprobe, expected),
        "stream fields"
    );
    assert_eq!(
        packets(ffprobe, actual),
        packets(ffprobe, expected),
        "packet fields"
    );
    assert_eq!(
        decoded(ffmpeg, actual, false),
        decoded(ffmpeg, expected, false),
        "decoded video"
    );
    if audio {
        assert_eq!(
            decoded(ffmpeg, actual, true),
            decoded(ffmpeg, expected, true),
            "decoded audio"
        );
    }
}

#[test]
fn copy_to_matroska_and_webm_matches_the_oracle() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("copy");
    for (name, video, audio, extension) in [
        ("iso-aac", "libx264", "aac", "mp4"),
        ("mkv-aac", "libx264", "aac", "mkv"),
        ("mkv-opus", "libx264", "libopus", "mkv"),
        ("webm", "libvpx-vp9", "libopus", "webm"),
    ] {
        let input = dir.join(format!("{name}.{extension}"));
        fixture(&ffmpeg, &input, video, audio);
        let output_extension = if extension == "webm" { "webm" } else { "mkv" };
        let actual = dir.join(format!("{name}-actual.{output_extension}"));
        let expected = dir.join(format!("{name}-expected.{output_extension}"));
        success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&expected));
        equivalent(&ffmpeg, &ffprobe, &actual, &expected, true);
        assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &expected));
    }
}

/// The tags of the file and of each stream, without those that name the
/// program or, where CoreAV counts an AAC delay once, the track's end.
fn tags(ffprobe: &Path, path: &Path) -> Vec<std::collections::BTreeMap<String, Value>> {
    let value: Value = serde_json::from_slice(&run(Command::new(ffprobe)
        .args(["-v", "error", "-show_entries"])
        .args(["format_tags:stream=codec_type:stream_tags", "-of", "json"])
        .arg(path)))
    .unwrap();
    let streams = value["streams"].as_array().unwrap();
    std::iter::once(&value["format"])
        .chain(streams)
        .map(|section| {
            let tags = section["tags"].as_object().into_iter().flatten();
            tags.filter(|(key, _)| !["encoder", "ENCODER", "DURATION"].contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .collect()
}

#[test]
fn a_copy_to_matroska_keeps_the_source_tags_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("tags");
    let lyrics = "l".repeat(3 << 19);
    let metadata = dir.join("tags.txt");
    std::fs::write(
        &metadata,
        format!(";FFMETADATA1\ntitle=Name\nartist=A\ncomment-deu=C\ntoken-xyz=X\ntrack=3/7\nlyrics={lyrics}\n"),
    )
    .unwrap();
    for source in ["mp4", "mkv", "mov"] {
        let input = dir.join(format!("in.{source}"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
            .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map", "1", "-map", "1", "-map_metadata", "2"])
            .args(["-c:v", "libx264", "-c:a", "aac"])
            .args(["-metadata:s:v", "title=Picture"])
            .args(["-metadata:s:a:0", "title=First"])
            .args(["-metadata:s:a:0", "language=kor"])
            .args(["-metadata:s:a:1", "language=fre"])
            .args(["-metadata", "creation_time=2026-01-02T03:04:05Z"])
            .args(["-metadata:s:a:0", "creation_time=2026-01-02T03:04:05Z"])
            .arg("-y")
            .arg(&input));
        for (name, args) in [
            ("default", &["-c", "copy"][..]),
            ("audio", &["-vn", "-c", "copy"]),
            ("all", &["-map", "0", "-c", "copy"]),
            ("swap", &["-map", "0:a:1", "-map", "0:v", "-c", "copy"]),
        ] {
            let actual = dir.join(format!("{source}-{name}.mkv"));
            let expected = dir.join(format!("{source}-{name}-expected.mkv"));
            success(core(&input, &actual, args, &ffmpeg, true));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&input)
                .args(args)
                .arg(&expected));
            let kept = tags(&ffprobe, &actual);
            assert_eq!(kept, tags(&ffprobe, &expected), "{source} {name}");
            assert_eq!(kept[0]["title"], "Name", "{source} {name}");
            // FFmpeg writes no lyrics into MOV.
            let long = kept[0].get("LYRICS").is_some_and(|text| *text == lyrics);
            assert_eq!(long, source != "mov", "{source} {name}");
        }
    }
}

/// A cut that copies packets in decode order ends without some of its last B
/// pictures, so the frames it shows have a gap that its decode times lack. A
/// gap in the recording itself is no missing picture: the last packet lasts
/// longer, or frames follow the gap that are shown before the next decode time.
#[test]
fn a_copy_of_a_cut_to_matroska_states_the_rate_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("cut-rate");
    let [cut, mine, theirs] = ["cut.mp4", "mine.mkv", "theirs.mkv"].map(|file| dir.join(file));
    let read = |entries: &str, file: &Path| {
        let mut probe = Command::new(&ffprobe);
        probe.args(["-v", "error", "-of", "csv=p=0", "-show_entries", entries]);
        String::from_utf8(run(probe.arg(file))).unwrap()
    };
    // The last frame half a frame late, which no gap explains.
    let off = "setts=pts='PTS+if(eq(N,17),1500,0)'";
    // Every frame from the ninth on a frame late, with even decode times.
    let early = "setts=pts='PTS+if(gte(N,9),3000,0)'";
    // Two frames shown at once behind the gap.
    let twice = "setts=pts='PTS+if(eq(N,16),15000,0)':dts=DTS-6000";
    // A screen recorder's frames, on the places of 30 a second.
    let dropped = "60,select='not(eq(n,2)+eq(n,3))'";
    let recorder = "30,select='lt(mod(n,13),5)+eq(mod(n,13),8)'";
    for (rate, clock, frames, times, stated) in [
        ("30", "15360", 18, "null", Some(33_333_333)),
        ("24000/1001", "90000", 18, "null", Some(41_708_641)),
        ("60", "1000", 18, "null", Some(16_666_666)),
        ("240", "90000", 18, "null", Some(4_166_666)),
        ("30", "90000", 18, off, None),
        ("30", "90000", 18, early, None),
        ("30", "90000", 18, twice, None),
        (recorder, "1000", 6, "null", None),
        (dropped, "15360", 3, "null", None),
        // In milliseconds, no frame is off the grid of a step this short,
        // whether it is an even number of nanoseconds or an odd one.
        ("500", "90000", 18, "null", None),
        (
            "900",
            "90000",
            18,
            "setts=pts='PTS+if(eq(N,17),40,0)'",
            None,
        ),
    ] {
        let name = format!("{rate}, {clock}, {times}");
        let source = dir.join("in.mp4");
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=s=64x48:r={rate}"))
            .args(["-frames:v", "40", "-fps_mode", "vfr"])
            .args(["-enc_time_base", &format!("1/{clock}")])
            .args(["-c:v", "libx264", "-x264-params"])
            .args(["bframes=3:b-adapt=0:b-pyramid=none", "-bsf:v", times])
            .args(["-video_track_timescale", clock])
            .arg(&source));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&source)
            .args(["-c", "copy", "-frames:v", &frames.to_string()])
            .args(["-video_track_timescale", clock])
            .arg(&cut));
        let mut shown: Vec<i64> = read("packet=pts", &cut)
            .lines()
            .map(|pts| pts.trim_end_matches(',').parse().unwrap())
            .collect();
        shown.sort_unstable();
        let steps: Vec<_> = shown.windows(2).map(|pair| pair[1] - pair[0]).collect();
        let (least, most) = (steps.iter().min().unwrap(), steps.iter().max().unwrap());
        assert!(2 * most > 3 * least, "{name}: {steps:?}");
        success(core(&cut, &mine, &["-y", "-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&cut)
            .args(["-c", "copy"])
            .arg(&theirs));
        let bytes = std::fs::read(&mine).unwrap();
        let limits = coreav_mkv::Limits::default();
        let source = coreav_mkv::SliceSource::new(&bytes);
        let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
        assert_eq!(segment.tracks[0].default_duration, stated, "{name}");
        let entries = match stated {
            Some(_) => "stream=avg_frame_rate:packet=pts,duration",
            None => "packet=pts",
        };
        assert_eq!(read(entries, &mine), read(entries, &theirs), "{name}");
    }
}

/// A Matroska file whose tags have a place in MP4, with `audio` as its sound.
fn tagged(ffmpeg: &Path, dir: &Path, audio: &str) -> PathBuf {
    let metadata = dir.join("tags.txt");
    let lyrics = "l".repeat(3 << 19);
    let texts = "title=Name\nartist=A\nalbum_artist=B\nalbum=C\ncomposer=D\ndate=2024-05-06\n\
        comment=E\ngenre=F\ncopyright=G\ngrouping=H\ndescription=I\nsynopsis=J\nshow=K\n\
        episode_id=L\nnetwork=M\nkeywords=N\n";
    let numbers = "track=3/7\ndisc=1/2\nepisode_sort=5\nseason_number=2\nmedia_type=10\n\
        hd_video=1\ngapless_playback=1\ncompilation=1\nlocation=+37.5-126.9/\n";
    let others = "mood=none\ncomment-deu=none\nBPS=1\nencoder=old\n";
    std::fs::write(
        &metadata,
        format!(";FFMETADATA1\n{texts}{numbers}{others}lyrics={lyrics}\n"),
    )
    .unwrap();
    let input = dir.join("in.mkv");
    run(Command::new(ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
        .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
        .arg(&metadata)
        .args(["-map", "0", "-map", "1", "-map_metadata", "2"])
        .args(["-c:v", "libx264", "-bf", "0", "-c:a", audio])
        .args(["-metadata:s:v", "title=Picture"])
        .args(["-metadata:s:a", "title=First"])
        .args(["-metadata:s:a", "language=kor"])
        .args(["-metadata:s:a", "handler_name=Sound"])
        .arg(&input));
    input
}

/// The `encoder` of the first stream.
fn encoder(ffprobe: &Path, path: &Path) -> String {
    let read = run(Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream_tags=encoder", "-of", "csv=p=0"])
        .arg(path));
    String::from_utf8(read).unwrap().trim().to_owned()
}

#[test]
fn a_copy_to_mp4_keeps_the_tags_of_a_matroska_file_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("mp4-tags");
    let input = tagged(&ffmpeg, &dir, "libopus");
    for (name, args) in [
        ("default", &["-c", "copy"][..]),
        ("video", &["-an", "-c", "copy"]),
        ("audio", &["-vn", "-c", "copy"]),
        ("swap", &["-map", "0:a", "-map", "0:v", "-c", "copy"]),
        ("twice", &["-map", "0:v", "-map", "0:v", "-c", "copy"]),
    ] {
        let actual = dir.join(format!("{name}.mp4"));
        let expected = dir.join(format!("{name}-expected.mp4"));
        success(core(&input, &actual, args, &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(args)
            .arg(&expected));
        let kept = tags(&ffprobe, &actual);
        assert_eq!(kept, tags(&ffprobe, &expected), "{name}");
        assert_eq!(kept[0]["title"], "Name", "{name}");
        assert_eq!(kept[0]["lyrics"].as_str().unwrap().len(), 3 << 19, "{name}");
        let encoders = [&actual, &expected].map(|path| encoder(&ffprobe, path));
        assert_eq!(encoders[0], encoders[1], "{name}");
        assert_eq!(encoders[0].contains("libx264"), name != "audio", "{name}");
    }
}

/// An encoded stream does not name the encoder of its source.
#[cfg(all(feature = "native-h264", feature = "aac"))]
#[test]
fn an_encode_to_mp4_keeps_the_tags_of_a_matroska_file_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("mp4-encode-tags");
    let input = tagged(&ffmpeg, &dir, "aac");
    for (name, args) in [
        ("copy", &["-c:a", "copy"][..]),
        ("aac", &["-c:a", "aac"]),
        ("video", &["-an"]),
        ("cut", &["-c:a", "aac", "-t", "0.5"]),
    ] {
        let args = [&["-c:v", "libx264", "-preset", "ultrafast"], args].concat();
        let actual = dir.join(format!("{name}.mp4"));
        let expected = dir.join(format!("{name}-expected.mp4"));
        success(core(&input, &actual, &args, &ffmpeg, false));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(&args)
            .arg(&expected));
        let kept = tags(&ffprobe, &actual);
        assert_eq!(kept, tags(&ffprobe, &expected), "{name}");
        assert_eq!(kept[0]["title"], "Name", "{name}");
        assert_eq!(kept[1]["name"], "Picture", "{name}");
        assert_eq!(encoder(&ffprobe, &actual), "", "{name}");
    }
}

/// FFmpeg loses the name of an MP4 file's track, and writes none in M4A.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_of_the_sound_alone_keeps_the_tags_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("sound-tags");
    let mkv = tagged(&ffmpeg, &dir, "flac");
    let mp4 = dir.join("in.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&mkv)
        .args(["-c", "copy", "-strict", "-2"])
        .arg(&mp4));
    for input in [&mkv, &mp4] {
        for (codec, extension) in [
            ("aac", "m4a"),
            ("aac", "mp4"),
            ("libmp3lame", "mp4"),
            ("libopus", "mp4"),
        ] {
            if codec == "libopus" && !cfg!(feature = "libopus") {
                continue;
            }
            let name = format!("{codec}-{}", input.extension().unwrap().display());
            let actual = dir.join(format!("{name}.{extension}"));
            let expected = dir.join(format!("{name}-expected.{extension}"));
            let args = ["-vn", "-c:a", codec];
            success(core(input, &actual, &args, &ffmpeg, false));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(input)
                .args(args)
                .arg(&expected));
            let [kept, wanted] = [&actual, &expected].map(|path| {
                let mut tags = tags(&ffprobe, path);
                (tags[1].remove("name"), tags)
            });
            assert_eq!(kept.1, wanted.1, "{name}.{extension}");
            assert_eq!(kept.0, Some("First".into()), "{name}.{extension}");
            assert_eq!(kept.1[0]["title"], "Name", "{name}.{extension}");
            assert_eq!(kept.1[1]["language"], "kor", "{name}.{extension}");
        }
        let bare = dir.join("bare.m4a");
        let args = ["-y", "-vn", "-c:a", "aac", "-map_metadata", "-1"];
        success(core(input, &bare, &args, &ffmpeg, false));
        let bare = tags(&ffprobe, &bare);
        assert!(!bare[0].contains_key("title"), "{bare:?}");
        assert!(!bare[1].contains_key("name"), "{bare:?}");
        assert_eq!(bare[1]["language"], "und");
    }
}

/// An MP4 source's language is written as it is stored, a Matroska source's as an
/// ISO 639-2/T code.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_of_the_sound_alone_keeps_the_language() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("sound-language");
    for (extension, language) in [("mp4", "ger"), ("mkv", "deu")] {
        let input = dir.join("in").with_extension(extension);
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=r=48000:d=1"])
            .args(["-metadata:s:a", "language=ger", "-c:a", "flac"])
            .args(["-strict", "-2"])
            .arg(&input));
        let output = dir.join(extension).with_extension("m4a");
        success(core(&input, &output, &["-c:a", "aac"], &ffmpeg, false));
        assert_eq!(tags(&ffprobe, &output)[1]["language"], language);
    }
}

/// The titles of chapters count, and the source's encoder, which is not in the
/// output, does not.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_of_the_sound_alone_counts_the_texts_of_its_output() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("sound-texts");
    let (metadata, input) = (dir.join("tags.txt"), dir.join("in.mkv"));
    let chapter = "[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=500\ntitle=Caf~\n";
    let literal = "[CHAPTER]\nTIMEBASE=1/1000\nSTART=500\nEND=900\ntitle=C \u{fffd}\n";
    std::fs::write(&metadata, format!(";FFMETADATA1\n{chapter}{literal}")).unwrap();
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=r=48000:d=1", "-i"])
        .arg(&metadata)
        .args(["-map", "0", "-map_chapters", "1", "-c:a", "flac"])
        .args(["-fflags", "+bitexact"])
        .arg(&input));
    let mut bytes = std::fs::read(&input).unwrap();
    while let Some(at) = bytes.windows(4).position(|text| text == b"Lavf") {
        bytes[at..at + 4].copy_from_slice(b"Caf\xfe");
    }
    std::fs::write(&input, bytes).unwrap();
    break_utf8(&input);
    for (codec, extension) in [("libmp3lame", "mp3"), ("aac", "m4a")] {
        let output = dir.join("out").with_extension(extension);
        let result = core(&input, &output, &["-c:a", codec], &ffmpeg, false);
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{extension}: {said}");
        assert!(said.contains("1 text has"), "{extension}: {said}");
    }
}

/// Bytes that are not UTF-8, and a track's name that no reader gives back.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_of_the_sound_alone_warns_of_tags_it_changes_or_leaves_out() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("sound-warnings");
    let metadata = dir.join("tags.txt");
    let input = dir.join("in.mkv");
    let name = "n".repeat(28_270);
    std::fs::write(
        &metadata,
        format!(";FFMETADATA1\ntitle=A \u{fffd}\nartist=Caf~\n[STREAM]\ntitle={name}\n"),
    )
    .unwrap();
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=r=48000:d=1", "-i"])
        .arg(&metadata)
        .args(["-map", "0", "-map_metadata", "1"])
        .args(["-map_metadata:s:a", "1:s:0", "-c:a", "flac"])
        .arg(&input));
    break_utf8(&input);
    let replaced = "1 text has the character U+FFFD";
    let missing = "some tags are not in the output";
    for (codec, extension, warnings) in [
        ("aac", "m4a", &[replaced, missing][..]),
        ("libmp3lame", "mp4", &[replaced, missing]),
        ("libmp3lame", "mp3", &[replaced]),
        ("libopus", "ogg", &[replaced]),
    ] {
        if codec == "libopus" && !cfg!(feature = "libopus") {
            continue;
        }
        let output = dir.join(format!("{codec}.{extension}"));
        for quiet in [false, true] {
            let level = if quiet { "error" } else { "warning" };
            let args = ["-y", "-v", level, "-c:a", codec];
            let result = core(&input, &output, &args, &ffmpeg, false);
            let said = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{extension}: {said}");
            let warnings = if quiet { &[][..] } else { warnings };
            assert_eq!(said.lines().count(), warnings.len(), "{extension}: {said}");
            assert!(warnings.iter().all(|text| said.contains(text)), "{said}");
        }
    }
}

/// Tags of every kind of source count when bytes of them were replaced.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_of_the_sound_alone_counts_the_replaced_tags_of_its_source() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("sound-replaced");
    let metadata = dir.join("tags.txt");
    let long = format!("artist=Caf~\nlyrics={}", "x".repeat(5 << 18));
    for (extension, tags, count) in [
        ("mp4", "title=Caf~", 1),
        ("mp4", "title=C \u{fffd}", 0),
        ("mkv", "mood=Caf~", 1),
        // Matroska stores the name in upper case, and the language by itself.
        ("mkv", "caf~-eng=x", 1),
        ("mkv", "caf\u{fffd}-eng=x", 0),
        ("mkv", &long, 1),
    ] {
        std::fs::write(&metadata, format!(";FFMETADATA1\n{tags}\n")).unwrap();
        let input = dir.join("in").with_extension(extension);
        run(Command::new(&ffmpeg)
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .args(["sine=r=48000:d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map_metadata", "1", "-c:a", "flac"])
            .args(["-strict", "-2"])
            .arg(&input));
        let mut bytes = std::fs::read(&input).unwrap();
        for place in 0..bytes.len() - 4 {
            if bytes[place..place + 4].eq_ignore_ascii_case(b"caf~") {
                bytes[place + 3] = 0xe9;
            }
        }
        std::fs::write(&input, bytes).unwrap();
        let output = dir.join("out.mp3");
        let result = core(
            &input,
            &output,
            &["-y", "-c:a", "libmp3lame"],
            &ffmpeg,
            false,
        );
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{tags:.20}: {said}");
        assert_eq!(said.lines().count(), count, "{tags:.20}: {said}");
        let counted = said.matches("1 text has the character U+FFFD").count();
        assert_eq!(counted, count, "{tags:.20}: {said}");
    }
}

/// A copy states the duration of evenly spaced frames, also where the source's
/// clock can't hold it, and none for frames that are not evenly spaced.
#[test]
fn a_copy_to_matroska_states_the_rate_of_even_frames_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("rate");
    // Frames after a gap, one frame half a millisecond late, one frame shown
    // late, two frames shown at once, a last frame twice as long, every other
    // frame a tick late, half of the frames a tick longer, and a first frame
    // decoded a millisecond early, as in copies of clips from Apple's encoder.
    let gap = "setts=ts='TS+if(gt(N,20),1800,0)'";
    let late = "setts=ts='TS+if(eq(N,10),45,0)'";
    let shown = "setts=pts='PTS+if(eq(N,10),900,0)'";
    let twice = "setts=pts='PTS+if(eq(N,10),3000,0)'";
    let last = "setts=duration='DURATION*if(eq(N,29),2,1)'";
    let uneven = "setts=ts='TS+mod(N,2)'";
    let slower = "setts=ts='TS+min(N,15)'";
    let early = "setts=dts='DTS-if(eq(N,0),16,0)'";
    for (rate, clock, frames, times, reordered, stated) in [
        ("30", "15360", 30, "null", "0", Some(33_333_333)),
        ("30", "15360", 30, "null", "2", Some(33_333_333)),
        ("25", "90000", 30, "null", "2", Some(40_000_000)),
        ("60000/1001", "60000", 30, "null", "0", Some(16_683_333)),
        // 3,753 or 3,754 ticks: 150,150 in 40 frames, 153,904 in 41.
        ("24000/1001", "90000", 40, "null", "0", Some(41_708_333)),
        ("24000/1001", "90000", 41, "null", "0", Some(41_708_401)),
        ("30", "1000", 30, "null", "0", Some(33_333_333)),
        ("60", "1000", 30, "null", "0", Some(16_666_666)),
        // Fewer than ten ticks a frame.
        ("120", "1000", 30, "null", "0", None),
        ("25", "1000", 30, uneven, "0", None),
        ("25", "1000", 29, uneven, "0", None),
        ("25", "90000", 30, uneven, "0", Some(40_000_000)),
        ("25", "90000", 30, slower, "0", Some(40_000_000)),
        ("25", "16000", 30, early, "2", Some(40_000_000)),
        ("30", "90000", 30, gap, "0", None),
        ("30", "90000", 30, late, "0", None),
        ("30", "90000", 30, shown, "0", None),
        ("30", "90000", 30, twice, "0", None),
        ("30", "90000", 30, last, "0", Some(33_333_333)),
        ("30", "15360", 1, "null", "0", None),
    ] {
        let name = format!("{rate}, {clock}, {frames}, {times}, {reordered}");
        let input = dir.join("in.mp4");
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=s=64x48:r={rate}"))
            .args(["-frames:v", &frames.to_string(), "-bsf:v", times])
            .args(["-enc_time_base", &format!("1/{clock}"), "-c:v", "libx264"])
            .args(["-bf", reordered, "-video_track_timescale", clock])
            .arg(&input));
        let [mine, theirs] = ["mine.mkv", "theirs.mkv"].map(|file| dir.join(file));
        let _ = std::fs::remove_file(&mine);
        success(core(&input, &mine, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&theirs));
        let bytes = std::fs::read(&mine).unwrap();
        let limits = coreav_mkv::Limits::default();
        let source = coreav_mkv::SliceSource::new(&bytes);
        let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
        assert_eq!(segment.tracks[0].default_duration, stated, "{name}");
        if times == last {
            let packets = run(Command::new(&ffprobe)
                .args(["-v", "error", "-of", "csv=p=0"])
                .args(["-show_entries", "packet=duration"])
                .arg(&mine));
            let packets = String::from_utf8(packets).unwrap();
            assert_eq!(packets.lines().last(), Some("67"), "{name}");
        }
        // FFmpeg counts a longer last frame in its average, and writes 40 ms
        // for some frames of 41, so uneven ones are compared with the source.
        if stated.is_some() && times == "null" || stated.is_none() && times == uneven {
            let (wanted, entries) = match stated {
                Some(_) => (
                    &theirs,
                    "stream=avg_frame_rate,r_frame_rate:packet=pts,duration",
                ),
                None => (&input, "packet=pts,duration"),
            };
            let [mine, theirs] = [&mine, wanted].map(|file| {
                run(Command::new(&ffprobe)
                    .args(["-v", "error", "-of", "csv", "-show_entries", entries])
                    .arg(file))
            });
            assert_eq!(
                String::from_utf8_lossy(&mine),
                String::from_utf8_lossy(&theirs),
                "{name}"
            );
        }
    }
}

/// Copies between MP4 and Matroska state the scan type their source states,
/// as FFmpeg's do. H.264 without a `fiel` box states it in its pictures only.
#[test]
fn a_copy_states_the_scan_type_its_source_states() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("scan-type");
    let order = |path: &Path| {
        let entries = ["-show_entries", "stream=field_order", "-of", "csv=p=0"];
        let mut probe = Command::new(&ffprobe);
        String::from_utf8(run(probe.args(["-v", "error"]).args(entries).arg(path))).unwrap()
    };
    let ours = |from: &Path, to: &Path| {
        let args = ["-y", "-map", "0", "-c", "copy"];
        success(core(from, to, &args, &ffmpeg, true));
        order(to)
    };
    let theirs = |from: &Path, to: &Path, options: &[&str]| {
        let mut copy = Command::new(&ffmpeg);
        copy.args(["-nostdin", "-v", "error", "-y", "-i"]).arg(from);
        run(copy
            .args(["-map", "0:v", "-c", "copy"])
            .args(options)
            .arg(to));
        order(to)
    };
    let names = ["progressive", "tt", "bb", "tb", "bt"];
    for (codec, video) in [
        ("hevc", "libx265"),
        ("vp9", "libvpx-vp9"),
        ("h264", "libx264"),
    ] {
        let coded = dir.join(format!("{codec}.mkv"));
        fixture(&ffmpeg, &coded, video, "aac");
        for name in names {
            for (from, to) in [("mp4", "mkv"), ("mkv", "mp4")] {
                let case = format!("{codec} {name} {from}");
                let source = dir.join(format!("{codec}-{name}.{from}"));
                let stated = theirs(&coded, &source, &["-field_order", name, "-an"]);
                // FFmpeg writes no `fiel` box for H.264 in MP4.
                assert!(stated.trim() == name || codec == "h264", "{case}: {stated}");
                let expected = theirs(&source, &dir.join(format!("theirs.{to}")), &[]);
                assert_eq!(
                    ours(&source, &dir.join(format!("ours.{to}"))),
                    expected,
                    "{case}"
                );
            }
        }
    }
    // Each of two tracks keeps its own.
    let both = dir.join("both.mp4");
    let orders = ["-field_order:v:0", "tt", "-field_order:v:1", "bb"];
    let options = [&["-map", "0:v"][..], &orders].concat();
    assert_eq!(theirs(&dir.join("hevc.mkv"), &both, &options), "tt\nbb\n");
    assert_eq!(ours(&both, &dir.join("both.mkv")), "tt\nbb\n");
    // Numbers that name no scan type. x265's settings in the media also hold
    // the word `field`.
    let undetermined: [(&str, &[u8], usize, u8, &str); 4] = [
        ("hevc-tt.mp4", b"\0\0\0\x0afiel\x02", 8, 0, "fields.mkv"),
        ("hevc-bb.mp4", b"\0\0\0\x0afiel\x02\x06", 9, 3, "order.mkv"),
        ("hevc-progressive.mkv", b"\x9a\x81\x02", 2, 0, "flag.mp4"),
        (
            "hevc-tt.mkv",
            b"\x9a\x81\x01\x9d\x81\x01",
            5,
            2,
            "order.mp4",
        ),
    ];
    let flags = |path: &Path| {
        let bytes = std::fs::read(path).unwrap();
        let limits = coreav_mkv::Limits::default();
        let source = coreav_mkv::SliceSource::new(&bytes);
        let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
        let video = segment.tracks[0].video.as_ref().unwrap();
        (video.interlaced, video.field_order)
    };
    for (name, stated, value, unnamed, output) in undetermined {
        let source = dir.join(name);
        let mut bytes = std::fs::read(&source).unwrap();
        let at = bytes.windows(stated.len()).position(|b| b == stated);
        bytes[at.unwrap() + value] = unnamed;
        std::fs::write(&source, bytes).unwrap();
        let [mine, oracle] = ["", "theirs-"].map(|by| dir.join(format!("{by}{output}")));
        let expected = theirs(&source, &oracle, &[]);
        assert_eq!(expected.trim(), "unknown", "{name}");
        assert_eq!(ours(&source, &mine), expected, "{name}");
        if output.ends_with("mkv") {
            assert_eq!(flags(&mine), flags(&oracle), "{name}");
        }
    }
}

/// An encode states the duration of frames that keep to the source's rate, in
/// clocks that hold it and in clocks that round it, and none for frames that
/// don't keep to any.
#[test]
fn an_encode_to_matroska_states_the_rate_of_even_frames_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    if !cfg!(any(feature = "native-h264", feature = "ffmpeg-fallback")) {
        return;
    }
    let dir = scratch("encoded-rate");
    let x264 = &["-c:v", "libx264"][..];
    let kept = &["-c:v", "libx264", "-fps_mode", "passthrough"][..];
    let ffv1 = &["-c:v", "ffv1"][..];
    let ffv1_kept = &["-c:v", "ffv1", "-fps_mode", "passthrough"][..];
    let last = "setts=duration='DURATION*if(eq(N,29),2,1)'";
    let gap = "setts=ts='TS+if(gt(N,20),1800,0)'";
    let late = "setts=ts='TS+if(eq(N,10),45,0)'";
    let slides = "setts=ts='TS+N*45'";
    for (args, file, rate, clock, frames, times, stated) in [
        (x264, "in.mp4", "30", "15360", 30, "null", Some(33_333_333)),
        (x264, "in.mp4", "25", "12800", 30, "null", Some(40_000_000)),
        (
            kept,
            "in.mp4",
            "24000/1001",
            "90000",
            41,
            "null",
            Some(41_708_333),
        ),
        (kept, "in.mp4", "60", "1000", 30, "null", Some(16_666_666)),
        (x264, "in.mp4", "30", "15360", 1, "null", Some(33_333_333)),
        (kept, "in.mp4", "30", "1000", 13, "null", Some(33_333_333)),
        (
            kept,
            "in.mp4",
            "24000/1001",
            "1000",
            20,
            "null",
            Some(41_708_333),
        ),
        (kept, "in.mkv", "30", "1000", 8, "null", Some(33_333_333)),
        (kept, "in.mp4", "120", "1000", 30, "null", Some(8_333_333)),
        (
            kept,
            "in.mov",
            "24000/1001",
            "600",
            60,
            "null",
            Some(41_708_333),
        ),
        // The rate found is 800/27, and the frames are 20 or 21 ticks apart.
        (kept, "in.mov", "59/2", "600", 4, "null", Some(34_188_034)),
        // The frames don't keep to the rate found, 240000/10009, but are even.
        (
            kept,
            "in.mp4",
            "2398/100",
            "1000",
            240,
            "null",
            Some(41_702_928),
        ),
        // Readers of a clock in milliseconds would take 833,333 ns for nothing.
        (kept, "in.mp4", "1200", "90000", 2, "null", Some(1_000_000)),
        (kept, "in.mkv", "24", "1000", 30, last, Some(41_666_666)),
        // The rate found is 200, and the steps are equal in milliseconds.
        (kept, "in.mp4", "100", "15360", 4, "null", Some(10_000_000)),
        (kept, "in.mp4", "30", "90000", 30, gap, None),
        // Half a millisecond late, more than the clock's rounding.
        (kept, "in.mp4", "30", "90000", 30, late, None),
        (ffv1, "in.mp4", "30", "15360", 30, "null", Some(33_333_333)),
        (ffv1, "in.mkv", "24", "1000", 30, "null", Some(41_666_666)),
        (
            ffv1_kept,
            "in.mp4",
            "30",
            "1000",
            13,
            "null",
            Some(33_333_333),
        ),
        (
            ffv1_kept,
            "in.mp4",
            "24000/1001",
            "1000",
            20,
            "null",
            Some(41_708_333),
        ),
        (ffv1_kept, "in.mp4", "30", "90000", 30, gap, None),
        // The rate found is 240000/10009, which the frames don't keep to.
        (
            ffv1_kept,
            "fragments.mp4",
            "2398/100",
            "1000",
            240,
            "null",
            None,
        ),
        // The frames are 13 frames of the rate found apart.
        (ffv1, "in.mov", "59/2", "1000", 3, slides, None),
    ] {
        let name = format!("{args:?}, {file}, {rate}, {clock}, {frames}, {times}");
        // A gap and a late frame count in the clock's ticks, slides in frames.
        let ticks = match times {
            _ if times == gap || times == late => format!("1/{clock}"),
            _ => "0".to_owned(),
        };
        let input = dir.join(file);
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=s=64x48:r={rate}"))
            .args(["-frames:v", &frames.to_string(), "-bsf:v", times])
            .args(["-enc_time_base", &ticks, "-c:v", "libx264", "-bf", "0"])
            .args(["-video_track_timescale", clock])
            .args(match file {
                "fragments.mp4" => &["-movflags", "+frag_keyframe+empty_moov+delay_moov"][..],
                _ => &[],
            })
            .arg(&input));
        let [mine, theirs] = ["mine.mkv", "theirs.mkv"].map(|file| dir.join(file));
        let _ = std::fs::remove_file(&mine);
        success(core(&input, &mine, args, &ffmpeg, false));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&input)
            .args(args)
            .arg(&theirs));
        let bytes = std::fs::read(&mine).unwrap();
        let limits = coreav_mkv::Limits::default();
        let source = coreav_mkv::SliceSource::new(&bytes);
        let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
        assert_eq!(segment.tracks[0].default_duration, stated, "{name}");
        // FFmpeg moves the late frame to its place, and takes 23.98 frames a
        // second for 24000/1001.
        if times == late || stated == Some(41_702_928) {
            continue;
        }
        // For uneven frames FFmpeg states a duration that they don't have.
        let entries = match stated {
            // The file ends where the last frame of the source does.
            Some(_) if clock == "1000" && file == "in.mp4" => {
                "format=duration:stream=avg_frame_rate,r_frame_rate:packet=pts"
            }
            Some(_) if rate == "1200" => "packet=pts",
            // FFmpeg moves these frames by up to a tick, 1.7 ms.
            Some(_) if clock == "600" => "stream=avg_frame_rate,r_frame_rate",
            Some(_) => "stream=avg_frame_rate,r_frame_rate:packet=pts",
            // The packets' own durations give FFmpeg's rate, whose times are up
            // to a millisecond off the source's.
            None if file == "fragments.mp4" => "stream=avg_frame_rate,r_frame_rate",
            None => "packet=pts",
        };
        let [mine, theirs] = [&mine, &theirs].map(|file| {
            run(Command::new(&ffprobe)
                .args(["-v", "error", "-of", "csv", "-show_entries", entries])
                .arg(file))
        });
        assert_eq!(
            String::from_utf8_lossy(&mine),
            String::from_utf8_lossy(&theirs),
            "{name}"
        );
    }
}

/// The last frame of AC-3, E-AC-3 and MP3 sound can hold samples after the end
/// that the MP4 file states. A copy trims them, except where the oracle plays
/// the whole frame.
#[test]
fn a_copy_to_matroska_ends_the_sound_where_the_oracle_does() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("sound-end");
    let fragments = &["-movflags", "empty_moov", "-frag_duration", "200000"][..];
    let no_edit = &["-use_editlist", "0"][..];
    // The edit list then ends 1,000 samples before the last sample does.
    let shorter = &["-use_editlist", "1"][..];
    let alone = &[
        "-use_editlist",
        "0",
        "-bsf:a",
        "noise=drop=n,setts=duration=1000",
    ][..];
    let delayed = &["-movie_timescale", "90000", "-bsf:a", "setts=ts='TS+1000'"][..];
    // FFmpeg's encoder then writes frames of three blocks, two in a packet.
    let halves = &["-b:a", "1200k", "-use_editlist", "0"][..];
    for (codec, rate, seconds, args, clock, samples, oracle) in [
        ("ac3", 48_000, "2", &[][..], 48_000, 96_000, 96_000),
        ("ac3", 48_000, "2", shorter, 48_000, 95_000, 95_000),
        ("eac3", 48_000, "2", &[], 48_000, 96_000, 96_000),
        ("libmp3lame", 48_000, "2", &[], 48_000, 96_000, 96_000),
        ("ac3", 48_000, "0.3", no_edit, 48_000, 14_656, 14_656),
        ("libmp3lame", 48_000, "0.3", no_edit, 48_000, 15_505, 15_505),
        ("ac3", 44_100, "2", &[], 44_100, 88_200, 88_200),
        ("eac3", 32_000, "2", &[], 32_000, 64_000, 64_000),
        ("libmp3lame", 44_100, "2", &[], 44_100, 88_200, 88_200),
        ("libmp3lame", 22_050, "2", &[], 22_050, 44_100, 44_100),
        // The last of 32 frames is whole, the one before it short.
        (
            "libmp3lame",
            48_000,
            "0.72098",
            no_edit,
            48_000,
            36_864,
            36_864,
        ),
        ("ac3", 48_000, "0.01", no_edit, 48_000, 736, 736),
        ("eac3", 48_000, "0.01", no_edit, 48_000, 1_536, 1_536),
        ("libmp3lame", 48_000, "0.1", alone, 48_000, 1_152, 1_152),
        ("libmp3lame", 48_000, "1", fragments, 48_000, 49_536, 49_536),
        (
            "ac3",
            48_000,
            "0.3",
            &["-bsf:a", "setts=ts='TS+20000'"],
            48_000,
            15_360,
            15_360,
        ),
        // FFmpeg takes the delay of 744 samples off the end too.
        (
            "ac3",
            48_000,
            "0.3",
            &["-bsf:a", "setts=ts='TS+1000'"],
            48_000,
            14_656,
            13_912,
        ),
        // The sound starts a tick less late than the last sample lasts, and a
        // tick is less than one sample.
        ("ac3", 48_000, "0.2", delayed, 90_000, 10_752, 10_752),
        // FFmpeg's copy has a block for each frame. In a packet of two it
        // takes the padding off both, so there is none.
        ("eac3", 48_000, "0.5", halves, 48_000, 24_576, 24_256),
        // Clocks that round a whole frame down.
        ("ac3", 32_000, "0.2", no_edit, 600, 7_680, 7_680),
        ("ac3", 44_100, "0.2", no_edit, 48_000, 9_216, 9_216),
        ("libmp3lame", 44_100, "0.2", no_edit, 90_000, 10_368, 10_368),
        // The last frame shows 313 of 1,044 ticks.
        ("ac3", 44_100, "0.2", no_edit, 30_000, 8_141, 8_141),
    ] {
        let name = format!("{codec}, {rate}, {seconds}, {args:?}, {clock}");
        let [input, mine, theirs] = ["in.mp4", "mine.mkv", "theirs.mkv"].map(|file| dir.join(file));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("sine=r={rate}:d={seconds}"))
            .args(["-c:a", codec])
            .args(args)
            .arg(&input));
        let mut bytes = std::fs::read(&input).unwrap();
        let at = |bytes: &[u8], kind| bytes.windows(4).position(|found| found == kind);
        if args == shorter {
            let edit = at(&bytes, b"elst").unwrap() + 12;
            bytes[edit..edit + 4].copy_from_slice(&95_000u32.to_be_bytes());
        }
        if clock != rate {
            let header = at(&bytes, b"mdhd").unwrap() + 16;
            bytes[header..header + 4].copy_from_slice(&u32::to_be_bytes(clock));
            // Every sample lasts a whole frame, rounded down to a tick.
            let frame = if codec == "ac3" { 1536 } else { 1152 };
            let whole: u32 = frame * clock / rate;
            let end = match clock {
                30_000 => 313,
                _ if args == delayed => 1_000,
                _ => whole,
            };
            if args == delayed {
                // An empty edit of 999 ticks, then the sound from its start.
                let edits = at(&bytes, b"elst").unwrap() + 12;
                for (at, value) in [(0, end - 1), (12, clock), (16, 0)] {
                    bytes[edits + at..edits + at + 4].copy_from_slice(&u32::to_be_bytes(value));
                }
            }
            let times = at(&bytes, b"stts").unwrap();
            let mut length = 0;
            let entries = usize::from(bytes[times + 11]);
            for entry in 0..entries {
                let count = times + 12 + 8 * entry;
                let ticks = if entry + 1 == entries { end } else { whole };
                length += u32::from(bytes[count + 3]) * ticks;
                bytes[count + 4..count + 8].copy_from_slice(&ticks.to_be_bytes());
            }
            bytes[header + 4..header + 8].copy_from_slice(&length.to_be_bytes());
        }
        std::fs::write(&input, bytes).unwrap();
        let _ = std::fs::remove_file(&mine);
        success(core(&input, &mine, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&theirs));
        let [mine, theirs] = [&mine, &theirs].map(|file| {
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(file)
                .args(["-f", "s16le", "-"]))
        });
        assert_eq!(
            [mine.len() / 2, theirs.len() / 2],
            [samples, oracle],
            "{name}"
        );
        assert!(mine.starts_with(&theirs), "{name}");
    }
}

/// Sound that a cut ends inside its last packet, copied to Matroska: 7.1
/// E-AC-3, whose packets hold a frame and its dependent substream, and sound
/// with a gap before the end, whose last sample lasts longer than its frame.
#[test]
fn a_copy_of_a_cut_to_matroska_ends_the_sound_where_the_oracle_does() {
    // A silent stereo substream for the back pair, 256 bytes, that depends on
    // the 5.1 sound before it (ETSI TS 102 366 E.1.2). Zeros are left out.
    #[rustfmt::skip]
    const BACK: [u8; 60] = [
        0x0B, 0x77, 0x40, 0x7F, 0x34, 0x87, 0xD0, 0x20, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xF7, 0xCF, 0x9F, 0x3E, 0x7C, 0xF9, 0xF3, 0xE7,
        0xCF, 0x9F, 0x3E, 0x7C, 0xF9, 0xF3, 0xE7, 0xCF, 0x9F, 0x3E, 0x7C, 0xF9,
        0xF3, 0xE3, 0xDF, 0x3E, 0x7C, 0xF9, 0xF3, 0xE7, 0xCF, 0x9F, 0x3E, 0x7C,
        0xF9, 0xF3, 0xE7, 0xCF, 0x9F, 0x3E, 0x7C, 0xF9, 0xF3, 0xE7, 0xCF, 0x80,
    ];
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("cut-sound-end");
    let [raw, input, cut, mine, theirs] =
        ["in.eac3", "in.mp4", "cut.mp4", "mine.mkv", "theirs.mkv"].map(|file| dir.join(file));
    let gap = "setts=ts='if(gte(N,20),TS+24000,TS)'";
    for (codec, end, samples) in [
        ("7.1", "1.01", 48_480 * 8),
        ("ac3", "0.8", 30_464),
        ("eac3", "0.8", 30_464),
    ] {
        let mut make = Command::new(&ffmpeg);
        make.args(["-v", "error", "-y"]);
        if codec == "7.1" {
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=r=48000:d=2"])
                .args(["-af", "pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0"])
                .args(["-c:a", "eac3", "-b:a", "448k"])
                .arg(&raw));
            let mut back = BACK.to_vec();
            back.resize(254, 0);
            back.extend([0x7B, 0xD5]);
            let front = std::fs::read(&raw).unwrap();
            let mut both = Vec::new();
            let mut rest = &front[..];
            while !rest.is_empty() {
                let size = (usize::from(rest[2] & 7) << 8 | usize::from(rest[3])) * 2 + 2;
                both.extend_from_slice(&rest[..size]);
                both.extend_from_slice(&back);
                rest = &rest[size..];
            }
            std::fs::write(&raw, both).unwrap();
            make.arg("-i").arg(&raw).args(["-c", "copy"]);
        } else {
            make.args(["-f", "lavfi", "-i", "sine=r=48000:d=2"])
                .args(["-c:a", codec, "-bsf:a", gap]);
        }
        run(make.arg(&input));
        for file in [&cut, &mine] {
            let _ = std::fs::remove_file(file);
        }
        success(core(
            &input,
            &cut,
            &["-t", end, "-c", "copy"],
            &ffmpeg,
            true,
        ));
        success(core(&cut, &mine, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&cut)
            .args(["-c", "copy"])
            .arg(&theirs));
        let [mine, theirs] = [&mine, &theirs].map(|file| {
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(file)
                .args(["-f", "s16le", "-"]))
        });
        assert_eq!(mine.len() / 2, samples, "{codec}");
        assert!(
            mine == theirs,
            "{codec}: {} bytes in FFmpeg's",
            theirs.len()
        );
    }
}

/// The tracks of an MP4 file that players start with follow the source's
/// `FlagDefault`. Where no track of a kind has it, the first is one.
#[test]
fn a_copy_from_matroska_starts_with_the_oracles_default_tracks() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("default-tracks");
    let [input, actual, expected] = ["in.mkv", "a.mp4", "b.mp4"].map(|file| dir.join(file));
    let copies = &[
        &["-map", "0", "-c", "copy"][..],
        &["-map", "0:a:1", "-c", "copy"],
        &[
            "-map", "0:a:1", "-map", "0:a:0", "-map", "0:v", "-c", "copy",
        ],
    ][..];
    let encodes = &[&["-map", "0", "-c:v", "libx264", "-c:a", "copy"][..]][..];
    let decodes = cfg!(any(feature = "native-h264", feature = "ffmpeg-fallback"));
    let sources = [
        ("ac3", copies),
        ("aac", if decodes { encodes } else { &[] }),
    ];
    let flags = [[1, 1, 0], [1, 0, 1], [0, 0, 0], [0, 1, 1], [1, 0, 0]];
    for (flags, (codec, commands)) in flags.iter().flat_map(|f| sources.map(|s| (f, s))) {
        let flags = flags.map(|flag| if flag == 1 { "default" } else { "0" });
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["color=s=32x32:r=25:d=1", "-f", "lavfi", "-i", "sine=d=1"])
            .args(["-map", "0", "-map", "1", "-map", "1", "-c:v", "libx264"])
            .args(["-c:a", codec, "-default_mode", "passthrough"])
            .args(["-disposition:0", flags[0], "-disposition:1", flags[1]])
            .args(["-disposition:2", flags[2]])
            .arg(&input));
        for args in commands {
            let _ = std::fs::remove_file(&actual);
            success(core(&input, &actual, args, &ffmpeg, codec == "ac3"));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(&input)
                .args(*args)
                .arg(&expected));
            let kept = chapters_and_flags(&ffprobe, &actual);
            let wanted = chapters_and_flags(&ffprobe, &expected);
            assert_eq!(kept, wanted, "{codec} {flags:?} {args:?}");
        }
        if codec == "ac3" {
            run(Command::new(env!("CARGO_BIN_EXE_coreav"))
                .args(["remux", "--force"])
                .args([&input, &actual]));
            let (_, kept) = chapters_and_flags(&ffprobe, &actual);
            assert!(kept.iter().all(|track| track["default"] == 1), "{flags:?}");
        }
    }
}

/// The chapters and the flags of each stream.
fn chapters_and_flags(ffprobe: &Path, path: &Path) -> (Value, Vec<Value>) {
    let value: Value = serde_json::from_slice(&run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_chapters",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap();
    let streams = value["streams"].as_array().unwrap();
    let flags = streams.iter().map(|s| s["disposition"].clone()).collect();
    (value["chapters"].clone(), flags)
}

#[test]
fn a_copy_to_matroska_keeps_chapters_and_dispositions_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("chapters");
    let metadata = dir.join("chapters.txt");
    let chapter = |start: u32, end: u32, tags: &str| {
        format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\n{tags}")
    };
    let chapters = [
        chapter(0, 400, "title=One\nartist=A\n"),
        chapter(400, 700, ""),
        chapter(750, 1_000, "title=Drei\ntitle-deu=D\n"),
    ];
    std::fs::write(&metadata, format!(";FFMETADATA1\n{}", chapters.concat())).unwrap();
    for (source, video, audio, output) in [
        ("h264.mp4", "libx264", "aac", "mkv"),
        ("h264.mkv", "libx264", "aac", "mkv"),
        ("h264.mov", "libx264", "aac", "mkv"),
        ("vp9.mkv", "libvpx-vp9", "libopus", "webm"),
    ] {
        let input = dir.join(source);
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
            .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map", "1", "-map", "1", "-map", "1"])
            .args(["-c:v", video, "-c:a", audio, "-disposition", "0"])
            .args(["-disposition:a:0", "dub"])
            .args(["-disposition:a:1", "comment+visual_impaired"])
            .args(["-disposition:a:2", "forced+hearing_impaired+original"])
            .arg(&input));
        for (name, args) in [
            ("default", &["-c", "copy"][..]),
            ("all", &["-map", "0:v", "-map", "0:a", "-c", "copy"]),
            ("swap", &["-map", "0:a:2", "-map", "0:a:1", "-c", "copy"]),
        ] {
            let actual = dir.join(format!("{source}-{name}.{output}"));
            let expected = dir.join(format!("{source}-{name}-expected.{output}"));
            success(core(&input, &actual, args, &ffmpeg, true));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&input)
                .args(args)
                .arg(&expected));
            let kept = chapters_and_flags(&ffprobe, &actual);
            let wanted = chapters_and_flags(&ffprobe, &expected);
            assert_eq!(kept, wanted, "{source} {name}");
            assert!(kept.0.as_array().unwrap().len() > 1, "{source} {name}");
            if name == "all" && output == "mkv" {
                // FFmpeg writes no dub into MOV.
                let dub = i32::from(source != "h264.mov");
                assert_eq!(kept.1[1]["dub"], dub, "{source}");
                let read = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
                    .args(["ffprobe", "-v", "error", "-show_streams", "-of", "json"])
                    .arg(&expected));
                let read: Value = serde_json::from_slice(&read).unwrap();
                let read = read["streams"].as_array().unwrap().iter();
                let read: Vec<_> = read.map(|s| s["disposition"].clone()).collect();
                assert_eq!(read, wanted.1, "{source}");
            }
        }
    }
}

/// The start of a file and the times of its streams' packets, in milliseconds.
fn times(probe: &mut Command, path: &Path) -> (i64, Vec<Vec<i64>>) {
    let entries = "format=start_time:packet=stream_index,pts_time:stream=index";
    let read = probe.args(["-v", "error", "-show_entries", entries, "-of", "json"]);
    let value: Value = serde_json::from_slice(&run(read.arg(path))).unwrap();
    let ms = |value: &Value| {
        let seconds: f64 = value.as_str().unwrap().parse().unwrap();
        (seconds * 1_000.0).round() as i64
    };
    let mut streams = vec![Vec::new(); value["streams"].as_array().unwrap().len()];
    for packet in value["packets"].as_array().unwrap() {
        let stream = packet["stream_index"].as_u64().unwrap() as usize;
        streams[stream].push(ms(&packet["pts_time"]));
    }
    (ms(&value["format"]["start_time"]), streams)
}

#[test]
fn a_copy_of_a_file_that_starts_late_starts_as_the_oracles_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("late");
    let coreav = || Command::new(env!("CARGO_BIN_EXE_coreav"));
    let metadata = dir.join("chapters.txt");
    let chapters = [(0, 1_000), (1_000, 1_700), (1_700, 2_000), (2_000, 9_000)];
    let chapters = chapters.map(|(start, end)| {
        format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={start}\n")
    });
    std::fs::write(&metadata, format!(";FFMETADATA1\n{}", chapters.concat())).unwrap();
    let subtitle = |start: &str| {
        let path = dir.join(format!("{start}.srt"));
        let text = format!("1\n00:00:0{start} --> 00:00:03,000\nhi\n");
        std::fs::write(&path, text).unwrap();
        path
    };
    let (zero, near) = (subtitle("0,000"), subtitle("0,900"));
    for (name, video, audio, text) in [
        ("both", "1.5", "1.5", None),
        ("audio-late", "1.5", "2", None),
        ("video-late", "2", "1.5", None),
        ("one-at-zero", "0", "1.5", None),
        ("subtitle-first", "1.5", "1.5", Some(&zero)),
        ("subtitle-near", "1.5", "1.5", Some(&near)),
        ("subtitle-at-zero", "0.5", "0.5", Some(&zero)),
    ] {
        for (extension, codecs, outputs) in [
            ("mkv", ["libx264", "aac", "srt"], &["mkv", "mka"][..]),
            (
                "mp4",
                ["libx264", "aac", "mov_text"],
                &["mkv", "mka", "m4a", "ts"],
            ),
            (
                "webm",
                ["libvpx-vp9", "libopus", "webvtt"],
                &["mkv", "webm"],
            ),
        ] {
            let input = dir.join(format!("{name}.{extension}"));
            let mut make = Command::new(&ffmpeg);
            make.args(["-v", "error", "-itsoffset", video, "-f", "lavfi"])
                .args(["-i", "color=s=32x32:r=25:d=1", "-itsoffset", audio])
                .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
                .arg(&metadata);
            if let Some(text) = text {
                make.arg("-i").arg(text).args(["-map", "3"]);
            }
            make.args(["-map", "0", "-map", "1", "-map_chapters", "2"])
                .args(["-c:v", codecs[0], "-c:a", codecs[1], "-c:s", codecs[2]]);
            run(make.arg(&input));
            let start = times(&mut Command::new(&ffprobe), &input).0;
            let read = times(coreav().arg("ffprobe"), &input).0;
            assert_eq!(read, start, "{input:?}");
            for output in outputs {
                let args = match *output {
                    "mka" | "m4a" => &["-map", "0:a", "-c", "copy"][..],
                    _ => &["-map", "0:v", "-map", "0:a", "-c", "copy"],
                };
                let case = format!("{name}-{extension}");
                let actual = dir.join(format!("{case}.{output}"));
                let expected = dir.join(format!("{case}-expected.{output}"));
                success(core(&input, &actual, args, &ffmpeg, true));
                run(Command::new(&ffmpeg)
                    .args(["-v", "error", "-i"])
                    .arg(&input)
                    .args(args)
                    .arg(&expected));
                let kept = times(&mut Command::new(&ffprobe), &actual).1;
                let wanted = times(&mut Command::new(&ffprobe), &expected).1;
                assert_eq!(kept.len(), wanted.len(), "{actual:?}");
                for (kept, wanted) in kept.iter().zip(&wanted) {
                    assert_eq!(kept.len(), wanted.len(), "{actual:?}");
                    let same = |(a, b): (&i64, &i64)| (a - b).abs() <= 1;
                    let same = kept.iter().zip(wanted).all(same);
                    assert!(same, "{actual:?}: {kept:?}, {wanted:?}");
                }
                let chapters = |path| {
                    let mut chapters = chapters_and_flags(&ffprobe, path).0;
                    if *output == "m4a" {
                        // The chapter tracks have different clocks.
                        for chapter in chapters.as_array_mut().unwrap() {
                            let chapter = chapter.as_object_mut().unwrap();
                            chapter.retain(|key, _| {
                                ["id", "start_time", "end_time", "tags"].contains(&key.as_str())
                            });
                        }
                    }
                    chapters
                };
                assert_eq!(chapters(&actual), chapters(&expected), "{actual:?}");
            }
            let native: &[_] = match extension {
                "mp4" => &[("remux", "mp4"), ("extract-audio", "m4a")],
                _ => &[("remux", "mp4")],
            };
            for (command, output) in native {
                let output = dir.join(format!("{name}-{extension}-{command}.{output}"));
                if text.is_some() || extension == "webm" {
                    continue;
                }
                run(coreav().arg(command).args([&input, &output]));
                let kept = times(&mut Command::new(&ffprobe), &output).0;
                let own = match *command {
                    "remux" => start,
                    _ => times(&mut Command::new(&ffprobe), &input).1[1][0],
                };
                assert!((kept - own).abs() <= 25, "{output:?}: {kept}, {own}");
            }
        }
    }
}

/// The subtitle does not set the start of the file, so FFmpeg's copy starts
/// at 0. A Matroska file whose earliest stream starts at 0 is still copied
/// into MP4, with its own times.
#[test]
fn a_late_video_after_an_early_subtitle_is_copied_into_mp4() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("early-subtitle");
    let (text, input) = (dir.join("in.srt"), dir.join("in.mkv"));
    std::fs::write(&text, "1\n00:00:00,000 --> 00:00:03,000\nhi\n").unwrap();
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-itsoffset", "1.5", "-f", "lavfi"])
        .args(["-i", "color=s=32x32:r=25:d=1", "-i"])
        .arg(&text)
        .args(["-map", "0", "-map", "1", "-c:v", "libx264"])
        .arg(&input));
    let output = dir.join("out.mp4");
    let args = ["-an", "-sn", "-c", "copy"];
    success(core(&input, &output, &args, &ffmpeg, true));
    let own = times(&mut Command::new(&ffprobe), &input).1[0][0];
    let kept = times(&mut Command::new(&ffprobe), &output).0;
    assert!(own >= 1_500 && kept == own, "{kept}, {own}");
}

/// A subtitle before 0 does not set the start of the file either, so the video
/// that starts at 0 stays there. Where the subtitle is less than a second
/// before 0 and another follows, FFmpeg's start is a time that no packet
/// states, so copies into MP4 are left to it.
#[test]
fn a_subtitle_before_zero_does_not_move_the_copied_video() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("subtitle-before-zero");
    let (text, seed) = (dir.join("in.srt"), dir.join("seed.mkv"));
    std::fs::write(&text, "1\n00:00:00,000 --> 00:00:02,800\nhi\n").unwrap();
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi"])
        .args(["-i", "testsrc2=s=64x48:r=25:d=1", "-i"])
        .arg(&text)
        .args(["-c:v", "libx264", "-threads:v", "1"])
        .arg(&seed));
    let args = ["-map", "0:v", "-c", "copy"];
    for offset in ["-0.5", "-1.2"] {
        let input = dir.join(format!("{offset}.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-copyts", "-i"])
            .arg(&seed)
            .args(["-itsoffset", offset, "-i"])
            .arg(&seed)
            .args(["-map", "0:v", "-map", "1:s", "-c", "copy"])
            .args(["-avoid_negative_ts", "disabled"])
            .arg(&input));
        let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
        assert_eq!(times(coreav.arg("ffprobe"), &input).0, 0, "{offset}");
        let actual = dir.join(format!("{offset}-out.mkv"));
        let expected = dir.join(format!("{offset}-expected.mkv"));
        success(core(&input, &actual, &args, &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(args)
            .arg(&expected));
        let kept = times(&mut Command::new(&ffprobe), &actual);
        let wanted = times(&mut Command::new(&ffprobe), &expected);
        assert_eq!(kept, wanted, "{offset}");
        assert_eq!(kept.0, 0, "{offset}");
        let refused = dir.join(format!("{offset}.mp4"));
        let result = core(&input, &refused, &args, &ffmpeg, true);
        assert_eq!(result.status.code(), Some(4), "{offset}");
        assert!(!refused.exists(), "{offset}");
    }
}

/// `coreav remux` and `coreav extract-audio` keep a late start and only the
/// Nero chapter list, which states no ends. The last chapter ends with the
/// file: its start and its duration.
#[test]
fn a_late_file_with_only_a_nero_list_keeps_its_chapters() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("nero-list");
    let coreav = || Command::new(env!("CARGO_BIN_EXE_coreav"));
    for (late, next, native, output) in [
        ("6", 6_400, "remux", "mp4"),
        ("1.5", 1_700, "remux", "mp4"),
        ("6", 6_400, "extract-audio", "m4a"),
        ("0", 400, "remux", "mp4"),
    ] {
        let name = format!("{late}-{native}");
        let metadata = dir.join(format!("{name}.txt"));
        let text = [(0, next), (next, 9_000)].map(|(start, end)| {
            format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={start}\n")
        });
        std::fs::write(&metadata, format!(";FFMETADATA1\n{}", text.concat())).unwrap();
        let both = dir.join(format!("{name}-both.mp4"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-itsoffset", late, "-f", "lavfi"])
            .args(["-i", "color=s=32x32:r=25:d=1", "-itsoffset", late])
            .args(["-f", "lavfi", "-i", "sine=r=48000:d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map", "1", "-map_chapters", "2"])
            .args(["-c:v", "libx264", "-c:a", "aac"])
            .arg(&both));
        let input = dir.join(format!("{name}.{output}"));
        run(coreav().arg(native).args([&both, &input]));
        let read = |probe: &mut Command, path: &Path| -> Value {
            let entries = "chapter=start_time,end_time:chapter_tags=title";
            let args = ["-v", "error", "-show_chapters", "-show_entries", entries];
            serde_json::from_slice(&run(probe.args(args).args(["-of", "json"]).arg(path))).unwrap()
        };
        let wanted = read(&mut Command::new(&ffprobe), &input);
        assert_eq!(wanted["chapters"].as_array().unwrap().len(), 2, "{name}");
        assert_eq!(read(coreav().arg("ffprobe"), &input), wanted, "{name}");
        let actual = dir.join(format!("{name}-out.mkv"));
        let expected = dir.join(format!("{name}-expected.mkv"));
        success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&expected));
        let kept = read(&mut Command::new(&ffprobe), &actual);
        let wanted = read(&mut Command::new(&ffprobe), &expected);
        assert_eq!(kept, wanted, "{name}");
    }
}

/// Audio cut to start before the video, and before 0, starts at 0 in the
/// copy with its encoder delay, and the video keeps its distance from it.
#[test]
fn a_copy_of_audio_that_starts_before_zero_starts_as_the_oracles_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("before-zero");
    for (codec, offset) in [("aac", "-0.02"), ("libopus", "-0.125"), ("aac", "0")] {
        let seed = dir.join(format!("{codec}.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .args(["testsrc2=s=64x48:r=25:d=1", "-f", "lavfi"])
            .args(["-i", "sine=r=48000:d=1", "-c:v", "libx264"])
            .args(["-threads:v", "1", "-c:a", codec, "-y"])
            .arg(&seed));
        let input = dir.join(format!("{codec}{offset}.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-copyts", "-i"])
            .arg(&seed)
            .args(["-itsoffset", offset, "-i"])
            .arg(&seed)
            .args(["-map", "0:v", "-map", "1:a", "-c", "copy"])
            .args(["-avoid_negative_ts", "disabled"])
            .arg(&input));
        let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
        let read = times(coreav.arg("ffprobe"), &input).0;
        let start = times(&mut Command::new(&ffprobe), &input).0;
        assert!((read - start).abs() <= 1, "{input:?}: {read}, {start}");
        for (output, args) in [
            ("mkv", &["-c", "copy"][..]),
            ("mka", &["-vn", "-c", "copy"]),
        ] {
            let actual = dir.join(format!("{codec}{offset}-out.{output}"));
            let expected = dir.join(format!("{codec}{offset}-expected.{output}"));
            success(core(&input, &actual, args, &ffmpeg, true));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&input)
                .args(args)
                .arg(&expected));
            let kept = times(&mut Command::new(&ffprobe), &actual);
            let wanted = times(&mut Command::new(&ffprobe), &expected);
            assert!((kept.0 - wanted.0).abs() <= 1, "{actual:?}");
            assert_eq!(kept.1.len(), wanted.1.len(), "{actual:?}");
            for (kept, wanted) in kept.1.iter().zip(&wanted.1) {
                assert_eq!(kept.len(), wanted.len(), "{actual:?}");
                let same = |(a, b): (&i64, &i64)| (a - b).abs() <= 1;
                let same = kept.iter().zip(wanted).all(same);
                assert!(same, "{actual:?}: {kept:?}, {wanted:?}");
            }
        }
    }
}

#[test]
fn a_copy_that_leaves_tags_out_says_so_unless_told_not_to() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("left-out");
    let text = "x".repeat(9 << 20);
    let simple = [("COMMENT", &text), ("LYRICS", &text)].map(|(name, value)| {
        let tag = [mkv::string(0x45A3, name), mkv::string(0x4487, value)];
        let targets = mkv::el(0x63C0, &[]);
        let simple = mkv::el(0x67C8, &mkv::cat(&tag));
        mkv::el(0x7373, &mkv::cat(&[targets, simple]))
    });
    // Each is read, and both together are more than one edition holds.
    let title = "t".repeat(700 << 10);
    let editions = [1, 2].map(|uid| {
        let display = mkv::el(0x80, &mkv::string(0x85, &title));
        let atom = [mkv::uint(0x73C4, uid), mkv::uint(0x91, uid), display];
        mkv::el(0x45B9, &mkv::el(0xB6, &mkv::cat(&atom)))
    });
    let source = |name: &str, metadata: Vec<u8>| {
        let children = [
            mkv::info(None),
            mkv::el(mkv::TRACKS, &mkv::video_track(1, "V_VP9", 16, 16, &[])),
            metadata,
            mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[1, 2, 3])]),
        ];
        let path = dir.join(name);
        std::fs::write(&path, mkv::file("matroska", &children)).unwrap();
        path
    };
    let tags = source("tags.mkv", mkv::el(0x1254_C367, &mkv::cat(&simple)));
    let chapters = source("chapters.mkv", mkv::el(0x1043_A770, &mkv::cat(&editions)));
    let fits = source("fits.mkv", mkv::el(0x1043_A770, &editions[0]));
    for (input, args, lines) in [
        (&tags, &["-c", "copy"][..], 1),
        (&tags, &["-v", "warning", "-c", "copy"], 1),
        (&tags, &["-v", "repeat", "-c", "copy"], 1),
        (&tags, &["-v", "error", "-c", "copy"], 0),
        (&tags, &["-v", "repeat+level+fatal", "-c", "copy"], 0),
        (&tags, &["-loglevel", "16", "-c", "copy"], 0),
        (&chapters, &["-c", "copy"], 1),
        (&fits, &["-c", "copy"], 0),
    ] {
        let result = core(
            input,
            &dir.join("out.mkv"),
            &[args, &["-y"]].concat(),
            &ffmpeg,
            true,
        );
        assert!(result.status.success());
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(stderr.lines().count(), lines, "{args:?}: {stderr}");
        assert_eq!(
            stderr.contains("warning: some tags"),
            lines == 1,
            "{stderr}"
        );
    }
}

#[test]
fn a_copy_to_matroska_keeps_cover_pictures_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers");
    let image = |name: &str, args: &[&str]| {
        let path = dir.join(name);
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
            .args(["-frames:v", "1", "-y"])
            .args(args)
            .arg(&path));
        path
    };
    let jpeg = image("cover.jpg", &["-pix_fmt", "yuvj420p"]);
    let small = image("cover.png", &["-pix_fmt", "rgb24", "-vf", "setsar=2/1"]);
    let wide = image("wide.jpg", &["-vf", "scale=132:100"]);
    let large = dir.join("large.png");
    let data = png(&std::fs::read(&small).unwrap(), 1_100_000);
    std::fs::write(&large, data).unwrap();
    for (name, covers) in [
        ("jpeg.m4a", &[&*jpeg][..]),
        ("png.m4a", &[&small]),
        ("both.m4a", &[&small, &jpeg]),
        ("wide.m4a", &[&small, &wide]),
        ("large.m4a", &[&large, &jpeg]),
        ("jpeg.mp4", &[&jpeg]),
        ("both.mp4", &[&jpeg, &large, &small]),
    ] {
        let input = dir.join(name);
        covered(&ffmpeg, &input, covers);
        let first = dir.join(format!("{name}-all.mkv"));
        for (kind, source, maps) in [
            ("default", &input, &[][..]),
            ("all", &input, &["-map", "0"]),
            ("video", &input, &["-map", "0:v"]),
            ("swap", &input, &["-map", "0:v", "-map", "0:a"]),
            ("second", &first, &["-map", "0"]),
        ] {
            let args = [maps, &["-c", "copy", "-y"]].concat();
            let actual = dir.join(format!("{name}-{kind}.mkv"));
            let expected = dir.join(format!("{name}-{kind}-expected.mkv"));
            let result = core(source, &actual, &args, &ffmpeg, true);
            assert!(result.stderr.is_empty(), "{name} {kind}");
            success(result);
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(source)
                .args(&args)
                .arg(&expected));
            // A copy of a Matroska file keeps the duration that it states.
            if kind != "second" {
                assert_eq!(headers(&actual), headers(&expected), "{name} {kind}");
            }
            let expected = streams_and_data(&ffprobe, &expected);
            let actual = streams_and_data(&ffprobe, &actual);
            assert_eq!(actual, expected, "{name} {kind}");
        }
    }
}

/// What the file says of each picture beside its size.
fn headers(path: &Path) -> Vec<(Option<Vec<u8>>, Option<u64>)> {
    let bytes = std::fs::read(path).unwrap();
    let source = coreav_mkv::SliceSource::new(&bytes);
    let limits = coreav_mkv::Limits::default();
    let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
    let tracks = segment.tracks.into_iter();
    tracks
        .filter(|track| track.codec_id != "A_AAC" && track.codec_id != "V_MPEG4/ISO/AVC")
        .map(|track| (track.codec_private, track.default_duration))
        .collect()
}

/// The long tag makes the source be read again.
#[test]
fn a_long_tag_does_not_hide_a_large_cover_picture() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers-long-tag");
    let [small, large, metadata, one, input, output, expected] = [
        "small.png",
        "large.png",
        "tags.txt",
        "one.m4a",
        "in.m4a",
        "out.mkv",
        "expected.mkv",
    ]
    .map(|name| dir.join(name));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
        .args(["-frames:v", "1", "-y"])
        .arg(&small));
    std::fs::write(&large, png(&std::fs::read(&small).unwrap(), 1_100_000)).unwrap();
    covered(&ffmpeg, &one, &[&large]);
    let comment = "c".repeat(3 << 19);
    std::fs::write(
        &metadata,
        format!(
            ";FFMETADATA1
comment={comment}
"
        ),
    )
    .unwrap();
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&one)
        .arg("-i")
        .arg(&metadata)
        .args(["-map", "0", "-map_metadata", "1", "-c", "copy"])
        .args(["-disposition:v:0", "attached_pic", "-y"])
        .arg(&input));
    let args = ["-map", "0", "-c", "copy", "-y"];
    let result = core(&input, &output, &args, &ffmpeg, true);
    assert!(result.stderr.is_empty());
    success(result);
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(args)
        .arg(&expected));
    let written = streams_and_data(&ffprobe, &output);
    assert_eq!(written.0.as_array().unwrap().len(), 2);
    assert_eq!(written, streams_and_data(&ffprobe, &expected));
    let kept = tags(&ffprobe, &output);
    assert_eq!(kept[0]["COMMENT"], comment.as_str());
}

/// Each command is another kind of job, and an encode holds no cover.
#[cfg(all(feature = "native-h264", feature = "libopus"))]
#[test]
fn every_encode_that_leaves_a_cover_picture_out_names_it() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers-encodes");
    let small = dir.join("small.png");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
        .args(["-frames:v", "1", "-y"])
        .arg(&small));
    let large = dir.join("large.png");
    std::fs::write(&large, png(&std::fs::read(&small).unwrap(), 1_100_000)).unwrap();
    let [sound, both, video] = ["in.m4a", "both.mp4", "in.mp4"].map(|name| dir.join(name));
    covered(&ffmpeg, &sound, &[&large]);
    covered(&ffmpeg, &both, &[&large]);
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&both)
        .args([
            "-map", "0:v:0", "-map", "0:a", "-map", "0:v:1", "-c", "copy",
        ])
        .args(["-disposition:v:1", "attached_pic"])
        .arg(&video));
    let x264 = ["-map", "0", "-c:v:0", "libx264", "-c:v:1", "copy", "-c:a"];
    let ffv1 = ["-map", "0:v", "-c:v:0", "ffv1", "-c:v:1", "copy"];
    for (input, args, output, stream, codecs) in [
        (&sound, &["-c:a", "libopus"][..], "out.mkv", 1, "opus"),
        (&sound, &["-c:a", "libopus"], "out.webm", 1, "opus"),
        (
            &sound,
            &["-map", "0", "-c:v", "copy", "-c:a", "libopus"],
            "out.mkv",
            1,
            "opus",
        ),
        (
            &sound,
            &["-map", "0:a", "-c:a", "libopus"],
            "out.mkv",
            0,
            "opus",
        ),
        (
            &video,
            &[&x264[..], &["copy"]].concat(),
            "out.mkv",
            2,
            "h264,aac",
        ),
        (
            &video,
            &[&x264[..], &["libopus"]].concat(),
            "out.mkv",
            2,
            "h264,opus",
        ),
        (
            &video,
            &["-c:v", "libx264", "-c:a", "copy"],
            "out.mkv",
            0,
            "h264,aac",
        ),
        (&video, &ffv1, "out.mkv", 2, "ffv1"),
    ] {
        let output = dir.join(output);
        let result = core(input, &output, &[args, &["-y"]].concat(), &ffmpeg, false);
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{args:?}: {stderr}");
        let warning = format!(
            "coreav ffmpeg: warning: the cover picture in stream #0:{stream} (png, 66x50, \
             1100000 bytes) is not in the output: only a copy of every stream into Matroska \
             keeps it\n"
        );
        assert_eq!(stderr, if stream == 0 { "" } else { &*warning }, "{args:?}");
        let (streams, _) = streams_and_data(&ffprobe, &output);
        let streams = streams.as_array().unwrap().iter();
        let names: Vec<_> = streams.map(|s| s["codec_name"].as_str().unwrap()).collect();
        assert_eq!(names.join(","), codecs, "{args:?}");
    }
}

/// The frame header of a JPEG and the colour of a PNG can follow more than
/// 1 MiB of other data, as Pillow writes them for a large colour profile and
/// for text before `sRGB`.
#[test]
fn a_cover_picture_can_state_what_it_is_after_a_mebibyte() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers-late-header");
    let image = |name: &str| {
        let path = dir.join(name);
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
            .args(["-frames:v", "1", "-y"])
            .arg(&path));
        std::fs::read(path).unwrap()
    };
    let jpeg = image("small.jpg");
    let mut late = jpeg[..2].to_vec();
    for part in 1..=18u8 {
        late.extend([0xFF, 0xE2, 0xFF, 0xFF]);
        late.extend(b"ICC_PROFILE\0");
        late.extend([part, 18]);
        late.extend([0; 65_519]);
    }
    late.extend(&jpeg[2..]);
    let small = image("small.png");
    let srgb = b"\0\0\0\x01sRGB\0\xAE\xCE\x1C\xE9";
    let early = [&small[..33], srgb, &small[33..]].concat();
    let text = png(&small, 1_100_000);
    let after = text.len() - (small.len() - 33);
    let text = [&text[..after], srgb, &text[after..]].concat();
    let (jpeg, png) = (dir.join("late.jpg"), dir.join("late.png"));
    let before = dir.join("early.png");
    std::fs::write(&jpeg, late).unwrap();
    std::fs::write(&png, text).unwrap();
    std::fs::write(&before, early).unwrap();
    for (name, cover) in [("jpeg", &jpeg), ("png", &png), ("early", &before)] {
        let input = dir.join(format!("{name}.m4a"));
        covered(&ffmpeg, &input, &[cover]);
        let output = dir.join(format!("{name}.mkv"));
        let args = ["-map", "0", "-c", "copy", "-y"];
        let result = core(&input, &output, &args, &ffmpeg, true);
        assert!(result.stderr.is_empty(), "{name}");
        success(result);
        let expected = dir.join(format!("{name}-expected.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(args)
            .arg(&expected));
        let written = streams_and_data(&ffprobe, &output);
        assert_eq!(written, streams_and_data(&ffprobe, &expected), "{name}");
        let colour = |stream: &Value| stream["color_transfer"] == "iec61966-2-1";
        let coloured = written.0.as_array().unwrap().iter().any(colour);
        assert_eq!(coloured, name != "jpeg", "{name}");
    }
}

/// FFmpeg writes no file for these.
#[test]
fn a_copy_names_a_cover_picture_that_cannot_be_read() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers-unread");
    let picture = dir.join("picture.jpg");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
        .args(["-frames:v", "1", "-y"])
        .arg(&picture));
    let input = dir.join("in.m4a");
    for (size, fault) in [
        (2_000, "scan"),
        (1_100_000, "scan"),
        (1_100_000, "flat"),
        (2_000, "bmp"),
        (1_100_000, "bmp"),
        (1_100_000, "compressed"),
    ] {
        let mut data = std::fs::read(&picture).unwrap();
        data.resize(size.max(data.len()), 0);
        std::fs::write(dir.join("padded.jpg"), &data).unwrap();
        covered(&ffmpeg, &input, &[&dir.join("padded.jpg")]);
        let mut file = std::fs::read(&input).unwrap();
        let at = file.windows(64).rposition(|w| w == &data[..64]).unwrap();
        match fault {
            "flat" => {
                let frame = file[at..].windows(4).position(|w| w == [0xFF, 0xC0, 0, 17]);
                file[at + frame.unwrap() + 5..][..2].fill(0);
            }
            // Its first segment is now a scan, which no frame header precedes.
            "scan" => file[at + 3] = 0xDA,
            "bmp" => {
                file[at - 5] = 27;
                file[at..][..2].copy_from_slice(b"BM");
            }
            _ => {
                // Its place in the inflated box holds a picture in the file.
                let movie = file.windows(4).position(|w| w == b"moov").unwrap() - 4;
                file[at - movie..][..1_000].copy_from_slice(&data[..1_000]);
                file = compressed(&file);
            }
        }
        std::fs::write(&input, file).unwrap();
        let warning = format!(
            "coreav ffmpeg: warning: the cover picture in stream #0:1 ({} bytes) \
             is not in the output: it could not be read\n",
            data.len()
        );
        for (args, output, warned) in [
            (&["-c", "copy"][..], "out.mkv", true),
            (&["-map", "0", "-c", "copy"], "out.mkv", true),
            (&["-map", "0:a", "-c", "copy"], "out.mkv", false),
            (&["-c:a", "copy"], "out.mkv", true),
        ] {
            let output = dir.join(output);
            let args = [args, &["-y"]].concat();
            let result = core(&input, &output, &args, &ffmpeg, true);
            let stderr = String::from_utf8(result.stderr).unwrap();
            assert!(result.status.success(), "{fault} {args:?}: {stderr}");
            let expected = if warned { &*warning } else { "" };
            assert_eq!(stderr, expected, "{fault} {args:?}");
            let (streams, _) = streams_and_data(&ffprobe, &output);
            assert_eq!(streams.as_array().unwrap().len(), 1, "{args:?}");
        }
    }
    // A listed picture whose place in the file is unknown is not copied.
    covered(&ffmpeg, &input, &[&picture]);
    let file = std::fs::read(&input).unwrap();
    std::fs::write(&input, compressed(&file)).unwrap();
    let output = dir.join("listed.mkv");
    let result = core(&input, &output, &["-map", "0", "-c", "copy"], &ffmpeg, true);
    assert_eq!(result.status.code(), Some(4));
    assert!(!output.exists());
}

#[test]
fn a_copy_that_leaves_a_cover_picture_out_names_it() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("covers-left-out");
    let small = dir.join("small.png");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=66x50"])
        .args(["-frames:v", "1", "-y"])
        .arg(&small));
    let large = |name: &str, size: usize| {
        let path = dir.join(name);
        std::fs::write(&path, png(&std::fs::read(&small).unwrap(), size)).unwrap();
        path
    };
    let most = large("most.png", 16 << 20);
    let more = large("more.png", (16 << 20) + 1);
    let input = dir.join("in.m4a");
    let one = dir.join("one.m4a");
    covered(&ffmpeg, &input, &[&more, &most, &small]);
    covered(&ffmpeg, &one, &[&more]);
    let named = |stream: u32, bytes: u32, why: &str| {
        format!(
            "coreav ffmpeg: warning: the cover picture in stream #0:{stream} \
             (png, 66x50, {bytes} bytes) is not in the output: {why}\n"
        )
    };
    let small_bytes = u32::try_from(std::fs::metadata(&small).unwrap().len()).unwrap();
    let bound = "the output holds up to 16 MiB of pictures";
    let first = named(1, 16_777_217, bound);
    let both = first.clone() + &named(3, small_bytes, bound);
    let other = "only a copy of every stream into Matroska keeps it";
    for (input, args, warnings, codecs) in [
        (&input, &["-map", "0", "-c", "copy"][..], both, "aac,png"),
        (&one, &["-c", "copy"], first, "aac"),
        (&one, &["-v", "error", "-c", "copy"], String::new(), "aac"),
        (&one, &["-map", "0:a", "-c", "copy"], String::new(), "aac"),
        (&one, &["-c:a", "copy"], named(1, 16_777_217, other), "aac"),
    ] {
        let output = dir.join("out.mkv");
        let args = [args, &["-y"]].concat();
        let result = core(input, &output, &args, &ffmpeg, true);
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{args:?}: {stderr}");
        assert_eq!(stderr, warnings, "{args:?}");
        let (streams, _) = streams_and_data(&ffprobe, &output);
        let streams = streams.as_array().unwrap().iter();
        let names: Vec<_> = streams.map(|s| s["codec_name"].as_str().unwrap()).collect();
        assert_eq!(names.join(","), codecs, "{args:?}");
    }
    let result = core(
        &one,
        &dir.join("alone.mkv"),
        &["-map", "0:v", "-c", "copy"],
        &ffmpeg,
        true,
    );
    assert_eq!(result.status.code(), Some(4));
}

/// The titles are over what is read of a text track, and FFmpeg writes them
/// again, up to 255 bytes, in the Nero list.
#[test]
fn a_copy_keeps_the_full_titles_that_fit_and_says_that_others_do_not() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("long-titles");
    let list = dir.join("titles.txt");
    let title = "t".repeat(56_000);
    let chapters = (0..80).map(|n| {
        let (start, end) = (n * 10, n * 10 + 10);
        format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={title}\n")
    });
    let chapters: String = chapters.collect();
    std::fs::write(&list, format!(";FFMETADATA1\n{chapters}")).unwrap();
    let input = dir.join("both.mov");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=1", "-i"])
        .arg(&list)
        .args(["-map", "0:a", "-c:a", "aac"])
        .arg(&input));
    let lengths = |chapters: &Value| -> Vec<usize> {
        let title = |c: &Value| c["tags"]["title"].as_str().map_or(0, str::len);
        chapters.as_array().unwrap().iter().map(title).collect()
    };
    let read = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffprobe", "-v", "error", "-show_chapters", "-of", "json"])
        .arg(&input));
    let read = lengths(&serde_json::from_slice::<Value>(&read).unwrap()["chapters"]);
    assert_eq!(read, [[56_000; 74].as_slice(), &[255; 6]].concat());

    let mut alone = std::fs::read(&input).unwrap();
    let nero = alone.windows(4).rposition(|w| w == b"chpl").unwrap();
    alone[nero..nero + 4].copy_from_slice(b"free");
    let without = dir.join("text.mov");
    std::fs::write(&without, alone).unwrap();
    for (input, wanted) in [(&input, 80), (&without, 0)] {
        for (level, lines) in [("warning", 1), ("error", 0)] {
            let output = dir.join("out.mkv");
            let args = ["-v", level, "-c", "copy", "-y"];
            let result = core(input, &output, &args, &ffmpeg, true);
            assert!(result.status.success());
            let stderr = String::from_utf8(result.stderr).unwrap();
            assert_eq!(stderr.lines().count(), lines, "{stderr}");
            let kept = lengths(&chapters_and_flags(&ffprobe, &output).0);
            assert_eq!(kept.len(), wanted);
            let full = kept.iter().take_while(|n| **n == title.len()).count();
            assert_eq!(full, wanted.min(18));
            assert!(kept[full..].iter().all(|n| *n == 0), "{kept:?}");
        }
    }
}

/// The long tag makes the source be read again, where the tag named
/// `LANGUAGE` hides the track's own.
#[test]
fn a_map_selects_by_the_tags_that_a_long_one_leaves() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("map-language");
    let head = b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0";
    let track = [
        mkv::el(0x63A2, head),
        mkv::uint(0x56AA, 6_500_000),
        mkv::uint(0x56BB, 80_000_000),
        mkv::string(0x22_B59C, "kor"),
    ];
    let long = "x".repeat(3 << 19);
    let simple = [("LANGUAGE", "eng"), ("COMMENT", &long)].map(|(name, value)| {
        let tag = [mkv::string(0x45A3, name), mkv::string(0x4487, value)];
        mkv::el(0x67C8, &mkv::cat(&tag))
    });
    let targets = mkv::el(0x63C0, &mkv::uint(0x63C5, 1_000));
    let tag = mkv::cat(&[targets, mkv::cat(&simple)]);
    let input = dir.join("in.webm");
    let entry = mkv::audio_track(1, "A_OPUS", 48_000.0, 1, &mkv::cat(&track));
    let children = [
        mkv::info(None),
        mkv::el(mkv::TRACKS, &entry),
        mkv::el(0x1254_C367, &mkv::el(0x7373, &tag)),
        mkv::cluster(0, &[mkv::simple_block(1, 0, true, &[0xFC, 1, 2])]),
    ];
    std::fs::write(&input, mkv::file("webm", &children)).unwrap();
    let output = dir.join("out.webm");
    let args = ["-map", "0:m:language:kor", "-c", "copy"];
    success(core(&input, &output, &args, &ffmpeg, true));
    let kept = tags(&ffprobe, &output);
    assert_eq!(kept[1]["COMMENT"], long.as_str());
}

#[test]
fn aac_copy_keeps_interior_samples_when_the_container_clock_shortens_a_packet() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("aac-interior-clock");
    let source = dir.join("source.mkv");
    let input = dir.join("input.mp4");
    fixture(&ffmpeg, &source, "libx264", "aac");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&source)
        .args(["-c", "copy"])
        .arg(&input));
    let bytes = std::fs::read(&input).unwrap();
    let movie = coreav_isobmff::probe(
        coreav_isobmff::SliceSource::new(&bytes),
        &coreav_isobmff::Limits::default(),
        &coreav_isobmff::Allowlist::listing(),
    )
    .unwrap();
    let audio = movie
        .tracks
        .iter()
        .find(|t| t.kind == coreav_isobmff::TrackKind::Audio)
        .unwrap();
    let mut budget = coreav_isobmff::Budget::new(&coreav_isobmff::Limits::default());
    let packets: Vec<_> = movie
        .packets(
            audio.index,
            &mut coreav_isobmff::SliceSource::new(&bytes),
            &coreav_isobmff::Limits::default(),
            &mut budget,
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(packets[1].duration, 1016);
    assert_eq!(decoded(&ffmpeg, &input, true).len(), 11_520 * 2);
    let actual = dir.join("actual.mkv");
    let expected = dir.join("expected.mkv");
    success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&expected));
    assert_eq!(decoded(&ffmpeg, &actual, true).len(), 11_520 * 2);
    equivalent(&ffmpeg, &ffprobe, &actual, &expected, true);
    assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &input));
}

#[test]
fn matroska_container_colour_survives_copy_without_changing_packets() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("colour-copy");
    for (range, extension) in [("tv", "mkv"), ("pc", "mkv"), ("tv", "mp4"), ("pc", "mp4")] {
        let name = format!("{range}-{extension}");
        let source = dir.join(format!("{name}-source.{extension}"));
        fixture(&ffmpeg, &source, "libx264", "aac");
        let input = dir.join(format!("{name}.{extension}"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&source)
            .args([
                "-c",
                "copy",
                "-color_range",
                range,
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt2020",
                "-color_trc",
                "smpte2084",
            ])
            .arg(&input));
        let declared = fields(&ffprobe, &input);
        assert_eq!(declared["streams"][0]["color_range"], range);
        assert_eq!(declared["streams"][0]["color_space"], "bt709");
        assert_eq!(declared["streams"][0]["color_primaries"], "bt2020");
        assert_eq!(declared["streams"][0]["color_transfer"], "smpte2084");
        assert_eq!(payloads(&ffprobe, &source), payloads(&ffprobe, &input));
        if extension == "mkv" {
            let bytes = std::fs::read(&input).unwrap();
            let segment = coreav_mkv::probe(
                coreav_isobmff::SliceSource::new(&bytes),
                &coreav_mkv::Limits::default(),
                &coreav_mkv::Allowlist::any(),
            )
            .unwrap();
            assert_eq!(
                segment.tracks[0].colour,
                coreav_isobmff::Color {
                    primaries: Some(9),
                    transfer: Some(16),
                    matrix: Some(1),
                    full_range: Some(range == "pc"),
                }
            );
        }
        let actual = dir.join(format!("{name}-actual.mkv"));
        let expected = dir.join(format!("{name}-expected.mkv"));
        success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&expected));
        equivalent(&ffmpeg, &ffprobe, &actual, &expected, true);
        assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &input));
    }
}

#[test]
fn a_copy_states_the_display_size_as_the_oracle_does() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("display-size");
    let stated = |file: &Path| {
        let bytes = std::fs::read(file).unwrap();
        let segment = coreav_mkv::probe(
            coreav_mkv::SliceSource::new(&bytes),
            &coreav_mkv::Limits::default(),
            &coreav_mkv::Allowlist::any(),
        )
        .unwrap();
        let video = segment.tracks[0].video.as_ref().unwrap();
        (
            video.display_width,
            video.display_height,
            video.display_unit,
        )
    };
    for (codec, sources, outputs) in [
        ("libx264", ["mkv", "mp4"], &["mkv"][..]),
        ("libvpx-vp9", ["webm", "mp4"], &["mkv", "webm"]),
    ] {
        for (n, shape) in ["0", "1", "10/11", "4/3", "1/3"].into_iter().enumerate() {
            for source in sources {
                let input = dir.join(format!("{codec}-{n}.{source}"));
                run(Command::new(&ffmpeg)
                    .args(["-v", "error", "-f", "lavfi", "-i"])
                    .arg("color=s=176x144:r=25:d=0.08")
                    .args(["-vf", &format!("setsar={shape}"), "-c:v", codec])
                    .arg(&input));
                for output in outputs {
                    let name = format!("{codec}-{n}-{source}");
                    let actual = dir.join(format!("{name}-actual.{output}"));
                    let expected = dir.join(format!("{name}-expected.{output}"));
                    success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
                    run(Command::new(&ffmpeg)
                        .args(["-v", "error", "-i"])
                        .arg(&input)
                        .args(["-c", "copy"])
                        .arg(&expected));
                    assert_eq!(
                        stated(&actual),
                        stated(&expected),
                        "{name}.{output} {shape}"
                    );
                }
            }
        }
    }
}

/// Square pixels, others, an unknown shape, and no display size at all, as in
/// the files that Chrome records.
#[test]
fn a_copy_to_mp4_states_the_pixel_shape_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("pixel-shape");
    let shape = |file: &Path| {
        run(Command::new(&ffprobe)
            .args(["-v", "error", "-of", "csv", "-show_entries"])
            .arg("stream=sample_aspect_ratio,display_aspect_ratio")
            .arg(file))
    };
    for codec in ["libx264", "libvpx-vp9"] {
        for (sar, recorded) in [("0", false), ("0", true), ("1", false), ("4/3", false)] {
            let input = dir.join("in.mkv");
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("color=s=176x144:r=25:d=0.08")
                .args(["-vf", &format!("setsar={sar}"), "-c:v", codec])
                .arg(&input));
            if recorded {
                let mut bytes = std::fs::read(&input).unwrap();
                let unknown = b"\x54\xb2\x81\x04";
                let at = bytes.windows(4).position(|at| at == unknown).unwrap();
                bytes[at + 3] = 0;
                std::fs::write(&input, bytes).unwrap();
            }
            let (mut mine, mut theirs) = (input.clone(), input);
            for copy in ["first.mp4", "second.mp4", "third.mkv"] {
                let actual = dir.join(format!("actual-{copy}"));
                let expected = dir.join(format!("expected-{copy}"));
                let _ = std::fs::remove_file(&actual);
                success(core(&mine, &actual, &["-c", "copy"], &ffmpeg, true));
                run(Command::new(&ffmpeg)
                    .args(["-v", "error", "-y", "-i"])
                    .arg(&theirs)
                    .args(["-c", "copy"])
                    .arg(&expected));
                assert_eq!(
                    String::from_utf8_lossy(&shape(&actual)),
                    String::from_utf8_lossy(&shape(&expected)),
                    "{codec} {sar} {recorded} {copy}"
                );
                (mine, theirs) = (actual, expected);
            }
        }
    }
}

/// Neither the `pasp` nor the track header of the MP4 file states the shape.
#[test]
fn a_shape_that_only_the_stream_states_survives_a_copy_through_matroska() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("stream-shape");
    let input = dir.join("in.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("color=s=176x144:r=25:d=0.08")
        .args(["-vf", "setsar=4/3", "-c:v", "libx264"])
        .arg(&input));
    let mut bytes = std::fs::read(&input).unwrap();
    let find = |bytes: &[u8], kind: &[u8]| bytes.windows(4).position(|at| at == kind).unwrap();
    let pasp = find(&bytes, b"pasp");
    bytes[pasp..pasp + 4].copy_from_slice(b"free");
    let size = find(&bytes, b"tkhd") + 80;
    bytes[size..size + 4].copy_from_slice(&(176_u32 << 16).to_be_bytes());
    bytes[size + 4..size + 8].copy_from_slice(&(144_u32 << 16).to_be_bytes());
    std::fs::write(&input, bytes).unwrap();
    let (matroska, back) = (dir.join("copy.mkv"), dir.join("back.mp4"));
    success(core(&input, &matroska, &["-c", "copy"], &ffmpeg, true));
    success(core(&matroska, &back, &["-c", "copy"], &ffmpeg, true));
    for file in [&input, &matroska, &back] {
        let shape = run(Command::new(&ffprobe)
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries"])
            .arg("stream=sample_aspect_ratio")
            .arg(file));
        let shape = String::from_utf8_lossy(&shape);
        assert_eq!(shape.trim(), "4:3", "{}", file.display());
    }
}

#[test]
fn a_picture_whose_container_states_another_size_is_reported_and_copied_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("stream-size");
    let entries =
        "stream=width,height,coded_width,coded_height,sample_aspect_ratio,display_aspect_ratio";
    let args = ["-v", "error", "-show_entries", entries, "-of", "json"];
    let reported = |file: &Path| {
        let expected = run(Command::new(&ffprobe).args(args).arg(file));
        let actual = run(Command::new(env!("CARGO_BIN_EXE_coreav"))
            .arg("ffprobe")
            .args(args)
            .arg(file)
            .env("COREAV_FALLBACK", "off"));
        let [actual, expected] =
            [actual, expected].map(|json| serde_json::from_slice::<Value>(&json).unwrap());
        assert_eq!(actual["streams"], expected["streams"], "{}", file.display());
    };
    let names = |probe: &mut Command, file: &Path| {
        let json = run(probe
            .args([
                "-v",
                "error",
                "-show_format",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(file)
            .env("COREAV_FALLBACK", "off"));
        let document: Value = serde_json::from_slice(&json).unwrap();
        [&document["format"], &document["streams"][0]].map(|section| {
            let section = section.as_object().unwrap();
            section.keys().cloned().collect::<Vec<_>>()
        })
    };
    let stated = |file: &Path| {
        let bytes = std::fs::read(file).unwrap();
        let segment = coreav_mkv::probe(
            coreav_mkv::SliceSource::new(&bytes),
            &coreav_mkv::Limits::default(),
            &coreav_mkv::Allowlist::any(),
        )
        .unwrap();
        let video = segment.tracks[0].video.as_ref().unwrap();
        (
            (video.pixel_width, video.pixel_height),
            (video.display_width, video.display_height),
            video.display_unit,
        )
    };
    let crop = ["-x264-params", "crop-rect=0,0,14,14"];
    let inner = ["-x264-params", "crop-rect=2,2,0,0"];
    let hevc = ["-x265-params", "log-level=none"];
    for (name, size, shape, codec, options) in [
        ("whole", "192x160", "4/3", "libx264", &[][..]),
        ("unstated", "192x160", "0", "libx264", &[][..]),
        ("crop", "192x160", "4/3", "libx264", &crop[..]),
        ("inner", "192x160", "4/3", "libx264", &inner[..]),
        ("hevc", "190x158", "4/3", "libx265", &hevc[..]),
    ] {
        let source = dir.join(format!("{name}.mp4"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("color=s={size}:r=25:d=0.08"))
            .args(["-vf", &format!("setsar={shape}"), "-threads", "1"])
            .args(["-c:v", codec])
            .args(options)
            .arg(&source));
        let mp4 = std::fs::read(&source).unwrap();
        let entry = mp4.windows(4).position(|kind| kind == b"stsd").unwrap() + 16;
        let mut inputs = Vec::new();
        let mkv = dir.join(format!("{name}.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&source)
            .args(["-c", "copy"])
            .arg(&mkv));
        if name == "whole" {
            // A stream that leaves out its cropping, as some encoders do.
            let uncropped = dir.join("uncropped.mkv");
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("color=s=192x152:r=25:d=0.08")
                .args(["-vf", "setsar=4/3", "-c:v", "libx264"])
                .arg(dir.join("cropped.mp4")));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(dir.join("cropped.mp4"))
                .args(["-c", "copy", "-bsf:v", "h264_metadata=crop_bottom=0"])
                .arg(&uncropped));
            let bytes = std::fs::read(&uncropped).unwrap();
            inputs.push(("uncropped.mkv".to_owned(), bytes));
        }
        let mkv = std::fs::read(&mkv).unwrap();
        // PixelWidth and PixelHeight, one byte each.
        let pixels = mkv
            .windows(6)
            .position(|at| matches!(at, [0xB0, 0x81, _, 0xBA, 0x81, _]))
            .unwrap();
        for (width, height) in [(192u8, 160u8), (178, 145), (176, 160), (208, 176)] {
            let mut bytes = mp4.clone();
            bytes[entry + 28..entry + 32].copy_from_slice(&[0, width, 0, height]);
            inputs.push((format!("{name}-{width}x{height}.mp4"), bytes));
        }
        for (width, height) in [(192, 160), (190, 160), (208, 176)] {
            let mut bytes = mkv.clone();
            bytes[pixels + 2] = width;
            bytes[pixels + 5] = height;
            inputs.push((format!("{name}-{width}x{height}.mkv"), bytes));
        }
        for (name, bytes) in inputs {
            let input = dir.join(&name);
            std::fs::write(&input, bytes).unwrap();
            reported(&input);
            if name.starts_with("crop") && name.ends_with(".mp4") {
                let mut coreav = Command::new(env!("CARGO_BIN_EXE_coreav"));
                let actual = names(coreav.arg("ffprobe"), &input);
                assert_eq!(actual, names(&mut Command::new(&ffprobe), &input), "{name}");
            }
            let actual = dir.join(format!("{name}-actual.mkv"));
            let expected = dir.join(format!("{name}-expected.mkv"));
            success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&input)
                .args(["-c", "copy"])
                .arg(&expected));
            assert_eq!(stated(&actual), stated(&expected), "{name}");
            reported(&actual);
            let again = dir.join(format!("{name}-again.mkv"));
            success(core(&actual, &again, &["-c", "copy"], &ffmpeg, true));
            assert_eq!(stated(&again), stated(&actual), "{name} copied twice");
        }
    }
}

#[test]
fn explicit_formats_and_audio_only_extension_select_the_container() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("formats");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "aac");
    let actual = dir.join("out.bin");
    let expected = dir.join("expected.mkv");
    success(core(
        &input,
        &actual,
        &["-c", "copy", "-f", "matroska"],
        &ffmpeg,
        true,
    ));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&expected));
    equivalent(&ffmpeg, &ffprobe, &actual, &expected, true);
    assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &expected));
    let actual = dir.join("audio.mka");
    let expected = dir.join("expected.mka");
    success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&expected));
    assert_eq!(fields(&ffprobe, &actual), fields(&ffprobe, &expected));
    assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &expected));
    assert_eq!(
        decoded(&ffmpeg, &actual, true),
        decoded(&ffmpeg, &expected, true)
    );
}

#[test]
fn iso_opus_keeps_the_declared_edit_end_instead_of_decoding_the_padded_tail() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("iso-opus");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "libopus");
    let actual = dir.join("actual.mkv");
    let copied = dir.join("oracle.mkv");
    success(core(&input, &actual, &["-c", "copy"], &ffmpeg, true));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&copied));
    let bytes = std::fs::read(&input).unwrap();
    let movie = coreav_isobmff::probe(
        coreav_isobmff::SliceSource::new(&bytes),
        &coreav_isobmff::Limits::default(),
        &coreav_isobmff::Allowlist::listing(),
    )
    .unwrap();
    let audio = movie
        .tracks
        .iter()
        .find(|t| t.kind == coreav_isobmff::TrackKind::Audio)
        .unwrap();
    let (_, end) = audio.presentation(movie.timescale).unwrap();
    assert_eq!(end.num * 48_000, i128::from(end.den) * 11_520);
    let output = decoded(&ffmpeg, &actual, true);
    let oracle = decoded(&ffmpeg, &copied, true);
    assert_eq!(output.len(), 11_520 * 2);
    assert_eq!(oracle.len(), output.len() + 648 * 2);
    assert_eq!(output, oracle[..output.len()]);
    assert_eq!(fields(&ffprobe, &actual), fields(&ffprobe, &copied));
    assert_eq!(payloads(&ffprobe, &actual), payloads(&ffprobe, &copied));
    assert_eq!(
        decoded(&ffmpeg, &actual, false),
        decoded(&ffmpeg, &copied, false)
    );
    assert!(
        packets(&ffprobe, &actual)
            .last()
            .unwrap()
            .contains("discard_padding=648")
    );
}

#[test]
fn iso_opus_edit_starting_before_preskip_keeps_its_leading_samples() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("iso-opus-media-time");
    let source = dir.join("source.mp4");
    run(Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.24",
            "-c:a",
            "libopus",
            "-y",
        ])
        .arg(&source));
    let original = std::fs::read(&source).unwrap();
    let body = |name: &[u8]| original.windows(4).position(|w| w == name).unwrap() + 4;
    let (elst, dops) = (body(b"elst"), body(b"dOps"));
    assert_eq!(original[elst..elst + 8], [0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(original[elst + 12..elst + 16], 312u32.to_be_bytes());
    assert_eq!(original[dops + 2..dops + 4], 312u16.to_be_bytes());
    let variant = |name: &str, edit: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = original.clone();
        edit(&mut bytes);
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let edited = variant("edited.mp4", &|b| b[elst + 12..elst + 16].fill(0));
    let complete = variant("complete.mp4", &|b| {
        b[elst - 12..elst - 8].copy_from_slice(b"free");
        b[dops + 2..dops + 4].fill(0);
    });
    let complete = decoded(&ffmpeg, &complete, true);
    let copy = |input: &Path, name: &str| {
        let output = dir.join(name);
        success(core(input, &output, &["-c", "copy"], &ffmpeg, true));
        decoded(&ffmpeg, &output, true)
    };
    assert_eq!(copy(&source, "control.mkv"), complete[312 * 2..11_832 * 2]);
    let actual = copy(&edited, "actual.mkv");
    assert_eq!(actual, complete[..11_520 * 2]);
    let copied = dir.join("oracle.mkv");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&edited)
        .args(["-c", "copy"])
        .arg(&copied));
    assert_eq!(decoded(&ffmpeg, &copied, true), actual[312 * 2..]);
}

#[cfg(feature = "native-h264")]
#[test]
fn h264_transcode_writes_matroska_with_copied_audio() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "aac");
    let args = [
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "23",
        "-threads",
        "1",
        "-c:a",
        "copy",
    ];
    let actual = dir.join("actual.mkv");
    let expected = dir.join("expected.mkv");
    success(core(&input, &actual, &args, &ffmpeg, false));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(args)
        .arg(&expected));
    let mut actual_fields = fields(&ffprobe, &actual);
    let mut expected_fields = fields(&ffprobe, &expected);
    actual_fields["streams"][0]
        .as_object_mut()
        .unwrap()
        .remove("extradata_size");
    expected_fields["streams"][0]
        .as_object_mut()
        .unwrap()
        .remove("extradata_size");
    assert_eq!(actual_fields, expected_fields);
    assert_eq!(
        payloads(&ffprobe, &actual).get(&1),
        payloads(&ffprobe, &expected).get(&1)
    );
    assert_eq!(packets(&ffprobe, &actual), packets(&ffprobe, &expected));
    assert_eq!(
        decoded(&ffmpeg, &actual, false),
        decoded(&ffmpeg, &expected, false)
    );
    assert_eq!(
        decoded(&ffmpeg, &actual, true),
        decoded(&ffmpeg, &expected, true)
    );
}

/// The `ENCODER` and `DURATION` tags of each stream, the latter in
/// milliseconds.
#[cfg(feature = "native-h264")]
fn encoders_and_ends(ffprobe: &Path, path: &Path) -> Vec<(String, i64)> {
    let entries = "stream=index:stream_tags=ENCODER,DURATION";
    let read = run(Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", entries, "-of", "json"])
        .arg(path));
    let value: Value = serde_json::from_slice(&read).unwrap();
    let streams = value["streams"].as_array().unwrap().iter();
    let texts = streams.map(|stream| {
        let tag = |name: &str| stream["tags"][name].as_str().unwrap_or_default().to_owned();
        let seconds = tag("DURATION");
        let seconds: f64 = seconds.rsplit(':').next().unwrap().parse().unwrap();
        (tag("ENCODER"), (seconds * 1_000.0).round() as i64)
    });
    texts.collect()
}

#[cfg(all(feature = "native-h264", feature = "aac"))]
#[test]
fn an_encode_to_matroska_keeps_tags_and_dispositions_as_the_oracle_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode-tags");
    let lyrics = "l".repeat(3 << 19);
    let metadata = dir.join("tags.txt");
    let file_tags = "title=Name\nartist=A\ncomment-deu=C\ntrack=3/7\nencoder=old\n";
    std::fs::write(
        &metadata,
        format!(";FFMETADATA1\n{file_tags}lyrics={lyrics}\n"),
    )
    .unwrap();
    for source in ["mp4", "mkv", "mov"] {
        let input = dir.join(format!("in.{source}"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
            .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map", "1", "-map", "1", "-map_metadata", "2"])
            .args(["-c:v", "libx264", "-bf", "0", "-c:a", "aac"])
            .args(["-metadata:s:v", "title=Picture"])
            .args(["-metadata:s:a:0", "title=First"])
            .args(["-metadata:s:a:0", "language=kor"])
            .args(["-metadata", "creation_time=2026-01-02T03:04:05Z"])
            .args(["-disposition", "0"])
            .args(["-disposition:a:0", "forced+hearing_impaired+original"])
            .args(["-disposition:a:1", "dub+comment"])
            .arg(&input));
        for (name, args) in [
            ("copy", &["-map", "0:v", "-map", "0:a", "-c:a", "copy"][..]),
            ("aac", &["-c:a", "aac"]),
            ("video", &["-an"]),
        ] {
            let args = [&["-c:v", "libx264", "-preset", "ultrafast"], args].concat();
            let actual = dir.join(format!("{source}-{name}.mkv"));
            let expected = dir.join(format!("{source}-{name}-expected.mkv"));
            success(core(&input, &actual, &args, &ffmpeg, false));
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&input)
                .args(&args)
                .arg(&expected));
            let kept = tags(&ffprobe, &actual);
            assert_eq!(kept, tags(&ffprobe, &expected), "{source} {name}");
            assert_eq!(kept[0]["title"], "Name", "{source} {name}");
            // FFmpeg writes no lyrics into MOV.
            let long = kept[0].get("LYRICS").is_some_and(|text| *text == lyrics);
            assert_eq!(long, source != "mov", "{source} {name}");
            assert_eq!(
                chapters_and_flags(&ffprobe, &actual),
                chapters_and_flags(&ffprobe, &expected),
                "{source} {name}"
            );
            let (streams, wanted) = (
                encoders_and_ends(&ffprobe, &actual),
                encoders_and_ends(&ffprobe, &expected),
            );
            assert_eq!(streams.len(), wanted.len(), "{source} {name}");
            assert_eq!(streams[0], ("CoreAV libx264".to_owned(), 1_000));
            assert_eq!(wanted[0].1, 1_000);
            match name {
                "aac" => {
                    assert_eq!(streams[1].0, "CoreAV aac", "{source}");
                    assert_eq!(streams[1].1, wanted[1].1, "{source}");
                }
                // A copied stream keeps the name of its encoder.
                "copy" => {
                    let names = |s: &[(String, i64)]| [s[1].0.clone(), s[2].0.clone()];
                    assert_eq!(names(&streams), names(&wanted), "{source}");
                }
                _ => {}
            }
        }
    }
}

/// Matroska states the names of the tags that every MP4 file has in upper case.
#[cfg(all(feature = "native-h264", feature = "aac"))]
#[test]
fn a_matroska_file_made_from_mp4_encodes_natively_as_the_mp4_does() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode-again");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "aac");
    let encode = ["-c:v", "libx264", "-c:a", "copy"];
    let (ours, copy, oracle) = (
        dir.join("ours.mkv"),
        dir.join("copy.mkv"),
        dir.join("oracle.mkv"),
    );
    success(core(&input, &ours, &encode, &ffmpeg, false));
    success(core(&input, &copy, &["-c", "copy"], &ffmpeg, false));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(encode)
        .arg(&oracle));
    for source in [&input, &ours, &copy, &oracle] {
        let named = tags(&ffprobe, source)[1].contains_key("HANDLER_NAME");
        assert_eq!(named, source != &input, "{source:?}");
        let actual = source.with_extension("m4a");
        let expected = source.with_extension("expected.m4a");
        let args = ["-vn", "-c:a", "aac"];
        success(core(source, &actual, &args, &ffmpeg, false));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(source)
            .args(args)
            .arg(&expected));
        assert_eq!(
            tags(&ffprobe, &actual),
            tags(&ffprobe, &expected),
            "{source:?}"
        );
    }
}

/// FFmpeg counts from the start of the file, not from the delay before the
/// sound, and moves each picture to a frame of the source's rate.
#[cfg(feature = "native-h264")]
#[test]
fn an_ffv1_encode_has_the_oracles_tags() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("ffv1-tags");
    let [mp4, bare, copy, encode, late] =
        ["in.mp4", "bare.mkv", "copy.mkv", "encode.mkv", "late.mkv"].map(|name| dir.join(name));
    let ffv1 = ["-an", "-c:v", "ffv1"];
    fixture(&ffmpeg, &mp4, "libx264", "aac");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .args(["color=s=32x32:r=25:d=0.2", "-c:v", "libx264"])
        .arg(&bare));
    success(core(&mp4, &copy, &["-c", "copy"], &ffmpeg, false));
    let args = ["-c:v", "libx264", "-c:a", "copy"];
    success(core(&mp4, &encode, &args, &ffmpeg, false));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=1", "-itsoffset"])
        .args(["0.51", "-f", "lavfi", "-i", "color=s=32x32:r=30:d=0.2"])
        .args(["-c:v", "libx264", "-c:a", "aac"])
        .arg(&late));
    for source in [&mp4, &bare, &copy, &encode, &late] {
        let actual = source.with_extension("actual.mkv");
        let expected = source.with_extension("expected.mkv");
        success(core(source, &actual, &ffv1, &ffmpeg, false));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(source)
            .args(ffv1)
            .arg(&expected));
        let read = |path: &Path| {
            let default = run(Command::new(&ffprobe)
                .args(["-v", "error", "-show_entries", "stream_disposition=default"])
                .arg(path));
            let times = run(Command::new(&ffprobe)
                .args(["-v", "error", "-show_entries", "packet=pts,duration"])
                .args(["-of", "csv=p=0"])
                .arg(path));
            (tags(&ffprobe, path), default, times)
        };
        assert_eq!(read(&actual), read(&expected), "{source:?}");
        let end = encoders_and_ends(&ffprobe, &expected)[0].1;
        let written = encoders_and_ends(&ffprobe, &actual);
        assert_eq!(written, [("CoreAV ffv1".to_owned(), end)], "{source:?}");
    }

    let mut bytes = std::fs::read(&encode).unwrap();
    let limits = coreav_mkv::Limits::default();
    let source = coreav_mkv::SliceSource::new(&bytes);
    let segment = coreav_mkv::probe(source, &limits, &coreav_mkv::Allowlist::any()).unwrap();
    let last = (segment.packets(coreav_mkv::SliceSource::new(&bytes), &limits))
        .map(Result::unwrap)
        .filter(|packet| packet.track == 0)
        .last()
        .unwrap();
    let (start, end) = (last.offset as usize, (last.offset + last.size()) as usize);
    bytes[start + 4..end].fill(0xff);
    let damaged = dir.join("damaged.mkv");
    std::fs::write(&damaged, bytes).unwrap();
    let refused = core(&damaged, &dir.join("no.mkv"), &ffv1, &ffmpeg, false);
    assert_eq!(refused.status.code(), Some(4), "{refused:?}");

    let metadata = dir.join("tags.txt");
    let title = "t".repeat(3 << 19);
    std::fs::write(&metadata, format!(";FFMETADATA1\ntitle={title}\n")).unwrap();
    let long = dir.join("long.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&mp4)
        .arg("-i")
        .arg(&metadata)
        .args(["-map_metadata", "1", "-c", "copy"])
        .arg(&long));
    let result = core(&long, &dir.join("long.mkv"), &ffv1, &ffmpeg, false);
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("some tags"));
}

/// What a source says of its own encoding is false for a stream that is encoded
/// again. FFmpeg copies it.
#[cfg(all(feature = "native-h264", feature = "aac", feature = "libopus"))]
#[test]
fn an_encode_drops_what_the_source_says_of_its_own_encoding() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode-stale");
    let input = dir.join("in.mkv");
    let stale = [
        "BPS",
        "BPS-eng",
        "NUMBER_OF_FRAMES",
        "NUMBER_OF_BYTES-eng",
        "_STATISTICS_TAGS",
        "_STATISTICS_WRITING_APP-eng",
        "DURATION-eng",
        "ENCODER-eng",
    ];
    let mut command = Command::new(&ffmpeg);
    command
        .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
        .args(["-f", "lavfi", "-i", "sine=d=1", "-c:v", "libx264"])
        .args(["-bf", "0", "-c:a", "aac", "-metadata", "iTunSMPB= 00000000"])
        .args(["-metadata", "DURATION-eng=stale"]);
    for name in stale.iter().chain(&["MOOD", "MOOD-eng"]) {
        command.args(["-metadata:s", &format!("{name}=stale")]);
    }
    run(command.arg(&input));
    let video = ["-c:v", "libx264", "-preset", "ultrafast"];
    let left = |path: &Path| {
        let mut named = Vec::new();
        for of in tags(&ffprobe, path) {
            let is_stale = |name: &&String| stale.iter().any(|s| s.eq_ignore_ascii_case(name));
            let kept = |k: &String| ["MOOD", "MOOD-ENG", "ITUNSMPB", "MAJOR_BRAND"].contains(&&**k);
            assert!(of.len() < 2 || of.keys().any(kept), "{path:?}: {of:?}");
            named.push((
                of.keys().filter(is_stale).count(),
                of.keys().any(|k| k.eq_ignore_ascii_case("iTunSMPB")),
            ));
        }
        named
    };
    for (output, args, wanted) in [
        (
            "copy.mkv",
            &["-c:a", "copy"][..],
            vec![(0, true), (0, false), (8, false)],
        ),
        (
            "aac.mkv",
            &["-c:a", "aac"],
            vec![(0, false), (0, false), (0, false)],
        ),
        ("none.mkv", &["-an"], vec![(0, false), (0, false)]),
    ] {
        let output = dir.join(output);
        success(core(
            &input,
            &output,
            &[&video, args].concat(),
            &ffmpeg,
            false,
        ));
        assert_eq!(left(&output), wanted, "{output:?}");
    }
    let mp4 = dir.join("in.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy", "-movflags", "use_metadata_tags"])
        .arg(&mp4));
    for (output, audio, kept) in [
        ("mp4-copy.mkv", &["-c:a", "copy"][..], true),
        ("mp4-none.mkv", &["-an"], false),
    ] {
        let output = dir.join(output);
        let args = [&video, audio].concat();
        success(core(&mp4, &output, &args, &ffmpeg, false));
        assert_eq!(left(&output)[0], (0, kept), "{output:?}");
    }
    let sound = dir.join("sound.mkv");
    run(Command::new(&ffmpeg)
        .args([
            "-v", "error", "-f", "lavfi", "-i", "sine=d=1", "-c:a", "aac",
        ])
        .args([
            "-metadata",
            "iTunSMPB= 00000000",
            "-metadata:s",
            "BPS=stale",
        ])
        .args(["-metadata", "NUMBER_OF_BYTES=stale"])
        .args([
            "-metadata:s",
            "NUMBER_OF_FRAMES=stale",
            "-metadata",
            "artist=A",
        ])
        .arg(&sound));
    for output in ["alone.mka", "alone.webm", "alone.ogg", "alone.opus"] {
        let output = dir.join(output);
        success(core(&sound, &output, &["-c:a", "libopus"], &ffmpeg, false));
        let read = run(Command::new(&ffprobe)
            .args(["-v", "error", "-show_entries", "format_tags:stream_tags"])
            .arg(&output));
        let read = String::from_utf8(read).unwrap().to_ascii_uppercase();
        assert!(read.contains("ARTIST=A"), "{output:?}: {read}");
        for name in ["STALE", "BPS", "NUMBER_OF_FRAMES", "ITUNSMPB"] {
            assert!(!read.contains(name), "{output:?}: {read}");
        }
    }
}

/// MP4 output holds 16 MiB of the tags of a Matroska source.
#[test]
fn an_mp4_file_that_leaves_matroska_tags_out_says_so_unless_told_not_to() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("mp4-left-out");
    let metadata = dir.join("tags.txt");
    let input = dir.join("in.mkv");
    for (length, level, lines) in [
        (15 << 20, "warning", 0),
        (17 << 20, "warning", 1),
        (17 << 20, "error", 0),
    ] {
        let lyrics = "l".repeat(length);
        let text = format!(";FFMETADATA1\ntitle=T\nlyrics={lyrics}\n");
        std::fs::write(&metadata, text).unwrap();
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["color=s=32x32:r=25:d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map_metadata", "1", "-c:v", "libx264"])
            .arg(&input));
        let mut jobs = vec![vec!["-c", "copy"]];
        if cfg!(feature = "native-h264") {
            jobs.push(vec!["-c:v", "libx264", "-preset", "ultrafast"]);
        }
        for (n, job) in jobs.iter().enumerate() {
            let output = dir.join(format!("{length}-{level}-{n}.mp4"));
            let args = [&["-v", level], &job[..]].concat();
            let result = core(&input, &output, &args, &ffmpeg, n == 0);
            assert!(result.status.success(), "{job:?}");
            let warned = String::from_utf8_lossy(&result.stderr);
            assert_eq!(warned.lines().count(), lines, "{job:?}: {warned}");
            assert_eq!(warned.contains("some tags"), lines == 1, "{job:?}");
            let read = tags(&ffprobe, &output);
            assert_eq!(read[0]["title"], "T", "{job:?}");
            assert_eq!(read[0].contains_key("lyrics"), length < 16 << 20, "{job:?}");
        }
    }
}

/// Matroska and MP4 ask for UTF-8, so the invalid bytes that FFmpeg copies are
/// replaced, as its own reader shows them.
#[test]
fn matroska_tags_that_are_not_utf8_reach_mp4_with_a_warning() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("mp4-not-utf8");
    for (n, tag) in [
        ["-metadata", "artist=Caf~"],
        ["-metadata:s:v", "title=Caf~"],
        ["-metadata:s:v", "handler_name=Caf~"],
        ["-metadata:s:v", "encoder=Caf~"],
        ["-metadata", "mood=Caf~"],
    ]
    .iter()
    .enumerate()
    {
        let input = dir.join(format!("{n}.mkv"));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .args(["color=s=32x32:r=25:d=1", "-c:v", "libx264"])
            .args(tag)
            .arg(&input));
        let valid = std::fs::read(&input).unwrap();
        let place = valid.windows(4).position(|text| text == b"Caf~").unwrap();
        let mut bytes = valid;
        bytes[place + 3] = 0xe9;
        std::fs::write(&input, bytes).unwrap();
        let [output, reference] = ["ours", "pin"].map(|name| dir.join(format!("{n}-{name}.mp4")));
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .arg(&reference));
        for (level, warns) in [("error", false), ("warning", n < 4)] {
            let args = ["-y", "-v", level, "-c", "copy"];
            let result = core(&input, &output, &args, &ffmpeg, true);
            assert!(result.status.success(), "{tag:?}");
            let warned = String::from_utf8_lossy(&result.stderr);
            assert_eq!(warned.contains("not UTF-8"), warns, "{tag:?}: {warned}");
            assert_eq!(warned.lines().count(), usize::from(warns), "{tag:?}");
            let written = std::fs::read(&output).unwrap();
            let text = "Caf\u{fffd}".as_bytes();
            let has = written.windows(text.len()).any(|part| part == text);
            assert_eq!(has, n < 4, "{tag:?}");
            let [ours, theirs] = [&output, &reference].map(|path| {
                let read = |name| {
                    tags(&ffprobe, path)
                        .iter()
                        .find_map(|t| t.get(name).cloned())
                };
                ["artist", "title", "handler_name"].map(read)
            });
            assert_eq!(ours, theirs, "{tag:?}");
        }
    }
}

#[cfg(feature = "native-h264")]
#[test]
fn a_command_counts_the_tags_that_are_not_utf8_once() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("count-not-utf8");
    // FFV1 takes a source with few other tags than its brands.
    let [songs, brands] = [["artist", "mood"], ["major_brand", "compatible_brands"]].map(|names| {
        let input = dir.join(format!("{}.mkv", names[0]));
        let mut source = Command::new(&ffmpeg);
        source.args(["-v", "error", "-f", "lavfi", "-i"]).args([
            "color=s=32x32:r=25:d=1",
            "-c:v",
            "libx264",
        ]);
        for name in names {
            source.args(["-metadata", &format!("{name}=Caf~")]);
        }
        run(source.arg(&input));
        let mut bytes = std::fs::read(&input).unwrap();
        while let Some(place) = bytes.windows(4).position(|text| text == b"Caf~") {
            bytes[place + 3] = 0xe9;
        }
        std::fs::write(&input, bytes).unwrap();
        input
    });
    let encode = ["-c:v", "libx264"];
    let copy = ["-c", "copy"];
    let cases: [(&[&str], &[&str], Option<&str>); 7] = [
        (&copy, &["a.mkv"], Some("2 texts have")),
        (&encode, &["b.mkv"], Some("2 texts have")),
        (&["-c:v", "ffv1"], &["c.mkv"], Some("2 texts have")),
        (&copy, &["d.mp4"], Some("1 text has")),
        (&encode, &["e.mp4"], Some("1 text has")),
        (&copy, &["f.mp4", "g.mkv", "h.mkv"], Some("2 texts have")),
        (&encode, &["i.m3u8"], None),
    ];
    for (codec, outputs, count) in cases {
        let input = if codec.contains(&"ffv1") {
            &brands
        } else {
            &songs
        };
        for level in ["warning", "error"] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
            command
                .args(["ffmpeg", "-y", "-v", level, "-i"])
                .arg(input)
                .env("COREAV_FFMPEG", &ffmpeg)
                .env("COREAV_FALLBACK", "off");
            for output in outputs {
                command.args(codec).arg(dir.join(output));
            }
            let result = command.output().unwrap();
            let warned = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{outputs:?}: {warned}");
            let line = count.filter(|_| level == "warning").map(|count| {
                format!("coreav ffmpeg: warning: {count} the character U+FFFD in the output, in place of bytes that are not UTF-8")
            });
            let lines: Vec<_> = warned.lines().collect();
            assert_eq!(
                lines,
                line.as_deref().into_iter().collect::<Vec<_>>(),
                "{outputs:?}"
            );
        }
    }
}

/// Both probes take a name of up to four bytes for Mac OS Roman.
#[test]
fn a_short_track_name_is_read_whole_from_mp4() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("short-names");
    let names = ["日", "é", "éa", "日a", "😀", "abc", "日ab"];
    let [mkv, mp4] = ["in.mkv", "in.mp4"].map(|name| dir.join(name));
    let mut source = Command::new(&ffmpeg);
    source.args(["-v", "error", "-f", "lavfi", "-i"]);
    source.args(["color=s=32x32:r=25:d=1", "-c:v", "libx264", "-g", "5"]);
    for (n, name) in names.iter().enumerate() {
        source.args(["-map", "0:v"]);
        source.args([&format!("-metadata:s:{n}"), &format!("title={name}")]);
    }
    run(source.arg(&mkv));
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&mkv)
        .args(["-map", "0", "-c", "copy"])
        .arg(&mp4));
    let args = ["-y", "-map", "0", "-c", "copy"];
    let cut = ["-y", "-map", "0:0", "-t", "0.5", "-c", "copy"];
    for (n, (input, args, names)) in [
        (&mkv, &args[..], &names[..]),
        (&mp4, &args, &names),
        (&mp4, &cut, &names[..1]),
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.join(format!("{n}.mp4"));
        let result = core(input, &output, args, &ffmpeg, true);
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{n}: {said}");
        let read: Vec<_> = tags(&ffprobe, &output)
            .iter()
            .filter_map(|tags| tags.get("name").cloned())
            .collect();
        assert_eq!(read, names, "{n}");
        let own = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffprobe", "-v", "error", "-show_entries"])
            .args(["stream_tags=name", "-of", "csv=p=0"])
            .arg(&output)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        let own = String::from_utf8(own.stdout).unwrap();
        assert_eq!(own.lines().collect::<Vec<_>>(), names, "{n}");
    }
}

/// Our readers cut a handler's name at 256 bytes, also within a character.
/// `ffprobe` takes the first two bytes of a track's name for a length where the
/// name is that long.
#[test]
fn a_name_that_is_too_long_to_read_back_is_left_out_with_a_warning() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("long-names");
    let metadata = dir.join("tags.txt");
    let input = dir.join("in.mkv");
    let [first, second] = ["first.mp4", "second.mp4"].map(|name| dir.join(name));
    let copy = ["-y", "-c", "copy"];
    for (tag, name, end, length, fits) in [
        ("handler_name", "handler_name", "n", 255, true),
        ("handler_name", "handler_name", "n", 256, true),
        ("handler_name", "handler_name", "n", 257, false),
        ("handler_name", "handler_name", "日", 256, true),
        ("handler_name", "handler_name", "日", 257, false),
        ("title", "name", "n", 28_269, true),
        ("title", "name", "n", 28_270, false),
    ] {
        let text = "n".repeat(length - end.len()) + end;
        std::fs::write(&metadata, format!(";FFMETADATA1\n[STREAM]\n{tag}={text}\n")).unwrap();
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["color=s=32x32:r=25:d=1", "-i"])
            .arg(&metadata)
            .args(["-map", "0", "-map_metadata:s:v", "1:s:0"])
            .args(["-c:v", "libx264"])
            .arg(&input));
        let result = core(&input, &first, &copy, &ffmpeg, true);
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{tag} {end} {length}: {said}");
        let warned = said.contains("some tags are not in the output");
        assert_eq!(
            (warned, said.lines().count()),
            (!fits, usize::from(!fits)),
            "{said}"
        );
        let result = core(&first, &second, &copy, &ffmpeg, true);
        assert!(result.status.success(), "{tag} {end} {length}");
        let own = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffprobe", "-v", "error", "-show_entries"])
            .args([&format!("stream_tags={name}"), "-of", "csv=p=0"])
            .arg(&first)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        assert!(own.status.success(), "{tag} {end} {length}");
        let default = (tag == "handler_name").then_some("VideoHandler");
        let wanted = if fits { Some(&*text) } else { default };
        for output in [&first, &second] {
            let read = tags(&ffprobe, output)
                .iter()
                .find_map(|tags| Some(tags.get(name)?.as_str()?.to_owned()));
            assert!(read.as_deref() == wanted, "{tag} {end} {length}");
        }
        let own = String::from_utf8(own.stdout).unwrap();
        assert!(
            own.trim_end() == wanted.unwrap_or_default(),
            "{tag} {end} {length}"
        );
    }
}

/// Makes the last letter of each `Caf~` in `file` a byte that is not UTF-8.
fn break_utf8(file: &Path) {
    let mut bytes = std::fs::read(file).unwrap();
    while let Some(place) = bytes.windows(4).position(|text| text == b"Caf~") {
        bytes[place + 3] = 0xe9;
    }
    std::fs::write(file, bytes).unwrap();
}

/// The character U+FFFD itself is UTF-8 and doesn't count.
#[test]
fn a_warning_counts_the_texts_that_stand_in_the_output() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("count-written");
    let chapters = dir.join("chapters.txt");
    let chapter = |start: u32, title| {
        let end = start + 500;
        format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={title}\n")
    };
    let literal = "encoder=C \u{fffd}";
    let both = chapter(0, "Caf~") + &chapter(500, "Clip");
    std::fs::write(&chapters, format!(";FFMETADATA1\n{both}")).unwrap();
    let encoder = |length: usize| format!("encoder={}Caf~", "e".repeat(length - 3));
    let (fits, cut) = (encoder(28), encoder(29));
    let copy = ["-an", "-c", "copy"];
    let sound = ["-vn", "-c:a", "libopus"];
    for (n, (tag, chaptered, args, output, warns)) in [
        (["-metadata:s:v", &fits], false, &copy[..], "mp4", true),
        (["-metadata:s:v", &cut], false, &copy, "mp4", false),
        (["-metadata:s:v", literal], false, &copy, "mp4", false),
        (["-metadata:s:v", "title=V"], true, &copy, "mp4", true),
        (["-metadata:s:v", "title=V"], true, &copy, "mkv", true),
        (["-metadata", "title=Caf~"], false, &sound, "mkv", true),
        (["-metadata:s:a", "title=Caf~"], false, &sound, "webm", true),
        (["-metadata:s:v", "title=Caf~"], false, &sound, "mkv", false),
        (
            ["-metadata", "title=C \u{fffd}"],
            false,
            &sound,
            "mkv",
            false,
        ),
        (
            ["-metadata:s:v", "title=C \u{fffd}"],
            false,
            &copy,
            "mp4",
            false,
        ),
        (
            ["-metadata:s:v", "title=C \u{fffd}"],
            false,
            &copy,
            "mkv",
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if args == sound && !cfg!(feature = "libopus") {
            continue;
        }
        let input = dir.join(format!("{n}.mkv"));
        let mut source = Command::new(&ffmpeg);
        source.args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"]);
        source.args(["-f", "lavfi", "-i", "sine=r=48000:d=1"]);
        if chaptered {
            source.arg("-i").arg(&chapters).args(["-map_chapters", "2"]);
        }
        source.args([
            "-map", "0", "-map", "1", "-c:v", "libx264", "-c:a", "libopus",
        ]);
        run(source.args(["-fflags", "+bitexact"]).args(tag).arg(&input));
        break_utf8(&input);
        let output = dir.join(format!("{n}-out.{output}"));
        let result = core(&input, &output, args, &ffmpeg, false);
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{n}: {said}");
        assert_eq!(
            said.contains("1 text has the character"),
            warns,
            "{n}: {said}"
        );
        assert_eq!(said.lines().count(), usize::from(warns), "{n}: {said}");
    }
}

/// Our reader takes no Matroska title over 1 MiB, so an encode writes none.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_leaves_out_a_title_that_a_second_command_cannot_read() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode-long-title");
    let metadata = dir.join("tags.txt");
    let input = dir.join("in.mp4");
    let video = ["-c:v", "libx264", "-preset", "ultrafast"];
    for (length, kept) in [((1 << 20) - 2048, true), (3 << 19, false)] {
        let title = "t".repeat(length);
        std::fs::write(
            &metadata,
            format!(";FFMETADATA1\ntitle={title}\nartist=A\n[STREAM]\ntitle={title}\n"),
        )
        .unwrap();
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["color=s=32x32:r=25:d=1", "-i"])
            .arg(&metadata)
            .args([
                "-map",
                "0",
                "-map_metadata",
                "1",
                "-map_metadata:s:v",
                "1:s:0",
            ])
            .args(["-c:v", "libx264"])
            .arg(&input));
        let output = dir.join(format!("{length}.mkv"));
        let result = core(&input, &output, &video, &ffmpeg, false);
        assert!(result.status.success(), "{length}");
        let warned = String::from_utf8_lossy(&result.stderr).contains("some tags");
        assert_eq!(warned, !kept, "{length}");
        let read = tags(&ffprobe, &output);
        assert_eq!(read[0]["ARTIST"], "A", "{length}");
        assert_eq!(read[0].contains_key("title"), kept, "{length}");
        for again in ["again.mkv", "again.mp4"] {
            let again = dir.join(again);
            let _ = std::fs::remove_file(&again);
            success(core(&output, &again, &video, &ffmpeg, false));
        }
    }
}

/// A source with more tags than an output holds, which FFmpeg copies whole.
#[cfg(feature = "native-h264")]
#[test]
fn an_encode_that_leaves_tags_out_says_so_unless_told_not_to() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("encode-left-out");
    let metadata = dir.join("tags.txt");
    let lyrics = "l".repeat(17 << 20);
    std::fs::write(
        &metadata,
        format!(";FFMETADATA1\nartist=A\nlyrics={lyrics}\n"),
    )
    .unwrap();
    let input = dir.join("in.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i", "color=s=32x32:r=25:d=1"])
        .arg("-i")
        .arg(&metadata)
        .args(["-map", "0", "-map_metadata", "1", "-c:v", "libx264"])
        .arg(&input));
    for (level, lines) in [("warning", 1), ("error", 0)] {
        let output = dir.join(format!("{level}.mkv"));
        let args = ["-v", level, "-c:v", "libx264", "-preset", "ultrafast"];
        let result = core(&input, &output, &args, &ffmpeg, false);
        assert!(result.status.success(), "{level}");
        let warned = String::from_utf8_lossy(&result.stderr);
        let warned = warned.lines().filter(|line| line.contains("some tags"));
        assert_eq!(warned.count(), lines, "{level}");
        assert_eq!(tags(&ffprobe, &output)[0]["ARTIST"], "A", "{level}");
    }
}

#[test]
fn unsupported_webm_codecs_and_trimming_leave_no_output() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let dir = scratch("refuse");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "aac");
    for (name, args) in [
        ("codec", vec!["-c", "copy"]),
        ("trim", vec!["-c", "copy", "-t", "0.1"]),
    ] {
        let output = dir.join(format!("{name}.webm"));
        let result = core(&input, &output, &args, &ffmpeg, true);
        assert!(!result.status.success());
        assert!(!output.exists());
    }
}

#[cfg(all(feature = "native-h264", feature = "libopus"))]
#[test]
fn audio_replacements_keep_sample_exact_priming_and_padding_in_matroska() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("audio-encode");
    let input = dir.join("in.mkv");
    fixture(&ffmpeg, &input, "libx264", "flac");
    for codec in ["libopus", "aac"] {
        let actual = dir.join(format!("{codec}.mkv"));
        let baseline = dir.join(format!("{codec}.mp4"));
        let args = [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-c:a",
            codec,
        ];
        success(core(&input, &actual, &args, &ffmpeg, false));
        let audio = decoded(&ffmpeg, &actual, true);
        success(core(&input, &baseline, &args, &ffmpeg, false));
        let baseline_audio = decoded(&ffmpeg, &baseline, true);
        assert_eq!(audio, baseline_audio[..11_520 * 2], "{codec}");
        assert_eq!(audio.len(), 11_520 * 2, "{codec}");
        let video = decoded(&ffmpeg, &actual, false);
        assert_eq!(video.len(), 6 * 32 * 32 * 3 / 2);
        let streams = fields(&ffprobe, &actual);
        assert_eq!(
            streams["streams"][1]["codec_name"],
            if codec == "libopus" { "opus" } else { "aac" }
        );
    }
}

#[cfg(feature = "native-h264")]
#[test]
fn matroska_default_video_encoder_matches_the_explicit_selection() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("defaults");
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "libx264", "aac");
    let implicit = dir.join("implicit.mkv");
    let explicit = dir.join("explicit.mkv");
    success(core(
        &input,
        &implicit,
        &["-c:a", "copy", "-preset", "ultrafast", "-threads", "1"],
        &ffmpeg,
        false,
    ));
    success(core(
        &input,
        &explicit,
        &[
            "-c:v",
            "libx264",
            "-c:a",
            "copy",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
        ],
        &ffmpeg,
        false,
    ));
    equivalent(&ffmpeg, &ffprobe, &implicit, &explicit, true);
    assert_eq!(payloads(&ffprobe, &implicit), payloads(&ffprobe, &explicit));
    for extension in ["mkv", "mka", "webm"] {
        let out = dir.join(format!("refused.{extension}"));
        let result = core(&input, &out, &[], &ffmpeg, true);
        assert!(!result.status.success());
        assert!(!out.exists());
    }
}

#[test]
fn bitmap_subtitles_follow_the_oracles_automatic_and_explicit_selection() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("bitmap-subtitles");
    let input = dir.join("in.mkv");
    let subtitle = mkv::el(
        mkv::TRACK_ENTRY,
        &mkv::cat(&[
            mkv::uint(0xd7, 2),
            mkv::uint(0x73c5, 2),
            mkv::uint(0x83, 17),
            mkv::string(0x86, "S_HDMV/PGS"),
        ]),
    );
    std::fs::write(
        &input,
        mkv::file(
            "matroska",
            &[
                mkv::info(Some(20.0)),
                mkv::el(
                    mkv::TRACKS,
                    &mkv::cat(&[
                        mkv::el(
                            mkv::TRACK_ENTRY,
                            &mkv::cat(&[
                                mkv::uint(0xd7, 1),
                                mkv::uint(0x73c5, 1),
                                mkv::uint(0x83, 2),
                                mkv::string(0x86, "A_PCM/INT/LIT"),
                                mkv::el(
                                    0xe1,
                                    &mkv::cat(&[
                                        mkv::float(0xb5, 48_000.0),
                                        mkv::uint(0x9f, 1),
                                        mkv::uint(0x6264, 16),
                                    ]),
                                ),
                            ]),
                        ),
                        subtitle,
                    ]),
                ),
                mkv::cluster(
                    0,
                    &[
                        mkv::simple_block(1, 0, true, &vec![0; 1920]),
                        mkv::simple_block(2, 0, true, &[0x80, 0, 0]),
                    ],
                ),
            ],
        ),
    )
    .unwrap();
    let expected = dir.join("oracle.mkv");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&expected));
    let declared = fields(&ffprobe, &expected);
    assert_eq!(declared["streams"].as_array().unwrap().len(), 1);
    let explicit = dir.join("explicit.mkv");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy", "-c:s", "copy"])
        .arg(&explicit));
    let declared = fields(&ffprobe, &explicit);
    assert_eq!(declared["streams"].as_array().unwrap().len(), 2);
    assert_eq!(declared["streams"][1]["codec_name"], "hdmv_pgs_subtitle");
    for extension in ["mkv", "mka", "webm"] {
        let output = dir.join(format!("refused.{extension}"));
        let result = core(
            &input,
            &output,
            &["-c", "copy", "-c:s", "copy"],
            &ffmpeg,
            true,
        );
        assert_eq!(result.status.code(), Some(4));
        assert!(!output.exists());
        assert!(String::from_utf8_lossy(&result.stderr).contains("subtitle"));
    }
    for (name, args) in [
        ("automatic", vec!["-c", "copy"]),
        ("indexed-kind", vec!["-c", "copy", "-c:s:0", "copy"]),
        ("indexed-stream", vec!["-c", "copy", "-c:1", "copy"]),
        ("disabled", vec!["-c", "copy", "-sn"]),
        ("mapped", vec!["-map", "0:a", "-c", "copy"]),
    ] {
        let output = dir.join(format!("{name}.mkv"));
        success(core(&input, &output, &args, &ffmpeg, true));
        assert_eq!(
            fields(&ffprobe, &output)["streams"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            decoded(&ffmpeg, &output, true),
            decoded(&ffmpeg, &input, true)
        );
    }
}

#[test]
fn automatic_text_subtitles_are_refused_unless_explicitly_excluded() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let dir = scratch("subtitles");
    let subtitles = dir.join("in.srt");
    std::fs::write(&subtitles, "1\n00:00:00,000 --> 00:00:00,200\ntext\n").unwrap();
    let input = dir.join("in.mkv");
    run(Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000:duration=0.24",
            "-i",
        ])
        .arg(&subtitles)
        .args(["-c:a", "pcm_s16le", "-c:s", "srt"])
        .arg(&input));
    let expected = dir.join("oracle.mkv");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&expected));
    assert_eq!(
        fields(&ffprobe, &expected)["streams"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for extension in ["mkv", "mka", "webm"] {
        let output = dir.join(format!("refused.{extension}"));
        let result = core(&input, &output, &["-c", "copy"], &ffmpeg, true);
        assert_eq!(result.status.code(), Some(4));
        assert!(!output.exists());
        assert!(String::from_utf8_lossy(&result.stderr).contains("subtitle"));
    }
    for (name, args) in [
        ("disabled", vec!["-c", "copy", "-sn"]),
        ("mapped", vec!["-map", "0:a", "-c", "copy"]),
    ] {
        let output = dir.join(format!("{name}.mkv"));
        success(core(&input, &output, &args, &ffmpeg, true));
        assert_eq!(
            fields(&ffprobe, &output)["streams"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            decoded(&ffmpeg, &output, true),
            decoded(&ffmpeg, &input, true)
        );
    }
}
