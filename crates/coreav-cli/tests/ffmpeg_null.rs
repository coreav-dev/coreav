//! `-f null` against the pinned FFmpeg: a clean input is decoded natively,
//! and any other is left to FFmpeg.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "native-h264",
    feature = "aac"
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Files {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ffmpeg-null-{}-{name}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn make(&self, name: &str, args: &[&str]) -> String {
        let path = self.0.join(name).to_str().unwrap().to_owned();
        let output = ffmpeg().args(args).arg(&path).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        path
    }

    /// H.264 with B-frames and AAC.
    fn source(&self) -> String {
        let video = ["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=25"];
        let audio = ["-f", "lavfi", "-i", "sine=sample_rate=48000"];
        let codecs = ["-c:v", "libx264", "-threads:v", "1", "-c:a", "aac"];
        self.make(
            "source.mp4",
            &[&video[..], &audio, &["-t", "2"], &codecs].concat(),
        )
    }

    /// `source` with the bytes that `change` leaves.
    fn changed(&self, name: &str, source: &str, change: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut bytes = std::fs::read(source).unwrap();
        change(&mut bytes);
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_owned()
    }
}

fn ffmpeg() -> Command {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command.args(["-nostdin", "-v", "error"]);
    command
}

fn coreav(fallback: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.args(["ffmpeg", "-nostdin", "-v", "error"]);
    command.env("COREAV_FALLBACK", fallback);
    command.env_remove("COREAV_STRICT_SAFE");
    command
}

fn native() -> Command {
    coreav(Path::new("none"))
}

fn run(mut command: Command, args: &[&str]) -> Output {
    command.args(args).output().unwrap()
}

/// Where the first box `kind` starts.
fn find(bytes: &[u8], kind: &[u8; 4]) -> usize {
    bytes.windows(4).position(|found| found == kind).unwrap() - 4
}

#[test]
fn a_clean_input_is_decoded_natively() {
    let files = Files::new("clean");
    let source = files.source();
    let fragmented = ["-i", &source, "-c", "copy", "-movflags"];
    let fragmented = [&fragmented[..], &["+frag_keyframe+empty_moov"]].concat();
    let fragmented = files.make("fragmented.mp4", &fragmented);
    let copy = ["-i", &source, "-c", "copy"];
    let video = files.make("video.mp4", &[&copy[..], &["-an"]].concat());
    let audio = files.make("audio.m4a", &[&copy[..], &["-vn"]].concat());
    let unwritten = files.0.join("unwritten").to_str().unwrap().to_owned();
    for source in [&source, &fragmented, &video, &audio] {
        for args in [
            &["-i", source, "-f", "null", "-"][..],
            &["-xerror", "-i", source, "-f", "null", "-"],
            &["-threads", "2", "-i", source, "-f", "null", &unwritten],
            &["-y", "-i", source, "-map", "0", "-f", "null", "/dev/null"],
        ] {
            for command in [native(), ffmpeg()] {
                let output = run(command, args);
                assert!(output.status.success(), "{args:?}: {output:?}");
                assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
                assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
            }
        }
    }
    assert!(!Path::new(&unwritten).exists());
}

/// A fault: its name, what it does to a file, and what the refusal says.
type Fault = (&'static str, fn(&mut Vec<u8>), &'static str);

#[test]
fn a_damaged_input_is_left_to_ffmpeg() {
    let files = Files::new("damaged");
    let source = files.source();
    const TABLES: &str = "sample tables that contradict each other";
    let faults: [Fault; 11] = [
        (
            "no index",
            |bytes| bytes.truncate(find(bytes, b"moov")),
            "no movie box",
        ),
        (
            "zeros at the end of the data",
            |bytes| {
                let (data, index) = (find(bytes, b"mdat"), find(bytes, b"moov"));
                bytes[index - 2000..index].fill(0);
                assert!(index - data > 4000);
            },
            "",
        ),
        (
            "no chunk offsets",
            |bytes| {
                let at = find(bytes, b"stco");
                bytes[at + 6] ^= 0x80;
            },
            "",
        ),
        (
            "no sample sizes",
            |bytes| {
                let at = find(bytes, b"stsz");
                bytes[at + 7] ^= 0x80;
            },
            "",
        ),
        (
            "first chunk",
            |bytes| {
                let at = find(bytes, b"stsc");
                bytes[at + 16] ^= 0x80;
            },
            TABLES,
        ),
        (
            "media header",
            |bytes| {
                let at = find(bytes, b"mdhd");
                bytes[at + 8] ^= 0x40;
            },
            TABLES,
        ),
        (
            "record version",
            |bytes| {
                let at = find(bytes, b"avcC");
                bytes[at + 8] ^= 2;
            },
            "",
        ),
        (
            "length size",
            |bytes| {
                let at = find(bytes, b"avcC");
                bytes[at + 12] ^= 2;
            },
            "",
        ),
        (
            "empty units",
            |bytes| {
                let at = find(bytes, b"mdat") + 8;
                bytes[at..at + 40].fill(0);
            },
            "",
        ),
        (
            "samples of a chunk",
            |bytes| {
                let at = find(bytes, b"stsc");
                bytes[at + 23] += 1;
            },
            TABLES,
        ),
        (
            "a packet without a picture",
            |bytes| {
                // The first B picture becomes filler data.
                let data = find(bytes, b"mdat");
                let at = bytes[data..]
                    .windows(6)
                    .position(|w| w[..2] == [0, 0] && w[4] == 1 && matches!(w[5], 0x9E | 0x9F));
                bytes[data + at.unwrap() + 4] = 12;
            },
            "a packet without a picture",
        ),
    ];
    let fallback = test_oracle::require().ffmpeg();
    for (name, fault, message) in faults {
        let path = files.changed("damaged.mp4", &source, fault);
        let args = ["-xerror", "-i", &path, "-f", "null", "-"];
        let alone = run(native(), &args);
        assert_eq!(alone.status.code(), Some(4), "{name}: {alone:?}");
        assert!(alone.stdout.is_empty(), "{name}: {alone:?}");
        let said = String::from_utf8_lossy(&alone.stderr);
        assert!(said.contains(message), "{name}: {said}");
        let (ours, theirs) = (run(coreav(fallback), &args), run(ffmpeg(), &args));
        assert!(!theirs.status.success(), "{name}: {theirs:?}");
        assert_eq!(ours.status.code(), theirs.status.code(), "{name}: {ours:?}");
    }
    let fragmented = ["-i", &source, "-c", "copy", "-movflags"];
    let fragmented = [&fragmented[..], &["+frag_keyframe+empty_moov"]].concat();
    let fragmented = files.make("fragmented.mp4", &fragmented);
    let empty = files.changed("empty.mp4", &fragmented, |bytes| {
        bytes.truncate(find(bytes, b"moof"));
    });
    let args = ["-i", &empty, "-f", "null", "-"];
    let alone = run(native(), &args);
    assert_eq!(alone.status.code(), Some(4), "{alone:?}");
    let (ours, theirs) = (run(coreav(fallback), &args), run(ffmpeg(), &args));
    assert!(!theirs.status.success(), "{theirs:?}");
    assert_eq!(ours.status.code(), theirs.status.code());
    // Only a message in FFmpeg, unless the parameter set is refused later.
    let cut = files.changed("cut-vui.mp4", &source, |bytes| {
        let at = find(bytes, b"avcC") + 14;
        let end = at + 2 + usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
        bytes[end - 2..end].fill(0);
    });
    let args = ["-i", &cut, "-f", "null", "-"];
    assert_eq!(run(native(), &args).status.code(), Some(4));
    let missing = files.0.join("missing.mp4").to_str().unwrap().to_owned();
    let args = ["-i", &missing, "-f", "null", "-"];
    assert_eq!(run(native(), &args).status.code(), Some(4));
    let (ours, theirs) = (run(coreav(fallback), &args), run(ffmpeg(), &args));
    assert_eq!(ours.status.code(), theirs.status.code());
}

#[test]
fn what_is_not_only_decoding_is_left_to_ffmpeg() {
    let files = Files::new("refused");
    let source = files.source();
    let matroska = files.make("source.mkv", &["-i", &source, "-c", "copy"]);
    let output = files.0.join("o.mp4").to_str().unwrap().to_owned();
    let null = ["-f", "null", "-"];
    for args in [
        [&["-i", &source, "-map", "0:v"][..], &null].concat(),
        [&["-i", &source, "-vn"][..], &null].concat(),
        [&["-i", &source, "-map", "0:v:3"][..], &null].concat(),
        [&["-i", &source, "-af", "loudnorm"][..], &null].concat(),
        [&["-i", &source, "-t", "1"][..], &null].concat(),
        [&["-ss", "1", "-i", &source][..], &null].concat(),
        [&["-i", &source, "-c", "copy"][..], &null].concat(),
        [&["-i", &source, "-c:v", "libx264"][..], &null].concat(),
        [&["-i", &source, "-r", "5"][..], &null].concat(),
        [&["-i", &matroska][..], &null].concat(),
        [&["-i", "-"][..], &null].concat(),
        vec!["-xerror", "-i", &source, "-c", "copy", &output],
    ] {
        let result = run(native(), &args);
        assert_eq!(result.status.code(), Some(4), "{args:?}: {result:?}");
    }
    assert!(!Path::new(&output).exists());
}
