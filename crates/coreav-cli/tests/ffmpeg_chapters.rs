//! Encodes keep the chapters as the pinned FFmpeg does: in a text track and a
//! Nero list, or in the frames of an ID3 tag.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    feature = "libopus",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::Path;
use std::process::Command;

#[test]
fn encodes_keep_the_chapters_as_the_pinned_ffmpeg_does() {
    let pin = test_oracle::require();
    let (ffmpeg_bin, ffprobe_bin) = (pin.ffmpeg().to_path_buf(), pin.ffprobe().to_path_buf());
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("encode-chapters-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let coreav = env!("CARGO_BIN_EXE_coreav");
    let audio_inputs = include_str!("../../../scripts/oracle-audio-args.txt");
    let run = |program: &Path, args: &str| {
        let result = Command::new(program)
            .args(args.split_whitespace())
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "none")
            .env("COREAV_FFMPEG", &ffmpeg_bin)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let make = |args: &str| run(&ffmpeg_bin, &format!("-nostdin -v error {args}"));
    let chapter =
        |start: u32, end: u32| format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\n");
    let titled = |start, end, title: &str| chapter(start, end) + &format!("title={title}\n");
    let head = ";FFMETADATA1\n";
    let whole = [
        titled(0, 400, "one"),
        titled(400, 1_330, "zw\u{f6}lf"),
        titled(1_330, 2_000, "three"),
    ];
    std::fs::write(dir.join("whole.txt"), head.to_owned() + &whole.concat()).unwrap();
    let mixed = titled(0, 700, "a") + &chapter(700, 1_500);
    std::fs::write(dir.join("mixed.txt"), head.to_owned() + &mixed).unwrap();
    make(&format!(
        "-f lavfi {audio_inputs} -i testsrc2=size=64x48:rate=30000/1001:duration=2 \
         -f lavfi {audio_inputs} -i sine=frequency=440:sample_rate=44100:duration=2 \
         -c:v libx264 -threads:v 1 -pix_fmt yuv420p -c:a aac av.mp4"
    ));
    let copy = "-map_chapters 1 -map 0 -c copy";
    for (list, options, output) in [
        ("whole", "", "both.mp4"),
        ("whole", "-movflags disable_chpl", "track.mov"),
        ("mixed", "", "mixed.mp4"),
        ("whole", "", "both.mkv"),
    ] {
        make(&format!(
            "-i av.mp4 -i {list}.txt {copy} {options} {output}"
        ));
    }
    // Its chapters end before its video and audio start.
    make(&format!(
        "-itsoffset 3 -i av.mp4 -i whole.txt {copy} -copyts late.mp4"
    ));

    let shown = |file: &str| {
        let entries = "stream=codec_type,codec_tag_string,time_base,start_time,duration,nb_frames:\
                       chapter=time_base,start,end:chapter_tags";
        let args = format!("-v error -show_entries {entries} -of compact {file}");
        let all = run(&ffprobe_bin, &args);
        let kept = |line: &&str| line.contains("codec_type=data") || line.starts_with("chapter|");
        all.lines()
            .filter(kept)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let list = |file: &str| {
        let bytes = std::fs::read(dir.join(file)).unwrap();
        let at = bytes.windows(4).position(|w| w == b"chpl")?;
        let size = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap());
        Some(bytes[at..at + size as usize - 4].to_vec())
    };
    let video = "-c:v libx264 -preset ultrafast";
    for (input, options, output, count) in [
        ("both.mp4", format!("{video} -c:a copy"), "mp4", 3),
        ("both.mp4", format!("{video} -c:a aac"), "mp4", 3),
        ("both.mp4", format!("{video} -an"), "mp4", 3),
        ("both.mp4", "-c:v copy -c:a aac".into(), "mp4", 3),
        ("both.mp4", "-vn -c:a aac".into(), "mp4", 3),
        ("both.mp4", "-vn -c:a aac".into(), "m4a", 3),
        ("both.mp4", "-vn -map_metadata -1 -c:a aac".into(), "m4a", 3),
        ("both.mp4", "-vn".into(), "mp3", 3),
        ("track.mov", format!("{video} -c:a copy"), "mp4", 3),
        ("track.mov", "-c:v copy -c:a aac".into(), "mp4", 3),
        ("track.mov", "-vn -c:a aac".into(), "m4a", 3),
        ("mixed.mp4", format!("{video} -c:a copy"), "mp4", 2),
        ("mixed.mp4", "-vn".into(), "mp3", 2),
        (
            "both.mkv",
            format!("{video} -an -fps_mode passthrough"),
            "mp4",
            3,
        ),
        ("both.mp4", format!("{video} -c:a aac -t 1"), "mp4", 2),
        ("both.mp4", format!("-map 0 {video} -c:a copy"), "mp4", 3),
        ("late.mp4", "-c:v copy -c:a aac".into(), "mp4", 0),
        ("av.mp4", format!("{video} -c:a copy"), "mp4", 0),
        ("av.mp4", "-vn".into(), "mp3", 0),
    ] {
        let case = format!("-v error -y -i {input} {options}");
        let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
        // FFmpeg counts the clock of a mapped chapter track too.
        let reference = options.replace("-map 0", "-map 0 -dn");
        make(&format!("-y -i {input} {reference} {theirs}"));
        run(coreav.as_ref(), &format!("ffmpeg {case} {mine}"));
        let expected = shown(&theirs);
        assert_eq!(shown(&mine), expected, "{case}");
        let chapters = expected.iter().filter(|line| line.starts_with("chapter|"));
        assert_eq!(chapters.count(), count, "{case}: {expected:?}");
        assert_eq!(list(&mine), list(&theirs), "{case}");
    }
    // FFmpeg writes chapters into Ogg as tags, which CoreAV does not. And a
    // codec option can name a stream by its place after the chapter track,
    // which the output has at its end.
    let maps = "-map 0:v -map 0:d -map 0:a -c copy";
    for (options, output, why) in [
        (
            "-vn -map_metadata -1 -c:a libopus",
            "out.ogg",
            "chapters on an audio-only",
        ),
        (&format!("{maps} -c:2 aac"), "out.mp4", ""),
    ] {
        let result = Command::new(coreav)
            .args(["ffmpeg", "-i", "both.mp4"])
            .args(options.split(' '))
            .arg(output)
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(4), "{options}: {result:?}");
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(why), "{options}: {stderr}");
        assert!(!dir.join(output).exists(), "{options}");
    }
    run(
        coreav.as_ref(),
        &format!("ffmpeg -i both.mp4 {maps} out.mp4"),
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
