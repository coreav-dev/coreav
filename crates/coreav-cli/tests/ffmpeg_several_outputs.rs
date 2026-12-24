//! One input written to several outputs: each is the file its own command
//! writes, and a command that fails leaves what the pinned FFmpeg leaves.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

mod encoded_mp4;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use encoded_mp4::{Fixture, ffmpeg, native, observed, probe};

fn source(dir: &Path) {
    let video = "testsrc2=size=64x48:rate=10:duration=2";
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let inputs = ["-f", "lavfi", "-i", video, "-f", "lavfi", "-i", tone];
    let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    let audio = ["-c:a", "aac", "-aac_pns", "0", "in.mp4"];
    ffmpeg(&[&inputs, &coded[..], &audio].concat(), dir);
    let raw = ["-i", "in.mp4", "-ac", "1", "-f", "s16le", "in.raw"];
    ffmpeg(&raw, dir);
}

const RAW: [&str; 8] = ["-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "in.raw"];

/// Every file of `dir`, hidden ones too, with its bytes.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| {
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect()
}

/// The options of an output and its name.
type Written<'a> = (&'a [&'a str], &'a str);

#[test]
fn each_output_is_the_file_its_own_command_writes() {
    let fixture = Fixture::new("several-outputs");
    let dir = &fixture.0;
    source(dir);
    let mp3: &[&str] = &["-vn", "-c:a", "libmp3lame"];
    let cases: &[(&[&str], &[Written])] = &[
        (&[], &[(&[], "a.mp4"), (&[], "b.mp4")]),
        (&[], &[(&[], "a.mp4"), (&["-c", "copy"], "b.mkv")]),
        (
            &[],
            &[(&["-c", "copy"], "a.mkv"), (&["-c", "copy"], "b.mp4")],
        ),
        (
            &[],
            &[
                (&["-c:v", "copy", "-c:a", "aac"], "a.mp4"),
                (&["-c", "copy"], "b.mkv"),
            ],
        ),
        (
            &["-ss", "0.5"],
            &[(&["-t", "1"], "a.mp4"), (&["-an"], "b.mp4")],
        ),
        (
            &[],
            &[
                (&["-an"], "a.mp4"),
                (mp3, "b.mp3"),
                (&["-vn", "-c", "copy"], "c.m4a"),
            ],
        ),
    ];
    for (input, outputs) in cases {
        let arguments: Vec<&str> = outputs
            .iter()
            .flat_map(|(options, file)| options.iter().chain([file]))
            .copied()
            .collect();
        let (last, options) = arguments.split_last().unwrap();
        let before = files(dir).len();
        let result = native(dir, input, "in.mp4", options, last);
        assert!(result.status.success(), "{input:?} {outputs:?}: {result:?}");
        assert_eq!(files(dir).len(), before + outputs.len(), "{outputs:?}");
        let mine: Vec<_> = outputs
            .iter()
            .map(|(_, file)| std::fs::read(dir.join(file)).unwrap())
            .collect();
        ffmpeg(&[*input, &["-i", "in.mp4"], &arguments].concat(), dir);
        for ((options, file), mine) in outputs.iter().zip(mine) {
            let single = format!("single-{file}");
            let result = native(dir, input, "in.mp4", options, &single);
            assert!(result.status.success(), "{options:?} {file}: {result:?}");
            assert!(
                std::fs::read(dir.join(&single)).unwrap() == mine,
                "{input:?} {options:?} {file}"
            );
            if file.ends_with(".mp4") {
                assert_eq!(observed(dir, &single), observed(dir, file), "{outputs:?}");
            } else {
                let times = ["-show_entries", "packet=stream_index,pts,dts,duration"];
                let packets = |file| probe(dir, &[&times[..], &["-of", "csv", file]].concat());
                assert_eq!(packets(&single), packets(file), "{outputs:?} {file}");
            }
            std::fs::remove_file(dir.join(single)).unwrap();
            std::fs::remove_file(dir.join(file)).unwrap();
        }
    }
}

/// A command in a directory of its own holding `kept` files and the source,
/// and the files it leaves there.
fn left(
    dir: &Path,
    broken: bool,
    kept: &[&str],
    program: &mut Command,
) -> (Output, BTreeMap<String, Vec<u8>>, bool) {
    let work = dir.join("work");
    std::fs::create_dir(&work).unwrap();
    let from = if broken { "broken.mp4" } else { "in.mp4" };
    std::fs::copy(dir.join(from), work.join("in.mp4")).unwrap();
    std::fs::copy(dir.join("in.raw"), work.join("in.raw")).unwrap();
    for file in kept {
        std::fs::write(work.join(file), b"kept").unwrap();
    }
    let before = files(&work);
    let result = program
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let after = files(&work);
    std::fs::remove_dir_all(&work).unwrap();
    let untouched = before == after;
    (result, after, untouched)
}

/// The failures come before anything is planned, while an output is planned,
/// and after the first output is written in full.
#[test]
fn a_failure_leaves_nothing_and_the_fallback_leaves_what_ffmpeg_leaves() {
    let fixture = Fixture::new("several-outputs-failure");
    let dir = &fixture.0;
    source(dir);
    let mut bytes = std::fs::read(dir.join("in.mp4")).unwrap();
    let place = ["-select_streams", "v", "-show_entries", "packet=pos,size"];
    let packets = probe(dir, &[&place[..], &["-of", "csv=p=0", "in.mp4"]].concat());
    let (size, at) = packets.lines().nth(12).unwrap().split_once(',').unwrap();
    let (size, at): (usize, usize) = (size.parse().unwrap(), at.parse().unwrap());
    bytes[at + 5..at + size].fill(0xff);
    std::fs::write(dir.join("broken.mp4"), bytes).unwrap();
    let oracle = test_oracle::require().ffmpeg().to_path_buf();
    let cases: &[(bool, &[&str], &str)] = &[
        (false, &[], "-y -i in.mp4 a.mp4 missing/b.mp4"),
        (false, &[], "-y -i in.mp4 missing/a.mp4 b.mp4"),
        (false, &["a.mp4"], "-y -i in.mp4 a.mp4 missing/b.mp4"),
        (false, &[], "-y -i in.mp4 a.mp4 -c copy b.webm"),
        (
            false,
            &[],
            "-y -i in.mp4 -c:v copy -c:a aac a.mp4 -c copy b.webm",
        ),
        (false, &[], "-y -i in.mp4 a.mp4 -c copy -map 0:5 b.mp4"),
        (false, &[], "-y -i in.mp4 a.mp4 -c:v missing b.mp4"),
        (false, &[], "-y -i in.mp4 a.mp4 -t abc b.mp4"),
        (false, &[], "-y -i in.mp4 a.mp4 b.missing"),
        (false, &[], "-y -i in.mp4 a.mp4 in.mp4"),
        (false, &[], "-y -i in.mp4 -c copy a.mp4 -c copy a.mp4"),
        (false, &[], "-y -i in.mp4 -c copy a.mp4 -c copy ./a.mp4"),
        (false, &["b.mp4"], "-i in.mp4 a.mp4 b.mp4"),
        (false, &["b.mp4"], "-n -i in.mp4 a.mp4 b.mp4"),
        (false, &["a.mp4"], "-n -i in.mp4 a.mp4 b.mp4"),
        (false, &[], "-y -i in.mp4 a.mp4 -frames:v 1 b.png"),
        (
            false,
            &[],
            "-n -f s16le -ar 48000 -ac 1 -i in.raw a.wav missing/b.wav",
        ),
        (
            false,
            &["b.wav"],
            "-n -f s16le -ar 48000 -ac 1 -i in.raw a.wav b.wav",
        ),
        (true, &["a.mp4"], "-y -i in.mp4 -c copy a.mp4 b.mp4"),
        (true, &[], "-y -i in.mp4 a.mp4 -c copy b.mp4"),
    ];
    for (broken, kept, line) in cases {
        let arguments: Vec<&str> = line.split(' ').collect();
        let coreav = |fallback: &Path| {
            let mut program = Command::new(env!("CARGO_BIN_EXE_coreav"));
            program
                .arg("ffmpeg")
                .args(&arguments)
                .env("COREAV_FFMPEG", &oracle)
                .env("COREAV_X264", dir.join("no-x264-program"))
                .env("COREAV_FALLBACK", fallback)
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .env_remove("COREAV_STRICT_SAFE");
            program
        };
        let none = dir.join("no-whole-command-fallback");
        let (result, _, untouched) = left(dir, *broken, kept, &mut coreav(&none));
        assert_eq!(result.status.code(), Some(4), "{line}: {result:?}");
        assert!(untouched, "{line}: {result:?}");
        let (result, after, _) = left(dir, *broken, kept, &mut coreav(&oracle));
        let mut reference = Command::new(&oracle);
        let (expected, wanted, _) = left(dir, *broken, kept, reference.args(&arguments));
        assert_eq!(result.status.code(), expected.status.code(), "{line}");
        assert!(after == wanted, "{line}: {result:?}");
    }
}

/// `coreav ffmpeg` with `line`, run by a shell that first writes files whose
/// names hold the program's own process id for `$$`.
fn over(dir: &Path, markers: &[&str], line: &[&str]) -> Output {
    let print = |marker| format!("printf kept > \"{marker}\"; ");
    let script: String = markers.iter().copied().map(print).collect();
    Command::new("bash")
        .args(["-c", &(script + "exec \"$@\""), "--"])
        .arg(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffmpeg")
        .args(line)
        .current_dir(dir)
        .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
        .env_remove("COREAV_STRICT_SAFE")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn raw_audio_is_written_to_each_output() {
    let fixture = Fixture::new("several-outputs-raw");
    let dir = &fixture.0;
    source(dir);
    let single = over(dir, &[], &[&["-n"], &RAW[..], &["single.wav"]].concat());
    assert!(single.status.success(), "{single:?}");
    let both = over(dir, &[], &[&["-n"], &RAW[..], &["a.wav", "b.wav"]].concat());
    assert!(both.status.success(), "{both:?}");
    let files = files(dir);
    assert!(files["a.wav"] == files["single.wav"]);
    assert!(files["b.wav"] == files["single.wav"]);
    assert_eq!(files.len(), 5, "{:?}", files.keys());
}

/// A file that already has the name an output is held under is not the
/// command's to replace or remove.
#[test]
fn a_file_with_a_held_name_is_kept() {
    let fixture = Fixture::new("several-outputs-names");
    let dir = &fixture.0;
    source(dir);
    let copy = ["-c", "copy"];
    for index in [0, 1] {
        for last in ["b.mp4", "missing/b.mp4"] {
            let name = ["a.mp4", "b.mp4"][index];
            let marker = format!(".{name}.coreav-$$-{index}.part");
            let line = [
                &["-y", "-i", "in.mp4"],
                &copy[..],
                &["a.mp4"],
                &copy,
                &[last],
            ]
            .concat();
            let before = files(dir).len();
            let result = over(dir, &[&marker], &line);
            assert_eq!(result.status.code(), Some(4), "{marker} {last}: {result:?}");
            let after = files(dir);
            assert_eq!(
                after.len(),
                before + 1,
                "{marker} {last}: {:?}",
                after.keys()
            );
            let kept = after.iter().find(|(name, _)| name.ends_with(".part"));
            let (name, bytes) = kept.unwrap();
            assert_eq!(bytes, b"kept");
            std::fs::remove_file(dir.join(name)).unwrap();
        }
    }
}

#[test]
fn long_names_that_begin_alike_are_written() {
    let fixture = Fixture::new("several-outputs-long");
    let dir = &fixture.0;
    source(dir);
    let names = [format!("{:0247}.mp4", 0), format!("{:0247}.mp4", 1)];
    let (first, last) = (&names[0][..], &names[1][..]);
    let options = ["-c", "copy", first, "-c", "copy", "-an"];
    let result = native(dir, &["-y"], "in.mp4", &options, last);
    assert!(result.status.success(), "{result:?}");
    for (name, options) in [(first, &options[..2]), (last, &options[3..])] {
        let single = native(dir, &["-y"], "in.mp4", options, "single.mp4");
        assert!(single.status.success(), "{single:?}");
        let files = files(dir);
        assert!(files[name] == files["single.mp4"], "{name}");
    }
}

#[test]
fn a_file_that_a_list_names_is_not_an_output() {
    let fixture = Fixture::new("several-outputs-list");
    let dir = &fixture.0;
    source(dir);
    std::fs::copy(dir.join("in.mp4"), dir.join("second.mp4")).unwrap();
    std::fs::write(dir.join("list.txt"), "file in.mp4\nfile second.mp4\n").unwrap();
    let before = files(dir);
    let join = ["-y", "-f", "concat", "-i", "list.txt", "-c", "copy"];
    for (outputs, code) in [
        (&["in.mp4"][..], 2),
        (&["in.mp4", "-c", "copy", "b.mp4"], 4),
        (&["b.mp4", "-c", "copy", "second.mp4"], 4),
    ] {
        let result = over(dir, &[], &[&join[..], outputs].concat());
        assert_eq!(result.status.code(), Some(code), "{outputs:?}: {result:?}");
        assert!(files(dir) == before, "{outputs:?}");
    }
    let result = over(
        dir,
        &[],
        &[&join[..], &["a.mp4", "-c", "copy", "b.mp4"]].concat(),
    );
    assert!(result.status.success(), "{result:?}");
    let after = files(dir);
    assert!(after["a.mp4"] == after["b.mp4"]);
}
