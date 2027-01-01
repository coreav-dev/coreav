//! Encodes keep the chapters as the pinned FFmpeg does: in a text track and a
//! Nero list, or in the frames of an ID3 tag. What is left out for its size is
//! named in a warning.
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
        ("both.mkv", format!("{video} -an -r 25"), "mp4", 3),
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
    // The titles lie before the sound, also that of a chapter 68 years later.
    let far = "[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=2147483649\ntitle=one\n\
               [CHAPTER]\nTIMEBASE=1/1\nSTART=2147483649\nEND=2147483650\ntitle=two\n";
    std::fs::write(dir.join("far.txt"), head.to_owned() + far).unwrap();
    make("-i av.mp4 -i far.txt -map_chapters 1 -map 0 -c copy far.mp4");
    let sound = ["far.mp4", "av.mp4"].map(|input| {
        run(
            coreav.as_ref(),
            &format!("ffmpeg -v error -y -i {input} -vn -c:a aac sound.m4a"),
        );
        make("-i sound.m4a -map 0:a -c copy -f md5 -")
    });
    assert_eq!(sound[0], sound[1]);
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

/// Chapters change neither which program runs a command, nor where its output
/// starts, nor a packet of its picture or sound. The one exception is a late
/// MP4 file with edit lists and without fragments: FFmpeg counts the start of
/// its chapter track, so a copy keeps the late start.
#[test]
fn chapters_change_neither_the_program_nor_the_media() {
    let pin = test_oracle::require();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("with-and-without-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let audio_inputs = include_str!("../../../scripts/oracle-audio-args.txt");
    let run = |program: &Path, args: &str| {
        Command::new(program)
            .args(args.split_whitespace())
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .env("COREAV_FFMPEG", pin.ffmpeg())
            .output()
            .unwrap()
    };
    let ffmpeg = |args: &str| {
        let result = run(pin.ffmpeg(), &format!("-nostdin -v error {args}"));
        assert!(result.status.success(), "{args}: {result:?}");
    };
    // The reason why a command is not native.
    let refusal = |args: &str| {
        let coreav = Path::new(env!("CARGO_BIN_EXE_coreav"));
        let result = run(coreav, &format!("ffmpeg -v error -y {args}"));
        let stderr = String::from_utf8(result.stderr).unwrap();
        match result.status.code() {
            Some(0) => None,
            Some(4) => Some(stderr.lines().next().unwrap().to_owned()),
            _ => panic!("{args}: {stderr}"),
        }
    };
    // What ffprobe lists of the picture and the sound.
    let media = |entries: &str, file: &str| {
        let args = format!("-v error -show_data_hash md5 -show_entries {entries} -of csv=p=0");
        let result = run(pin.ffprobe(), &format!("{args} {file}"));
        assert!(result.status.success(), "{file}: {result:?}");
        let listed = String::from_utf8(result.stdout).unwrap();
        let lines = listed.lines().filter(|line| !line.starts_with("data"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    std::fs::write(
        dir.join("list.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=600\ntitle=one\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=600\nEND=1500\ntitle=two\n",
    )
    .unwrap();
    ffmpeg(&format!(
        "-f lavfi {audio_inputs} -i testsrc2=size=64x48:rate=25:duration=2 \
         -f lavfi {audio_inputs} -i sine=frequency=440:sample_rate=48000:duration=2 \
         -c:v libx264 -g 25 -threads:v 1 -pix_fmt yuv420p -c:a aac both.mp4"
    ));
    ffmpeg("-i both.mp4 -an -c copy video.mp4");
    ffmpeg("-i video.mp4 -c:v libx264 -g 25 -bf 0 -threads:v 1 in_order.mp4");
    let mut refused = Vec::new();
    let mut kept_late = 0;
    for source in ["both", "video", "in_order"] {
        for start in ["0", "0.7"] {
            for (layout, flags) in [
                ("Matroska", ""),
                ("one edit list", ""),
                ("an edit list from inside a frame", ""),
                ("no edit list", "-use_editlist 0"),
                ("hybrid", "-movflags hybrid_fragmented"),
                ("fragments", "-movflags frag_keyframe"),
                ("fragments", "-movflags frag_keyframe+empty_moov"),
                ("fragments", "-movflags frag_keyframe+empty_moov+delay_moov"),
                ("fragments", "-movflags cmaf"),
            ] {
                let ext = if layout == "Matroska" { "mkv" } else { "mp4" };
                let input = format!("-itsoffset {start} -i {source}.mp4");
                let options = format!("-map 0 -c copy -copyts {flags} -y");
                ffmpeg(&format!("{input} {options} without.{ext}"));
                ffmpeg(&format!(
                    "{input} -i list.txt {options} -map_chapters 1 with.{ext}"
                ));
                if layout == "an edit list from inside a frame" {
                    start_inside_a_frame(&dir.join("without.mp4"));
                    start_inside_a_frame(&dir.join("with.mp4"));
                }
                // Where ffprobe says that the chapter track starts, copies start.
                if layout != "fragments" {
                    let entries = "stream=start_time,duration:format=start_time,duration";
                    let args = format!("-v error -show_entries {entries} -of csv=p=0 with.{ext}");
                    let coreav = Path::new(env!("CARGO_BIN_EXE_coreav"));
                    let ours = run(coreav, &format!("ffprobe {args}")).stdout;
                    let theirs = run(pin.ffprobe(), &args).stdout;
                    assert_eq!(
                        String::from_utf8(ours).unwrap(),
                        String::from_utf8(theirs).unwrap(),
                        "{source} from {start} s, {layout}"
                    );
                }
                let late = start == "0.7" && layout.contains("edit list") && flags.is_empty();
                for (command, to) in [
                    ("-c copy", "mp4"),
                    ("-map 0 -c copy", "mp4"),
                    ("-t 1 -c copy", "mp4"),
                    ("-ss 1 -c copy", "mp4"),
                    ("-i both.mp4 -map 0:v -map 1:a -c copy", "mp4"),
                    ("-c:v copy -c:a aac", "mp4"),
                    ("-c:v libx264 -an", "mp4"),
                    ("-map 0:a -c:a aac", "m4a"),
                    ("-map 0:a", "mp3"),
                ] {
                    if source != "both" && command.starts_with("-map 0:a") {
                        continue;
                    }
                    let case = format!("{source} from {start} s, {layout} {flags}: {command}");
                    let [without, with] = ["without", "with"]
                        .map(|name| refusal(&format!("-i {name}.{ext} {command} {name}_out.{to}")));
                    let sound = source == "both" && command.contains("aac");
                    if let Some(reason) = without {
                        assert!(with.is_some(), "{case}: {reason}");
                        refused.push(reason);
                    } else if late && sound {
                        assert!(with.unwrap().contains("than its chapter track"), "{case}");
                    } else if late && layout.contains("inside") && command.contains("libx264") {
                        assert!(with.unwrap().contains("inside a frame"), "{case}");
                    } else if late && to != "mp3" {
                        assert_eq!(with, None, "{case}");
                        if !command.starts_with("-t") && !command.starts_with("-ss") {
                            ffmpeg(&format!("-i with.{ext} {command} -y theirs.{to}"));
                            let entries = "stream=codec_type,start_time";
                            let [ours, theirs] = ["with_out", "theirs"]
                                .map(|name| media(entries, &format!("{name}.{to}")));
                            assert_eq!(ours, theirs, "{case}");
                            kept_late += 1;
                        }
                    } else {
                        assert_eq!(with, None, "{case}");
                        let entries = "packet=codec_type,pts_time,dts_time,size,data_hash";
                        let [without, with] = ["without", "with"]
                            .map(|name| media(entries, &format!("{name}_out.{to}")));
                        assert_eq!(with, without, "{case}");
                    }
                }
            }
        }
    }
    let fragmented = "an origin of a fragmented source";
    assert!(
        refused.iter().any(|r| r.contains(fragmented)),
        "{refused:#?}"
    );
    assert!(kept_late > 0);

    // A copy that keeps the late start goes to FFmpeg where FFmpeg's chapters
    // would be others.
    std::fs::write(
        dir.join("untitled.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=600\ntitle=one\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=600\nEND=900\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=900\nEND=1500\ntitle=two\n",
    )
    .unwrap();
    for (title, list, lists) in [
        (*b"four", "list.txt", 1),
        (*b"fo\xe2\x82", "list.txt", 1),
        (*b"\xfe\xff\0A", "list.txt", 1),
        (*b"four", "untitled.txt", 2),
    ] {
        let list_text = std::fs::read_to_string(dir.join(list)).unwrap();
        std::fs::write(dir.join("four.txt"), list_text.replace("one", "four")).unwrap();
        let flags = if lists == 1 {
            "-movflags disable_chpl"
        } else {
            ""
        };
        for start in ["0", "0.7"] {
            ffmpeg(&format!(
                "-itsoffset {start} -i both.mp4 -i four.txt -map 0 -c copy -copyts \
                 {flags} -map_chapters 1 -y with.mp4"
            ));
            let mut bytes = std::fs::read(dir.join("with.mp4")).unwrap();
            let mut titles = 0;
            for at in 0..bytes.len() - 4 {
                if bytes[at..at + 4] == *b"four" {
                    bytes[at..at + 4].copy_from_slice(&title);
                    titles += 1;
                }
            }
            assert_eq!(titles, lists);
            std::fs::write(dir.join("with.mp4"), bytes).unwrap();
            for command in [
                "-c copy",
                "-map 0:v -c copy",
                "-i both.mp4 -map 0:v -map 1:a -c copy",
            ] {
                let reason = refusal(&format!("-i with.mp4 {command} with_out.mp4"));
                let case = format!("{title:?}, {list}, from {start} s: {command}: {reason:?}");
                let plain = title == *b"four" && list == "list.txt";
                assert_eq!(reason.is_none(), start == "0" || plain, "{case}");
                assert!(
                    reason.is_none_or(|r| r.contains("titles or an order")),
                    "{case}"
                );
            }
        }
    }

    // Copies of a file with the iTunes gapless tag have two possible starts,
    // and neither is taken where the chapters would be others.
    for (title, native) in [(*b"four", true), (*b"\xfe\xff\0A", false)] {
        std::fs::write(
            dir.join("four.txt"),
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=900\ntitle=four\n",
        )
        .unwrap();
        ffmpeg(
            "-i both.mp4 -i four.txt -map 0 -c copy -use_editlist 0 \
             -movflags disable_chpl -map_chapters 1 -y with.mp4",
        );
        add_gapless_tag(&dir.join("with.mp4"));
        let mut bytes = std::fs::read(dir.join("with.mp4")).unwrap();
        let at = bytes.windows(4).position(|w| w == b"four").unwrap();
        bytes[at..at + 4].copy_from_slice(&title);
        std::fs::write(dir.join("with.mp4"), bytes).unwrap();
        let reason = refusal("-i with.mp4 -map 0:v -c copy with_out.mp4");
        assert_eq!(reason.is_none(), native, "{reason:?}");
        assert!(reason.is_none_or(|r| r.contains("titles or an order")));
        if native {
            ffmpeg("-i with.mp4 -map 0:v -c copy -y theirs.mp4");
            let entries = "stream=codec_type,start_time";
            assert_eq!(media(entries, "with_out.mp4"), media(entries, "theirs.mp4"));
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The outputs in which the pinned FFmpeg has the chapters or the title of a
/// source past the limits are the ones that say so, once and not with `-v error`.
#[test]
fn outputs_without_chapters_or_tags_past_the_limits_say_so() {
    let pin = test_oracle::require();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("past-the-limits-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let run = |program: &Path, args: &str| {
        let result = Command::new(program)
            .args(args.split_whitespace())
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "none")
            .env("COREAV_FFMPEG", pin.ffmpeg())
            .output()
            .unwrap();
        assert!(result.status.success(), "{args}: {result:?}");
        result
    };
    let make = |args: &str| run(pin.ffmpeg(), &format!("-nostdin -v error -y {args}"));
    let inputs = include_str!("../../../scripts/oracle-audio-args.txt");
    make(&format!(
        "-f lavfi {inputs} -i testsrc2=size=64x48:rate=25:duration=1 \
         -f lavfi {inputs} -i sine=sample_rate=48000:duration=1 \
         -c:v libx264 -threads:v 1 -pix_fmt yuv420p -c:a aac plain.mp4"
    ));
    let chapters: String = (0..10_001)
        .map(|n| {
            let end = n + 1;
            format!("[CHAPTER]\nTIMEBASE=1/10001\nSTART={n}\nEND={end}\ntitle=x\n")
        })
        .collect();
    std::fs::write(dir.join("many.txt"), format!(";FFMETADATA1\n{chapters}")).unwrap();
    let lyrics = "l".repeat(17 << 20);
    let tags = format!(";FFMETADATA1\ntitle=Film\nlyrics={lyrics}\n");
    std::fs::write(dir.join("huge.txt"), tags).unwrap();
    for source in ["many", "huge"] {
        make(&format!(
            "-i plain.mp4 -i {source}.txt -map 0 -map_metadata 1 -map_chapters 1 -c copy \
             -movflags disable_chpl {source}.mp4"
        ));
    }
    let coreav = Path::new(env!("CARGO_BIN_EXE_coreav"));
    let both = [
        "-c copy out.mp4",
        "-c copy -movflags +faststart out.mp4",
        "-vn -c copy out.m4a",
        "-t 0.8 -c copy out.mp4",
        "-vn -t 0.8 -c copy out.mp4",
        "-c copy -f segment -segment_time 1 out%d.mp4",
        "-i plain.mp4 -map 1:v -map 0:a -c copy out.mp4",
        "-c:v libx264 -c:a copy out.mp4",
        "-c:v libx264 -c:a aac out.mp4",
        "-c:v libx264 -c:a aac -f hls out.m3u8",
        "-c:v copy -c:a aac out.mp4",
        "-vn -c:a aac out.m4a",
    ];
    // Tags of any size can be left out of MP3 and Ogg without a word.
    let only_chapters = [
        "-c:v libx264 -c:a copy out.mkv",
        "-vn -c:a libmp3lame out.mp3",
        "-vn -c:a libopus out.ogg",
        "-vn -c:a libopus out.webm",
        "-vn -c:a libopus out.mka",
        "-vn -c:a pcm_s16le out.wav",
        "-c copy -f mpegts out.ts",
    ];
    // Only a long tag, and large boxes that hold no tag, of the movie and of a track.
    std::fs::write(
        dir.join("long.txt"),
        format!(";FFMETADATA1\nlyrics={lyrics}\n"),
    )
    .unwrap();
    make("-i plain.mp4 -i long.txt -map 0 -map_metadata 1 -c copy long.mp4");
    make("-i plain.mp4 -map 0 -c copy -metadata artist=x artist.mp4");
    for (source, parents, output) in [
        ("plain.mp4", &[&b"moov"[..]][..], "xmp.mp4"),
        ("artist.mp4", &[b"moov", b"trak"], "track.mp4"),
    ] {
        let mut bytes = std::fs::read(dir.join(source)).unwrap();
        let find = |kind: &[u8]| bytes.windows(4).rposition(|at| at == kind).unwrap() - 4;
        let after_tracks = find(b"udta");
        let parents: Vec<_> = parents.iter().map(|kind| find(kind)).collect();
        let size = (17 << 20) + 16;
        for parent in parents {
            let field = &mut bytes[parent..parent + 4];
            let whole = u32::from_be_bytes((&*field).try_into().unwrap()) + size;
            field.copy_from_slice(&whole.to_be_bytes());
        }
        let (outer, inner) = (size.to_be_bytes(), (size - 8).to_be_bytes());
        let mut large = [&outer[..], b"udta", &inner, b"XMP_"].concat();
        large.resize(size as usize, b' ');
        bytes.splice(after_tracks..after_tracks, large);
        std::fs::write(dir.join(output), bytes).unwrap();
    }
    std::fs::write(dir.join("list.txt"), "file many.mp4\n").unwrap();
    let every = [&both[..], &only_chapters].concat();
    let copies = ["-c copy out.mp4", "-t 0.8 -c copy out.mp4"];
    let no_chapters = "the chapters are not in";
    let no_tags = "some tags are not in";
    for (input, warning, outputs) in [
        ("-i many.mp4", no_chapters, &every[..]),
        ("-i huge.mp4", no_tags, &both),
        ("-i plain.mp4", "", &every),
        ("-i long.mp4", no_tags, &copies),
        ("-i xmp.mp4", "", &copies),
        ("-i track.mp4", "", &copies),
        ("-f concat -i list.txt", "", &copies[..1]),
        (
            "-i many.mp4",
            "some tags or chapters are not in",
            &["-c copy out.mkv"],
        ),
    ] {
        for options in outputs {
            let output = options.split(' ').next_back().unwrap().replace("%d", "0");
            make(&format!("{input} {options}"));
            let entries = "format_tags=title,lyrics:chapter=id";
            let show = format!("-v error -of csv=p=0 -show_entries {entries} {output}");
            let held = !run(pin.ffprobe(), &show).stdout.trim_ascii().is_empty();
            assert!(!held || !warning.is_empty(), "{input} {options}");
            for (level, said) in [("warning", held), ("error", false)] {
                let args = format!("ffmpeg -v {level} -y {input} {options}");
                let result = run(coreav, &args);
                let message = String::from_utf8_lossy(&result.stderr);
                assert_eq!(
                    message.lines().count(),
                    usize::from(said),
                    "{args}: {message}"
                );
                assert!(!said || message.contains(warning), "{args}: {message}");
            }
        }
    }
    // Several outputs of one command share each warning.
    for (input, options, warnings) in [
        (
            "many",
            "-vn -c:a aac one.m4a -vn -c:a aac two.m4a",
            &[no_chapters][..],
        ),
        ("huge", "-c copy one.mp4 -c copy two.mp4", &[no_tags]),
        (
            "huge",
            "-vn -c:a aac one.m4a -vn -c:a aac two.m4a",
            &[no_tags],
        ),
        (
            "many",
            "-c copy one.mkv -c copy two.mkv -vn -c:a aac one.m4a",
            &["some tags or chapters are not in", no_chapters],
        ),
    ] {
        for (level, warnings) in [("warning", warnings), ("error", &[])] {
            let result = run(
                coreav,
                &format!("ffmpeg -v {level} -y -i {input}.mp4 {options}"),
            );
            let message = String::from_utf8_lossy(&result.stderr);
            assert_eq!(message.lines().count(), warnings.len(), "{message}");
            for (line, warning) in message.lines().zip(warnings) {
                assert!(line.contains(warning), "{options}: {message}");
            }
        }
    }
    // FFmpeg drops a tag with a name of its own. CoreAV keeps it where its box fits.
    for (length, warned) in [(1, false), (17 << 20, true)] {
        let tags = format!(";FFMETADATA1\nown={}\n", "q".repeat(length));
        std::fs::write(dir.join("own.txt"), tags).unwrap();
        make(
            "-i plain.mp4 -i own.txt -map 0 -map_metadata 1 -c copy \
             -movflags use_metadata_tags own.mp4",
        );
        for options in &both[..9] {
            let output = options.split(' ').next_back().unwrap().replace("%d", "0");
            let result = run(coreav, &format!("ffmpeg -y -i own.mp4 {options}"));
            let show = format!("-v error -of csv=p=0 -show_entries format_tags=own {output}");
            let kept = !run(pin.ffprobe(), &show).stdout.trim_ascii().is_empty();
            let message = String::from_utf8_lossy(&result.stderr);
            assert_eq!(kept, !warned, "{options}");
            assert_eq!(message.contains(no_tags), warned, "{options}: {message}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Adds the iTunes tag for the priming of its sound to a file that ends with
/// its `moov` box.
fn add_gapless_tag(path: &Path) {
    let boxed = |kind: &[u8], payload: &[u8]| {
        let size = u32::try_from(payload.len() + 8).unwrap().to_be_bytes();
        [&size[..], kind, payload].concat()
    };
    let text = b" 00000000 00000400 00000000 0000000000017700";
    let item = [
        boxed(b"mean", b"\0\0\0\0com.apple.iTunes"),
        boxed(b"name", b"\0\0\0\0iTunSMPB"),
        boxed(b"data", &[&b"\0\0\0\x01\0\0\0\0"[..], text].concat()),
    ];
    let item = boxed(b"----", &item.concat());
    let mut bytes = std::fs::read(path).unwrap();
    for kind in [b"moov", b"udta", b"meta", b"ilst"] {
        let at = bytes.windows(4).rposition(|w| w == kind).unwrap() - 4;
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!(at + size as usize, bytes.len(), "{kind:?}");
        let size = size + u32::try_from(item.len()).unwrap();
        bytes[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    bytes.extend(item);
    std::fs::write(path, bytes).unwrap();
}

/// Moves the start of the first track's last edit into a frame.
fn start_inside_a_frame(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = bytes.windows(4).position(|w| w == b"elst").unwrap();
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let media_time = at + 12 + 12 * (word(at + 8) as usize - 1) + 4;
    let moved = word(media_time) + 100;
    bytes[media_time..media_time + 4].copy_from_slice(&moved.to_be_bytes());
    std::fs::write(path, bytes).unwrap();
}

/// Cuts, copies, joins and encodes of the video keep the tags, names,
/// languages and roles that the pinned FFmpeg keeps.
#[test]
fn outputs_keep_the_tags_and_names_of_their_source() {
    let pin = test_oracle::require();
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("kept-tags-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let run = |program: &Path, args: &str| {
        let result = Command::new(program)
            .args(args.split_whitespace())
            .current_dir(&dir)
            .env("COREAV_FALLBACK", "off")
            .env("COREAV_FFMPEG", pin.ffmpeg())
            .output()
            .unwrap();
        assert!(result.status.success(), "{args}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let make = |args: &str| run(pin.ffmpeg(), &format!("-nostdin -v error {args}"));
    let audio_inputs = include_str!("../../../scripts/oracle-audio-args.txt");
    make(&format!(
        "-f lavfi {audio_inputs} -i testsrc2=size=64x48:rate=25:duration=4 \
         -f lavfi {audio_inputs} -i sine=frequency=440:sample_rate=44100:duration=4 \
         -c:v libx264 -threads:v 1 -g 25 -pix_fmt yuv420p -c:a aac bare.mp4"
    ));
    let tags = "-map 0 -c copy -metadata title=Song -metadata artist=Me -metadata album=Album \
                -metadata date=2024 -metadata comment=Hi -metadata genre=Rock \
                -metadata:s:v language=fra -metadata:s:a language=kor \
                -metadata:s:a handler_name=Sound";
    make(&format!(
        "-i bare.mp4 {tags} -metadata track=3/9 -metadata:s:v handler_name=Picture \
         -disposition:v default+forced in.mp4"
    ));
    make(&format!("-i bare.mp4 {tags} in.mov"));
    make(&format!(
        "-i bare.mp4 {tags} -metadata mine=Own -metadata DURATION=00:00:04.000000000 \
         -metadata NUMBER_OF_FRAMES-eng=100 -metadata iTunSMPB=0 \
         -movflags use_metadata_tags keys.mov"
    ));
    for name in ["in.mp4", "in.mov"] {
        let list = format!("file '{name}'\nfile '{name}'\n");
        std::fs::write(dir.join(format!("{name}.txt")), list).unwrap();
    }
    let kept = |file: &str| {
        let shown = run(
            pin.ffprobe(),
            &format!(
                "-v error -of flat -show_entries format_tags:stream_tags:stream_disposition {file}"
            ),
        );
        let lines = shown.lines().filter(|line| {
            // Named by the writer, or kept by CoreAV alone.
            ![
                "brand",
                "minor_version",
                "encoder",
                "creation_time",
                ".mine=",
            ]
            .iter()
            .any(|own| line.contains(own))
        });
        let mut lines: Vec<_> = lines.map(str::to_owned).collect();
        lines.sort();
        lines
    };
    for (input, args) in [
        ("in.mp4", "-c copy -t 1"),
        ("in.mp4", "-c copy -ss 1"),
        ("in.mp4", "-c copy -to 1.5"),
        ("in.mp4", "-map 0:a -c copy -ss 0.5 -t 1"),
        ("in.mp4", "-map 0:v -c copy -t 1"),
        ("in.mp4", "-c copy"),
        ("in.mp4", "-c:v libx264 -c:a copy"),
        ("in.mp4", "-c:v libx264 -c:a aac -t 1"),
        ("in.mov", "-c copy -t 1"),
        ("in.mov", "-map 0:a -c copy -ss 0.5 -t 1"),
        ("in.mov", "-c copy"),
        ("keys.mov", "-c copy -t 1"),
        ("keys.mov", "-map 0:a -c copy -ss 0.5 -t 1"),
        ("in.mp4.txt", "-c copy"),
        ("in.mov.txt", "-c copy"),
    ] {
        let list = if input.ends_with("txt") {
            "-f concat -safe 0 "
        } else {
            ""
        };
        make(&format!("-y {list}-i {input} {args} expected.mp4"));
        run(
            Path::new(env!("CARGO_BIN_EXE_coreav")),
            &format!("ffmpeg -y {list}-i {input} {args} out.mp4"),
        );
        let expected = kept("expected.mp4");
        assert!(
            expected
                .iter()
                .any(|line| line.contains("\"Sound\"") || line.contains("\"Picture\"")),
            "{input} {args}"
        );
        assert_eq!(kept("out.mp4"), expected, "{input} {args}");
    }
    make("-y -i in.mov -map 0:a -c copy expected.m4a");
    run(
        Path::new(env!("CARGO_BIN_EXE_coreav")),
        "ffmpeg -y -i in.mov -map 0:a -c copy out.m4a",
    );
    assert_eq!(kept("out.m4a"), kept("expected.m4a"));
    for input in ["in.mp4", "keys.mov"] {
        let segments = format!("-i {input} -c copy -f segment -segment_time 1");
        make(&format!("-y {segments} expected%d.mp4"));
        run(
            Path::new(env!("CARGO_BIN_EXE_coreav")),
            &format!("ffmpeg -y {segments} out%d.mp4"),
        );
        for index in 0..4 {
            let expected = kept(&format!("expected{index}.mp4"));
            assert_eq!(
                kept(&format!("out{index}.mp4")),
                expected,
                "{input} {index}"
            );
        }
    }
    for (command, output) in [
        ("clip --start 0 --end 1 in.mp4 plain.mp4", "plain.mp4"),
        ("split --every 1 in.mp4 plain%d.mp4", "plain0.mp4"),
    ] {
        run(Path::new(env!("CARGO_BIN_EXE_coreav")), command);
        let tags = kept(output);
        assert!(
            !tags.iter().any(|line| line.contains(".title=")),
            "{tags:?}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
