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
    make(&format!(
        "-itsoffset 0.7 -i av.mp4 -i whole.txt {copy} -copyts late.mkv"
    ));
    // More titles than coreav ffprobe lists whole.
    let long: String = (0..80)
        .map(|n| {
            titled(
                n * 25,
                n * 25 + 25,
                &format!("{n:02}{}", "x".repeat(58_000)),
            )
        })
        .collect();
    std::fs::write(dir.join("long.txt"), head.to_owned() + &long).unwrap();
    make(&format!("-i av.mp4 -i long.txt {copy} long.mp4"));
    make("-itsoffset 3 -i long.mp4 -map 0 -c copy -copyts long_late.mp4");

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
        ("late.mkv", format!("{video} -an"), "mp4", 2),
        ("late.mkv", format!("{video} -an -ss 0.5 -t 1"), "mp4", 2),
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
    // FFmpeg writes chapters into Ogg as tags, which CoreAV does not. A codec
    // option can name a stream by its place after the chapter track, which the
    // output has at its end. An encode at the source's times keeps a late start
    // that FFmpeg moves, and no title may lose its end.
    let maps = "-map 0:v -map 0:d -map 0:a -c copy";
    let kept = format!("{video} -an -fps_mode passthrough");
    let (late, limits) = ("passthrough with chapters", "over the limits");
    for (input, options, output, why) in [
        (
            "both.mp4",
            "-vn -map_metadata -1 -c:a libopus",
            "out.ogg",
            "chapters on an audio-only",
        ),
        ("both.mp4", &format!("{maps} -c:2 aac"), "out.mp4", ""),
        ("late.mkv", &kept, "out.mp4", late),
        ("late.mp4", &kept, "out.mp4", late),
        ("long.mp4", "-vn", "out.m4a", limits),
        ("long.mp4", "-vn", "out.mp3", limits),
        ("long.mp4", "-c:v copy -c:a aac", "out.mp4", limits),
        ("long.mp4", &format!("{video} -c:a copy"), "out.mp4", limits),
        ("long.mp4", "-i av.mp4 -c copy", "out.mp4", limits),
        ("long_late.mp4", "-c copy", "out.mp4", limits),
    ] {
        let result = Command::new(coreav)
            .args(["ffmpeg", "-i", input])
            .args(options.split(' '))
            .arg(output)
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(4),
            "{input} {options}: {result:?}"
        );
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(why), "{options}: {stderr}");
        assert!(!dir.join(output).exists(), "{options}");
    }
    // The copies that ran before the encodes did still run, with a warning.
    for (options, warned) in [("-i long.mp4", true), ("-i both.mp4", false)] {
        let result = Command::new(coreav)
            .arg("ffmpeg")
            .args(options.split(' '))
            .args(["-t", "1", "-c", "copy", "cut.mp4", "-y"])
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .output()
            .unwrap();
        assert!(result.status.success(), "{options}: {result:?}");
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(
            stderr.contains("the ends of their titles"),
            warned,
            "{stderr}"
        );
    }
    run(
        coreav.as_ref(),
        &format!("ffmpeg -i both.mp4 {maps} out.mp4"),
    );

    // FFmpeg writes what it can read of a file whose media data is cut off. A
    // whole copy from 0 and a cut fail, as those of a file without chapters do.
    make(&format!(
        "-i av.mp4 -i whole.txt {copy} -movflags +faststart front.mp4"
    ));
    make("-itsoffset 3 -i both.mp4 -map 0 -c copy -copyts -movflags +faststart start.mp4");
    for (source, damaged, share) in [
        ("front.mp4", "short.mp4", 2),
        ("start.mp4", "short_late.mp4", 2),
        ("front.mp4", "first.mp4", 50),
    ] {
        let mut bytes = std::fs::read(dir.join(source)).unwrap();
        let at = bytes.windows(4).position(|w| w == b"mdat").unwrap();
        bytes.truncate(at + (bytes.len() - at) / share);
        let size = u32::try_from(bytes.len() - at + 4).unwrap();
        bytes[at - 4..at].copy_from_slice(&size.to_be_bytes());
        std::fs::write(dir.join(damaged), bytes).unwrap();
    }
    for (inputs, options, output, status) in [
        ("short_late.mp4", "-c copy", "mp4", 4),
        ("short.mp4", "-map 0 -c copy", "mp4", 4),
        ("short.mp4", "-map 0 -t 1.9 -c copy", "mp4", 4),
        ("short.mp4 -i av.mp4", "-map 0 -map 1:a -c copy", "mp4", 4),
        ("av.mp4 -i short.mp4", "-map 0:v -map 1:a -c copy", "mp4", 4),
        ("short.mp4", "-vn -c:a aac", "m4a", 4),
        ("first.mp4", "-vn -c:a aac", "m4a", 4),
        ("first.mp4", "-vn -c:a aac", "mp4", 4),
        ("first.mp4", "-vn", "mp3", 4),
        ("short.mp4", "-c:v libx264 -c:a copy", "mp4", 4),
        ("short.mp4", "-c:v copy -c:a aac", "mp4", 4),
        ("short.mp4", "-c copy", "mp4", 1),
        ("short.mp4", "-t 1.9 -c copy", "mp4", 1),
        ("short_late.mp4", "-t 1.9 -c copy", "mp4", 1),
        ("-t 1.9 -i short_late.mp4", "-c copy", "mp4", 4),
        ("first.mp4", "-vn", "wav", 1),
    ] {
        let input = if inputs.starts_with('-') { "" } else { "-i " };
        let case = format!("-v error -y {input}{inputs} {options}");
        let result = Command::new(coreav)
            .arg("ffmpeg")
            .args(case.split(' '))
            .arg(format!("rest.{output}"))
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .env("COREAV_FFMPEG", &ffmpeg_bin)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(status), "{case}: {result:?}");
        assert!(!dir.join(format!("rest.{output}")).exists(), "{case}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Chapters never decide that a command is native: one that goes to FFmpeg for
/// a file without them does for the same file with them.
#[test]
fn what_goes_to_ffmpeg_without_chapters_goes_there_with_them() {
    let pin = test_oracle::require();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("refused-chapters-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let audio_inputs = include_str!("../../../scripts/oracle-audio-args.txt");
    let make = |args: &str| {
        let result = Command::new(pin.ffmpeg())
            .args(["-nostdin", "-v", "error"])
            .args(args.split_whitespace())
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args}: {result:?}");
    };
    // The reason why a command is not native.
    let refusal = |input: &str, options: &str, output: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-v", "error", "-y", "-i", input])
            .args(options.split_whitespace())
            .arg(output)
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .env("COREAV_FFMPEG", pin.ffmpeg())
            .output()
            .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        match result.status.code() {
            Some(0) => None,
            Some(4) => Some(stderr.lines().next().unwrap().to_owned()),
            _ => panic!("{input} {options}: {stderr}"),
        }
    };
    std::fs::write(
        dir.join("list.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=600\ntitle=one\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=600\nEND=1500\ntitle=two\n",
    )
    .unwrap();
    make(&format!(
        "-f lavfi {audio_inputs} -i testsrc2=size=64x48:rate=25:duration=2 \
         -f lavfi {audio_inputs} -i sine=frequency=440:sample_rate=48000:duration=2 \
         -c:v libx264 -g 25 -threads:v 1 -pix_fmt yuv420p -c:a aac both.mp4"
    ));
    make("-i both.mp4 -an -c copy video.mp4");
    let mut refused = Vec::new();
    for source in ["both", "video"] {
        for start in ["0", "0.7"] {
            for (flags, output) in [
                ("", "mkv"),
                ("", "mp4"),
                ("-movflags frag_keyframe", "mp4"),
                ("-movflags frag_keyframe+empty_moov", "mp4"),
                ("-movflags frag_keyframe+empty_moov+delay_moov", "mp4"),
                (
                    "-movflags frag_keyframe+empty_moov+default_base_moof",
                    "mp4",
                ),
            ] {
                let input = format!("-itsoffset {start} -i {source}.mp4");
                let options = format!("-map 0 -c copy -copyts {flags} -y");
                make(&format!("{input} {options} without.{output}"));
                make(&format!(
                    "{input} -i list.txt {options} -map_chapters 1 with.{output}"
                ));
                for (command, to) in [
                    ("-c copy", "mp4"),
                    ("-map 0:v -c copy", "mp4"),
                    ("-map 0 -c copy", "mp4"),
                    ("-t 1 -c copy", "mp4"),
                    ("-ss 1 -c copy", "mp4"),
                    ("-i both.mp4 -map 0:v -map 1:a -c copy", "mp4"),
                    ("-c:v copy -c:a aac", "mp4"),
                    ("-c:v libx264 -an", "mp4"),
                    ("-map 0:a? -c:a aac", "m4a"),
                ] {
                    if source == "video" && to == "m4a" {
                        continue;
                    }
                    let [without, with] = ["without", "with"].map(|name| {
                        refusal(&format!("{name}.{output}"), command, &format!("out.{to}"))
                    });
                    let case = format!("{source} from {start} s, {flags} {output}: {command}");
                    if let Some(reason) = without {
                        assert!(with.is_some(), "{case}: {reason}");
                        refused.push(reason);
                    }
                }
            }
        }
    }
    for reason in [
        "an origin of a fragmented source",
        "does not start at time 0",
    ] {
        assert!(refused.iter().any(|r| r.contains(reason)), "{refused:#?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
