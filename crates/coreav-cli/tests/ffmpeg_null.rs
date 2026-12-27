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
        let colour = ["-color_primaries", "bt709", "-color_trc", "bt709"];
        let matrix = ["-colorspace", "bt709", "-movflags", "+write_colr"];
        self.make(
            "source.mp4",
            &[&video[..], &audio, &["-t", "2"], &codecs, &colour, &matrix].concat(),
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
    let copy = ["-i", &source, "-c", "copy"];
    let first = files.make(
        "first.mp4",
        &[&copy[..], &["-movflags", "+faststart"]].concat(),
    );
    let quicktime = files.make("quicktime.mov", &copy);
    let shaped = files.make("shaped.mov", &[&copy[..], &["-aspect", "2"]].concat());
    let tags = [
        "-metadata",
        "title=T",
        "-metadata",
        "track=3/9",
        "-metadata",
        "compilation=1",
        "-metadata",
        "media_type=9",
        "-metadata:s:v",
        "title=V",
    ];
    let tags = files.make("tags.mp4", &[&copy[..], &tags].concat());
    let phone = files.make("phone.m4v", &copy);
    let video = files.make("video.mp4", &[&copy[..], &["-an"]].concat());
    let audio = files.make("audio.m4a", &[&copy[..], &["-vn"]].concat());
    let unwritten = files.0.join("unwritten").to_str().unwrap().to_owned();
    for source in [
        &source, &first, &quicktime, &shaped, &phone, &tags, &video, &audio,
    ] {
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

#[test]
fn a_mono_stream_whose_box_keeps_the_default_of_two_channels_is_clean() {
    let files = Files::new("mono");
    let source = files.source();
    // From ADTS, the configuration has nothing after the channels, as the
    // one of Apple's encoder.
    let bare = files.make("mono.aac", &["-i", &source, "-vn", "-ac", "1"]);
    let mono = files.make("mono.m4a", &["-i", &bare, "-c", "copy"]);
    let changed = files.changed("default.m4a", &mono, |bytes| {
        let at = find(bytes, b"mp4a") + 24;
        assert_eq!(bytes[at..at + 2], [0, 1]);
        bytes[at + 1] = 2;
    });
    for args in [
        &["-i", &changed, "-f", "null", "-"][..],
        &["-xerror", "-i", &changed, "-f", "null", "-"],
    ] {
        for command in [native(), ffmpeg()] {
            let output = run(command, args);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        }
    }
    let damaged = files.changed("damaged.m4a", &changed, |bytes| {
        let at = find(bytes, b"mdat") + 200;
        bytes[at..at + 100].fill(0xff);
    });
    let args = ["-xerror", "-i", &damaged, "-f", "null", "-"];
    assert_eq!(run(native(), &args).status.code(), Some(4));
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
            "an unknown version or flag",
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
            "a NAL unit of a rare type",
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
    let fragments = ["-c", "copy", "-movflags", "+frag_keyframe+empty_moov"];
    let fragments = files.make(
        "fragments.mp4",
        &[&["-i", &source][..], &fragments].concat(),
    );
    let series = files.changed("a%03d.mp4", &source, |_| {});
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
        [&["-i", &fragments][..], &null].concat(),
        [&["-i", &series][..], &null].concat(),
        [&["-i", "-"][..], &null].concat(),
        vec!["-xerror", "-i", &source, "-c", "copy", &output],
    ] {
        let result = run(native(), &args);
        assert_eq!(result.status.code(), Some(4), "{args:?}: {result:?}");
    }
    assert!(!Path::new(&output).exists());
}

/// A box of a file: where it starts and ends, where its body starts, and its
/// type.
#[derive(Clone, Copy)]
struct Found {
    start: usize,
    body: usize,
    end: usize,
    kind: [u8; 4],
}

/// The boxes between `start` and `end`, with those inside them.
fn boxes(bytes: &[u8], mut start: usize, end: usize, found: &mut Vec<Found>) {
    while start < end {
        let size = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
        let this = Found {
            start,
            body: start + 8,
            end: start + size,
            kind: bytes[start + 4..start + 8].try_into().unwrap(),
        };
        found.push(this);
        let skipped = match &this.kind {
            b"moov" | b"trak" | b"edts" | b"mdia" | b"minf" | b"dinf" | b"stbl" | b"udta"
            | b"ilst" | b"wave" => Some(0),
            b"meta" => Some(4),
            b"dref" | b"stsd" => Some(8),
            b"avc1" => Some(78),
            // The version of QuickTime has four more values, and in `wave` it is empty.
            b"mp4a" if this.end - this.body < 28 => None,
            b"mp4a" => Some(if bytes[this.body + 9] == 1 { 44 } else { 28 }),
            _ => None,
        };
        if let Some(skipped) = skipped {
            boxes(bytes, this.body + skipped, this.end, found);
        }
        start = this.end;
    }
}

fn all_boxes(bytes: &[u8]) -> Vec<Found> {
    let mut found = Vec::new();
    boxes(bytes, 0, bytes.len(), &mut found);
    found
}

impl Files {
    /// `source` as QuickTime.
    fn quicktime(&self, source: &str) -> String {
        self.make("quicktime.mov", &["-i", source, "-c", "copy"])
    }
}

#[test]
fn a_box_of_another_type_is_left_to_ffmpeg() {
    let files = Files::new("boxes");
    let source = files.source();
    let quicktime = files.quicktime(&source);
    for source in [&source, &quicktime] {
        let clean = run(native(), &["-i", source, "-f", "null", "-"]);
        assert!(clean.status.success(), "{clean:?}");
        let all = all_boxes(&std::fs::read(source).unwrap());
        for found in &all {
            // A type that no file has, one that belongs elsewhere, and those of
            // the boxes beside it, one of which is then there twice.
            let next = all.iter().find(|next| next.start == found.end);
            let previous = all.iter().find(|previous| previous.end == found.start);
            let beside = [previous, next]
                .into_iter()
                .flatten()
                .map(|found| found.kind);
            for kind in [*b"xxxx", *b"stsc"].into_iter().chain(beside) {
                if found.kind == kind || matches!(&kind, b"mdat" | b"free") {
                    continue;
                }
                let path = files.changed("box.mp4", source, |bytes| {
                    bytes[found.start + 4..found.body].copy_from_slice(&kind);
                });
                let result = run(native(), &["-i", &path, "-f", "null", "-"]);
                let name = String::from_utf8_lossy(&found.kind);
                assert_eq!(result.status.code(), Some(4), "{name}: {result:?}");
            }
        }
    }
}

#[test]
fn a_changed_bit_outside_the_media_data_is_never_native_success_alone() {
    let files = Files::new("bits");
    let source = files.source();
    let mut native_ones = 0;
    for source in [files.quicktime(&source), source] {
        let bytes = std::fs::read(&source).unwrap();
        let media = all_boxes(&bytes);
        let media = media.iter().find(|found| found.kind == *b"mdat").unwrap();
        // A prime step reaches every bit of a byte and most fields.
        for bit in (0..bytes.len() * 8).step_by(41) {
            if (media.body..media.end).contains(&(bit / 8)) {
                continue;
            }
            let path = files.changed("bit.mp4", &source, |bytes| {
                bytes[bit / 8] ^= 0x80 >> (bit % 8);
            });
            let args = ["-xerror", "-i", &path, "-f", "null", "-"];
            if run(native(), &args).status.success() {
                native_ones += 1;
                let theirs = run(ffmpeg(), &args);
                assert!(theirs.status.success(), "bit {bit}: {theirs:?}");
            }
        }
    }
    assert!(native_ones > 0);
}

#[test]
fn a_box_with_an_impossible_value_is_left_to_ffmpeg() {
    const TABLE: &str = "a table of another length than its count";
    const VALUE: &str = "a box with an unusual value";
    const DISAGREE: &str = "sample tables that contradict each other";
    let files = Files::new("values");
    let source = files.source();
    // The box, where in its body, the value, and what the refusal says.
    for (kind, at, value, message) in [
        (b"dref", 4, 0, VALUE),
        (b"mvhd", 12, 0, "zero timescale"),
        (b"mdhd", 12, 0x8000_0000, VALUE),
        (b"mvhd", 20, 0x0002_0000, VALUE),
        (b"tkhd", 0, 0, VALUE),
        (b"tkhd", 12, 2, "duplicate track ID"),
        (b"tkhd", 40, 0, VALUE),
        (b"elst", 12, 0x8000_0000, VALUE),
        (b"colr", 6, 0x0001_0003, VALUE),
        (b"avc1", 74, 0x0008_0000, VALUE),
        (b"avc1", 74, 0x0008_ffff, VALUE),
        (b"stss", 4, 0, TABLE),
        (b"stts", 4, 0, TABLE),
        (b"stss", 8, 51, DISAGREE),
        (b"stts", 8, 49, DISAGREE),
        (b"stsd", 4, 0, ""),
    ] {
        let path = files.changed("value.mp4", &source, |bytes| {
            let found = all_boxes(bytes);
            let found = found.iter().find(|found| found.kind == *kind).unwrap();
            let at = found.body + at;
            assert!(at + 4 <= found.end);
            bytes[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        });
        let result = run(native(), &["-i", &path, "-f", "null", "-"]);
        let kind = String::from_utf8_lossy(kind);
        assert_eq!(result.status.code(), Some(4), "{kind}: {result:?}");
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(said.contains(message), "{kind}: {said}");
    }
    // The mark for iPods, of which every byte is fixed.
    let phone = files.make("phone.m4v", &["-i", &source, "-c", "copy"]);
    let path = files.changed("mark.m4v", &phone, |bytes| {
        let mark = find(bytes, b"uuid");
        bytes[mark + 8 + 19] = 1;
    });
    let result = run(native(), &["-i", &path, "-f", "null", "-"]);
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    // An order of the boxes that no writer produces.
    let path = files.changed("order.mp4", &source, |bytes| {
        let found = all_boxes(bytes);
        let place = |kind: &[u8; 4]| found.iter().find(|found| found.kind == *kind).unwrap();
        let (header, track) = (place(b"mvhd"), place(b"trak"));
        bytes[header.start..track.end].rotate_left(header.end - header.start);
    });
    let result = run(native(), &["-i", &path, "-f", "null", "-"]);
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    let said = String::from_utf8_lossy(&result.stderr);
    assert!(said.contains("a box out of its order"), "{said}");
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

#[test]
fn damage_that_ffmpeg_finds_is_never_native_success() {
    const VALUES: [u32; 8] = [0, 1, 2, 16, 255, 0x7fff_ffff, 0x8000_0000, u32::MAX];
    let files = Files::new("random");
    let source = files.source();
    let sources = [files.quicktime(&source), source];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut refused = 0;
    for round in 0..300 {
        let source = &sources[round % 2];
        let path = files.changed("random.mp4", source, |bytes| {
            let found = all_boxes(bytes);
            let mut found = found[random.below(found.len())];
            if random.below(2) == 0 {
                let data = all_boxes(bytes);
                found = *data.iter().find(|found| found.kind == *b"mdat").unwrap();
            }
            let length = found.end - found.body;
            if found.kind != *b"mdat" && length >= 4 && random.below(2) == 0 {
                let at = found.body + random.below(length / 4) * 4;
                let value = VALUES[random.below(VALUES.len())];
                bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
            } else {
                let at = found.start + 4 + random.below(found.end - found.start - 4);
                bytes[at] ^= 1 << random.below(8);
            }
        });
        let args = ["-xerror", "-i", &path, "-f", "null", "-"];
        let ours = run(native(), &args);
        match ours.status.code() {
            Some(4) => refused += 1,
            Some(0) => {
                let theirs = run(ffmpeg(), &args);
                assert!(theirs.status.success(), "round {round}: {theirs:?}");
            }
            _ => panic!("round {round}: {ours:?}"),
        }
    }
    assert!(refused > 100, "{refused}");
}

#[test]
fn damaged_slice_data_is_never_native_success() {
    let files = Files::new("slice");
    let source = files.source();
    let bytes = std::fs::read(&source).unwrap();
    let length = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut at = find(&bytes, b"mdat") + 8;
    while bytes[at + 4] & 0x1f != 5 {
        at += 4 + length(at);
    }
    // Most such damage is an error in any decoder. After the rest of it, the
    // data of the slice ends at another place than the last macroblock.
    for at in (at + 40..at + length(at)).step_by(11) {
        let path = files.changed("slice.mp4", &source, |bytes| bytes[at] ^= 1);
        let args = ["-xerror", "-i", &path, "-f", "null", "-"];
        let ours = run(native(), &args);
        if ours.status.code() != Some(4) {
            assert!(ours.status.success(), "byte {at}: {ours:?}");
            let theirs = run(ffmpeg(), &args);
            assert!(theirs.status.success(), "byte {at}: {ours:?} {theirs:?}");
        }
    }
}

#[test]
fn a_stream_number_with_a_sign_is_left_to_ffmpeg() {
    let files = Files::new("sign");
    let source = files.source();
    let video = files.make("video.mp4", &["-i", &source, "-an", "-c", "copy"]);
    let fallback = test_oracle::require().ffmpeg();
    let copy = files.0.join("copy.mkv").to_str().unwrap().to_owned();
    let encode = files.0.join("encode.mp4").to_str().unwrap().to_owned();
    let raw = ["-pix_fmt", "yuv420p", "-f", "rawvideo", "-"];
    let outputs: [&[&str]; 4] = [
        &["-f", "null", "-"],
        &["-c", "copy", &copy],
        &["-c:v", "libx264", &encode],
        &raw,
    ];
    for output in outputs {
        for (map, sound) in [
            ("0:0", true),
            ("0:v:0", true),
            ("0:00", true),
            ("0:+0", false),
            ("0:v:+0", false),
            ("0:-0", false),
            ("0:08", false),
        ] {
            let args = [&["-y", "-i", &video, "-map", map], output].concat();
            let alone = run(native(), &args);
            let expected = if sound { 0 } else { 4 };
            assert_eq!(alone.status.code(), Some(expected), "{args:?}: {alone:?}");
            let (ours, theirs) = (run(coreav(fallback), &args), run(ffmpeg(), &args));
            assert_eq!(theirs.status.success(), sound, "{args:?}: {theirs:?}");
            assert_eq!(
                ours.status.code(),
                theirs.status.code(),
                "{args:?}: {ours:?}"
            );
        }
    }
}

#[test]
fn options_and_values_end_as_in_ffmpeg() {
    let files = Files::new("options");
    let source = files.source();
    let fallback = test_oracle::require().ffmpeg();
    let check = |args: &[&str]| {
        let (alone, ours) = (run(native(), args), run(coreav(fallback), args));
        let theirs = run(ffmpeg(), args);
        // A usage error is named before any fallback, as in other commands.
        if alone.status.code() != Some(2) {
            assert_eq!(
                ours.status.code(),
                theirs.status.code(),
                "{args:?}: {ours:?}"
            );
        }
        assert_eq!(ours.stdout, theirs.stdout, "{args:?}");
        if alone.status.success() {
            assert!(theirs.status.success(), "{args:?}: {theirs:?}");
            assert!(theirs.stderr.is_empty(), "{args:?}: {theirs:?}");
        }
        alone.status.code()
    };
    let options: [&[&str]; 21] = [
        &["-xerror"],
        &["-y"],
        &["-n"],
        &["-hide_banner"],
        &["-threads", "1"],
        &["-threads", "64"],
        &["-threads", "-1"],
        &["-threads", "x"],
        &["-threads", "2147483648"],
        &["-max_muxing_queue_size", "1024"],
        &["-max_muxing_queue_size", "2147483648"],
        &["-t", "1"],
        &["-t", "notatime"],
        &["-map", "0"],
        &["-map", "0:9"],
        &["-map", "1:0"],
        &["-frames:v", "x"],
        &["-an"],
        &["-nostats"],
        &["-err_detect", "explode"],
        &["-nosuch"],
    ];
    for option in options {
        for args in [
            [option, &["-i", &source, "-f", "null", "-"]].concat(),
            [&["-i", &source], option, &["-f", "null", "-"]].concat(),
            [&["-i", &source, "-f", "null", "-"], option].concat(),
        ] {
            check(&args);
            // Without `-f null`, `-xerror` is left to FFmpeg, and so is the
            // rest of its command.
            assert_ne!(check(&[&["-xerror"], &args[..]].concat()), Some(2));
        }
    }
    // Several outputs, an output that is the input, and `-xerror` with
    // another output or none.
    let copy = files.0.join("copy.mkv").to_str().unwrap().to_owned();
    for (args, alone) in [
        (
            &["-i", &source, "-f", "null", "-", "-f", "null", "-"][..],
            4,
        ),
        (
            &[
                "-y", "-i", &source, "-f", "null", &source, "-f", "null", "-",
            ],
            4,
        ),
        (&["-y", "-i", &source, "-f", "null", &source], 0),
        (
            &["-xerror", "-y", "-n", "-i", &source, "-f", "null", "-"],
            4,
        ),
        (&["-xerror", "-i", &source], 4),
        (&["-xerror", "-y", "-i", &source, "-c", "copy", &copy], 4),
        (
            &["-xerror", "-y", "-i", &source, "-t", "notatime", &copy],
            4,
        ),
    ] {
        assert_eq!(check(args), Some(alone), "{args:?}");
    }
}
