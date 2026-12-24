//! H.264 field order and cover picture fields agree with the pinned FFmpeg.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[allow(dead_code)]
mod edited_mp4;
#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use edited_mp4::{UNIT, edited, table};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("field-order-{name}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    /// `bitexact`, because FFmpeg's random Matroska IDs can hold the bytes of
    /// an element that a test looks for.
    fn make(&self, name: &str, options: &[&str]) -> PathBuf {
        let path = self.0.join(name);
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(options)
            .args(["-fflags", "+bitexact"])
            .arg(&path)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        path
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

fn native(path: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffprobe")
        .args(options)
        .arg(path)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap()
}

fn reference(path: &Path, options: &[&str]) -> Output {
    Command::new(test_oracle::require().ffprobe())
        .arg("-hide_banner")
        .args(options)
        .arg(path)
        .output()
        .unwrap()
}

/// Requires the native streams to be the reference's, and returns them.
fn same_streams(path: &Path) -> serde_json::Value {
    let options = ["-v", "error", "-of", "json", "-show_streams"];
    let (native, reference) = (native(path, &options), reference(path, &options));
    assert!(
        native.status.success() && reference.status.success(),
        "{path:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        String::from_utf8_lossy(&reference.stdout),
        "{path:?}"
    );
    serde_json::from_slice(&native.stdout).unwrap()
}

fn same_order(path: &Path, expected: &str) {
    let streams = same_streams(path);
    assert_eq!(streams["streams"][0]["field_order"], expected, "{path:?}");
}

/// The entry alone, for streams of a few pictures whose rates differ.
fn order(output: Output, path: &Path) -> String {
    assert!(output.status.success(), "{path:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().next().unwrap().to_owned()
}

const ORDER: [&str; 6] = [
    "-v",
    "quiet",
    "-show_entries",
    "stream=field_order",
    "-of",
    "default=nk=1:nw=1",
];

fn same_entry(path: &Path, expected: &str) {
    let (native, reference) = (native(path, &ORDER), reference(path, &ORDER));
    let orders = (order(native, path), order(reference, path));
    let expected = (expected.to_owned(), expected.to_owned());
    assert_eq!(orders, expected, "{path:?}");
}

/// A NAL unit written bit by bit (H.264 7.2, 7.4.1.1).
struct Nal(u8, String);

impl Nal {
    fn new(header: u8) -> Self {
        Self(header, String::new())
    }

    fn u(mut self, value: u32, bits: usize) -> Self {
        if bits > 0 {
            self.1.push_str(&format!("{value:0bits$b}"));
        }
        self
    }

    fn ue(self, values: &[u32]) -> Self {
        values.iter().fold(self, |nal, value| {
            let bits = (32 - (value + 1).leading_zeros()) as usize;
            nal.u(value + 1, 2 * bits - 1)
        })
    }

    fn se(self, value: i32) -> Self {
        let magnitude = value.unsigned_abs();
        self.ue(&[if value > 0 {
            2 * magnitude - 1
        } else {
            2 * magnitude
        }])
    }

    fn align(mut self) -> Self {
        while self.1.len() % 8 != 0 {
            self.1.push('0');
        }
        self
    }

    /// The unit after its start code, with the stop bit.
    fn end(self) -> Vec<u8> {
        let nal = self.u(1, 1).align();
        let mut out = vec![0, 0, 0, 1, nal.0];
        let mut zeros = 0;
        for bits in nal.1.as_bytes().chunks(8) {
            let byte = bits.iter().fold(0, |byte, bit| byte << 1 | (bit - b'0'));
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Frame,
    Top,
    Bottom,
}

use Shape::{Bottom, Frame, Top};

/// A stream of 16x32 intra pictures of raw samples (`I_PCM`), whose
/// sequence allows field coding.
#[derive(Clone)]
struct Coded {
    poc_type: u32,
    /// `offset_for_top_to_bottom_field`.
    offset: i32,
    /// `delta_pic_order_cnt[0]` and `[1]`; `None` when always zero.
    deltas: Option<[i32; 2]>,
    /// `delta_pic_order_cnt_bottom`, or `delta_pic_order_cnt[1]`, is coded.
    bottom_poc: bool,
    /// The `pic_struct` of the timing messages before each picture.
    before: Vec<u32>,
    /// All of them in one NAL unit.
    together: bool,
    pictures: Vec<Shape>,
    /// In macroblocks.
    width: u32,
    /// Bytes of user data before the first picture.
    user_data: usize,
}

impl Coded {
    fn of(pictures: &[Shape]) -> Self {
        Self {
            poc_type: 0,
            offset: 0,
            deltas: Some([0, 0]),
            bottom_poc: true,
            before: Vec::new(),
            together: false,
            pictures: pictures.to_vec(),
            width: 1,
            user_data: 0,
        }
    }

    fn picture_set(bottom_poc: bool) -> Vec<u8> {
        let nal = Nal::new(0x68).ue(&[0, 0]).u(0, 1).u(bottom_poc.into(), 1);
        nal.ue(&[0, 0, 0]).u(0, 3).ue(&[0, 0, 0]).u(0, 3).end()
    }

    fn messages(kinds: &[u32]) -> Vec<u8> {
        let mut nal = Nal::new(0x06);
        for &kind in kinds {
            // One `clock_timestamp_flag` for each clock (table D-1).
            let clocks = [1, 1, 1, 2, 2, 3, 3, 2, 3].get(kind as usize);
            nal = nal.u(1, 8).u(1, 8).u(kind, 4);
            nal = nal.u(0, *clocks.unwrap_or(&0)).align();
        }
        nal.end()
    }

    fn stream(&self) -> Vec<u8> {
        let mut nal = Nal::new(0x67).u(77, 8).u(0, 8).u(30, 8);
        nal = nal.ue(&[0, 0, self.poc_type]);
        if self.poc_type == 0 {
            nal = nal.ue(&[0]);
        } else if self.poc_type == 1 {
            nal = nal.u(self.deltas.is_none().into(), 1).se(0);
            nal = nal.se(self.offset).ue(&[1]).se(4);
        }
        nal = nal.ue(&[1]).u(0, 1).ue(&[self.width - 1, 0]);
        // Fields allowed, no cropping, and usability information with 25
        // frames a second and picture structures.
        nal = nal.u(0b00_1010_0001, 10).u(1, 32).u(50, 32).u(0b100, 3);
        nal = nal.u((!self.before.is_empty()).into(), 1);
        let mut out = nal.u(0, 1).end();
        out.extend(Self::picture_set(self.bottom_poc));
        if self.user_data > 0 {
            let mut nal = Nal::new(0x06).u(5, 8);
            for _ in 0..self.user_data / 255 {
                nal = nal.u(255, 8);
            }
            nal = nal.u((self.user_data % 255) as u32, 8);
            for _ in 0..self.user_data {
                nal = nal.u(0x55, 8);
            }
            out.extend(nal.end());
        }
        let (mut frame, mut order, mut open) = (0, 0, None);
        for (n, &shape) in self.pictures.iter().enumerate() {
            let second = shape != Frame && open.is_some_and(|first| first != shape);
            if n > 0 && !second {
                frame += 1;
            }
            open = (shape != Frame && !second).then_some(shape);
            if self.together && !self.before.is_empty() {
                out.extend(Self::messages(&self.before));
            } else {
                for &kind in &self.before {
                    out.extend(Self::messages(&[kind]));
                }
            }
            // An intra slice: IDR for the first picture.
            let mut nal = Nal::new(if n == 0 { 0x65 } else { 0x61 }).ue(&[0, 7, 0]);
            nal = nal.u(frame % 16, 4).u((shape != Frame).into(), 1);
            if shape != Frame {
                nal = nal.u((shape == Bottom).into(), 1);
            }
            if n == 0 {
                nal = nal.ue(&[0]);
            }
            let deltas = self.deltas.unwrap_or_default();
            let coded = self.bottom_poc && shape == Frame;
            if self.poc_type == 0 {
                nal = nal.u(order % 16, 4);
                order += if shape == Frame { 2 } else { 1 };
            } else if self.poc_type == 1 && self.deltas.is_some() {
                nal = nal.se(deltas[0]);
            }
            if coded && (self.poc_type == 0 || self.poc_type == 1 && self.deltas.is_some()) {
                nal = nal.se(deltas[1]);
            }
            nal = nal.u(0, if n == 0 { 2 } else { 1 }).se(0);
            for _ in 0..self.width * if shape == Frame { 2 } else { 1 } {
                nal = nal.ue(&[25]).align();
                for _ in 0..384 {
                    nal = nal.u(100, 8);
                }
            }
            out.extend(nal.end());
        }
        out
    }

    /// The stream in each container, none of which states an order.
    fn files(&self, fixtures: &Fixtures, name: &str) -> [PathBuf; 4] {
        let raw = format!("{name}.h264");
        fixtures.write(&raw, &self.stream());
        let mp4 = format!("{name}.mp4");
        // The stream's own times leave the first picture out.
        let times = "setts=ts=N/(25*TB):duration=1/(25*TB)";
        let options = ["-r", "25", "-i", &raw, "-c", "copy", "-bsf:v", times];
        fixtures.make(&mp4, &options);
        let copy = |suffix: &str, more: &[&str]| {
            let options = [&["-i", &mp4, "-c", "copy"], more].concat();
            fixtures.make(&format!("{name}{suffix}"), &options)
        };
        let fragments = ["-movflags", "frag_keyframe+empty_moov"];
        [
            fixtures.0.join(&mp4),
            copy("-fragments.mp4", &fragments),
            unstated(&copy(".mkv", &[])),
            copy(".ts", &[]),
        ]
    }

    fn same(&self, fixtures: &Fixtures, name: &str, expected: &str) {
        for path in self.files(fixtures, name) {
            same_entry(&path, expected);
        }
    }
}

/// Makes `FlagInterlaced` and `FieldOrder` of a Matroska file `Void`.
fn unstated(path: &Path) -> PathBuf {
    let mut bytes = std::fs::read(path).unwrap();
    if let Some(flag) = bytes.windows(2).position(|w| w == [0x9A, 0x81]) {
        bytes[flag] = 0xEC;
        if bytes[flag + 3..].starts_with(&[0x9D, 0x81]) {
            bytes[flag + 3] = 0xEC;
        }
        std::fs::write(path, bytes).unwrap();
    }
    path.to_owned()
}

/// Puts two samples of an MP4 file in one, over and over.
fn paired(path: &Path) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap();
    let find = |bytes: &[u8], kind: &[u8]| {
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap();
        moov + bytes[moov..].windows(4).position(|w| w == kind).unwrap() + 8
    };
    let word = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let put = |bytes: &mut Vec<u8>, at: usize, value: u32| {
        bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
    };
    let stsz = find(&bytes, b"stsz");
    assert_eq!(word(&bytes, stsz), 0);
    let count = word(&bytes, stsz + 4) / 2;
    for n in 0..count as usize {
        let at = stsz + 8 + 8 * n;
        let size = word(&bytes, at) + word(&bytes, at + 4);
        put(&mut bytes, stsz + 8 + 4 * n, size);
    }
    put(&mut bytes, stsz + 4, count);
    let stts = find(&bytes, b"stts");
    assert_eq!(word(&bytes, stts), 1);
    let delta = word(&bytes, stts + 8) * 2;
    put(&mut bytes, stts + 4, count);
    put(&mut bytes, stts + 8, delta);
    let stsc = find(&bytes, b"stsc");
    assert_eq!(word(&bytes, stsc), 1);
    let chunk = word(&bytes, stsc + 8) / 2;
    put(&mut bytes, stsc + 8, chunk);
    bytes
}

const SOURCE: [&str; 4] = ["-f", "lavfi", "-i", "testsrc2=s=128x96:r=25:d=0.4"];

fn encode(fixtures: &Fixtures, name: &str, params: &str, more: &[&str]) -> PathBuf {
    let mut options = SOURCE.to_vec();
    options.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-threads:v", "1"]);
    options.extend(["-x264-params", params]);
    options.extend(more);
    fixtures.make(name, &options)
}

/// Adds a `fiel` box to the only sample entry of a file that ends in `moov`.
fn with_fiel(bytes: &[u8], fiel: [u8; 2]) -> Vec<u8> {
    let find = |kind: &[u8], from: usize| {
        from + bytes[from..].windows(4).position(|w| w == kind).unwrap() - 4
    };
    let moov = find(b"moov", 0);
    assert!(find(b"mdat", 0) < moov);
    let mut out = bytes.to_vec();
    for kind in [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1",
    ] {
        let at = find(kind, moov);
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) + 10;
        out[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    let at = find(b"avcC", moov);
    let mut entry = vec![0, 0, 0, 10];
    entry.extend_from_slice(b"fiel");
    entry.extend_from_slice(&fiel);
    out.splice(at..at, entry);
    out
}

#[test]
fn h264_pictures_state_their_field_order_as_the_pinned_ffmpeg_reads_it() {
    let fixtures = Fixtures::new("pictures");
    for (name, params, expected) in [
        ("top", "tff=1", "tt"),
        ("bottom", "bff=1", "bb"),
        ("frames", "fake-interlaced=1", "progressive"),
        ("top-stated", "tff=1:pic-struct=1", "tt"),
        ("bottom-stated", "bff=1:pic-struct=1", "bb"),
        (
            "frames-stated",
            "fake-interlaced=1:pic-struct=1",
            "progressive",
        ),
        ("progressive", "bframes=0", "progressive"),
    ] {
        let mp4 = encode(&fixtures, &format!("{name}.mp4"), params, &[]);
        same_order(&mp4, expected);
        let options = ["-i", mp4.to_str().unwrap()];
        let summary = native(&mp4, &["-i"]);
        assert!(summary.status.success(), "{name}");
        assert_eq!(
            String::from_utf8_lossy(&summary.stderr),
            String::from_utf8_lossy(&reference(&mp4, &["-i"]).stderr),
        );
        let copy = |suffix: &str, more: &[&str]| {
            let options: Vec<&str> = options
                .iter()
                .chain(&["-c", "copy"])
                .chain(more)
                .copied()
                .collect();
            fixtures.make(&format!("{name}{suffix}"), &options)
        };
        same_order(
            &copy("-fragments.mp4", &["-movflags", "frag_keyframe+empty_moov"]),
            expected,
        );
        same_order(&copy(".mov", &[]), expected);
        let mkv = copy(".mkv", &[]);
        same_order(&mkv, expected);
        // `FlagInterlaced` becomes a Void element.
        let mut bytes = std::fs::read(&mkv).unwrap();
        let flag = bytes.windows(2).position(|w| w == [0x9A, 0x81]).unwrap();
        bytes[flag] = 0xEC;
        same_order(
            &fixtures.write(&format!("{name}-unstated.mkv"), &bytes),
            expected,
        );
    }
}

#[test]
fn the_first_picture_and_the_container_decide_the_field_order() {
    let fixtures = Fixtures::new("decide");
    for (name, params) in [("top", "tff=1:bframes=0"), ("bottom", "bff=1:bframes=0")] {
        encode(&fixtures, &format!("{name}.mp4"), params, &[]);
        encode(
            &fixtures,
            &format!("one-{name}.mp4"),
            params,
            &["-frames:v", "1"],
        );
    }
    for (first, rest, expected) in [("one-top", "bottom", "tt"), ("one-bottom", "top", "bb")] {
        let list = format!("file '{first}.mp4'\nfile '{rest}.mp4'\n");
        fixtures.write("list.txt", list.as_bytes());
        let joined = fixtures.make(
            &format!("{first}-{rest}.mp4"),
            &["-f", "concat", "-i", "list.txt", "-c", "copy"],
        );
        same_order(&joined, expected);
    }
    for (name, order, expected) in [("top", 6, "bb"), ("bottom", 1, "tt")] {
        let source = format!("{name}.mp4");
        let mkv = fixtures.make(&format!("{name}.mkv"), &["-i", &source, "-c", "copy"]);
        let mut bytes = std::fs::read(&mkv).unwrap();
        let at = bytes.windows(2).position(|w| w == [0x9D, 0x81]).unwrap();
        bytes[at + 2] = order;
        same_order(&fixtures.write(&format!("{name}.mkv"), &bytes), expected);
    }
    let top = std::fs::read(fixtures.0.join("top.mp4")).unwrap();
    for (n, (fiel, expected)) in [
        ([1, 0], "progressive"),
        ([2, 6], "bb"),
        ([2, 9], "tb"),
        ([0, 0], "tt"),
    ]
    .into_iter()
    .enumerate()
    {
        same_order(
            &fixtures.write(&format!("fiel-{n}.mp4"), &with_fiel(&top, fiel)),
            expected,
        );
    }
}

#[test]
fn picture_order_counts_and_timing_messages_give_the_field_order() {
    let fixtures = Fixtures::new("counts");
    let frames = Coded::of(&[Frame; 4]);
    for (poc_type, offset, deltas, bottom_poc, expected) in [
        (0, 0, Some([0, 1]), true, "tt"),
        (0, 0, Some([0, -1]), true, "bb"),
        (0, 0, Some([0, 0]), false, "progressive"),
        (1, 1, None, false, "tt"),
        (1, -1, None, true, "bb"),
        (1, 0, None, false, "progressive"),
        (1, 1, Some([0, 0]), false, "tt"),
        (1, 1, Some([0, -1]), true, "progressive"),
        (1, 1, Some([0, -2]), true, "bb"),
        (1, 0, Some([3, 0]), true, "progressive"),
        (2, 0, None, true, "progressive"),
    ] {
        let coded = Coded {
            poc_type,
            offset,
            deltas,
            bottom_poc,
            ..frames.clone()
        };
        let name = format!("type{poc_type}-{offset}-{deltas:?}-{bottom_poc}");
        let name = name.replace(['[', ']', '(', ')', ',', ' '], "_");
        coded.same(&fixtures, &name, expected);
    }
    // The counts say otherwise where the messages decide.
    let counted = |delta: i32| Coded {
        deltas: Some([0, delta]),
        ..frames.clone()
    };
    for (kind, delta, expected) in [
        (0, 1, "progressive"),
        (1, 1, "progressive"),
        (2, 1, "progressive"),
        (3, -1, "tt"),
        (4, 1, "bb"),
        (5, -1, "tt"),
        (6, 1, "bb"),
        (7, 1, "progressive"),
        (8, 1, "progressive"),
        (9, 1, "tt"),
        (15, 1, "tt"),
    ] {
        let coded = Coded {
            before: vec![kind],
            ..counted(delta)
        };
        coded.same(&fixtures, &format!("struct{kind}"), expected);
    }
    for (first, last, expected) in [
        (3, 4, "bb"),
        (4, 0, "progressive"),
        (0, 7, "progressive"),
        (7, 0, "progressive"),
    ] {
        for together in [false, true] {
            let coded = Coded {
                before: vec![first, last],
                together,
                ..counted(1)
            };
            let name = format!("last{first}{last}{together}");
            coded.same(&fixtures, &name, expected);
            let ts = fixtures.0.join(format!("{name}.ts"));
            let packets = [
                "-v",
                "quiet",
                "-show_entries",
                "packet=pts,dts,duration",
                "-of",
                "csv",
            ];
            assert_eq!(
                String::from_utf8(native(&ts, &packets).stdout).unwrap(),
                String::from_utf8(reference(&ts, &packets).stdout).unwrap(),
                "{name}"
            );
        }
    }
}

#[test]
fn a_field_names_its_parity_only_where_the_pinned_ffmpeg_says_so() {
    let fixtures = Fixtures::new("fields");
    let pairs = |name: &str, mp4: &Path| {
        let source = format!("{name}-pairs.mp4");
        let pairs = fixtures.write(&source, &paired(mp4));
        let copy = |suffix: &str, more: &[&str]| {
            let options = [&["-i", &source, "-c", "copy"], more].concat();
            fixtures.make(&format!("{name}-pairs{suffix}"), &options)
        };
        let fragments = ["-movflags", "frag_keyframe+empty_moov"];
        [
            pairs,
            copy("-fragments.mp4", &fragments),
            unstated(&copy(".mkv", &[])),
        ]
    };
    for (first, second, expected) in [(Top, Bottom, "tt"), (Bottom, Top, "bb")] {
        let coded = Coded::of(&[first, second].repeat(3));
        let [mp4, fragments, mkv, ts] = coded.files(&fixtures, expected);
        for path in [fragments, mkv, ts] {
            same_entry(&path, expected);
        }
        for path in pairs(expected, &mp4) {
            same_entry(&path, "unknown");
        }
        same_entry(&mp4, "unknown");
    }
    // The second field of a sample lies past the part of it that is read.
    let wide = Coded {
        width: 180,
        ..Coded::of(&[Top, Bottom].repeat(2))
    };
    let [mp4, ..] = wide.files(&fixtures, "wide");
    for path in pairs("wide", &mp4) {
        same_entry(&path, "unknown");
    }
    let mixed = Coded {
        deltas: Some([0, -1]),
        ..Coded::of(&[Top, Bottom, Frame, Frame])
    };
    let [mp4, fragments, mkv, ts] = mixed.files(&fixtures, "mixed");
    same_entry(&mp4, "unknown");
    for path in [fragments, mkv, ts] {
        same_entry(&path, "tt");
    }
}

#[test]
fn an_edit_list_picks_the_picture_that_gives_the_field_order() {
    let fixtures = Fixtures::new("edits");
    let mut joined = Vec::new();
    for params in ["fake-interlaced=1", "tff=1", "bff=1"] {
        let params = format!("{params}:keyint=5:bframes=0");
        joined.extend(std::fs::read(encode(&fixtures, "part.h264", &params, &[])).unwrap());
    }
    fixtures.write("joined.h264", &joined);
    let options = ["-r", "25", "-i", "joined.h264", "-c", "copy"];
    let timescale = ["-video_track_timescale", "12800"];
    let path = fixtures.make("joined.mp4", &[&options[..], &timescale].concat());
    let mut bytes = std::fs::read(path).unwrap();
    let elst = bytes.windows(4).position(|w| w == b"elst").unwrap();
    // Ten pictures a part, 512 ticks each, a key frame every five.
    for (start, expected) in [
        (1024, "progressive"),
        (5119, "progressive"),
        (5120, "tt"),
        (6656, "tt"),
        (10240, "bb"),
        (60000, "bb"),
    ] {
        bytes[elst + 16..elst + 20].copy_from_slice(&i32::to_be_bytes(start));
        same_entry(
            &fixtures.write(&format!("from{start}.mp4"), &bytes),
            expected,
        );
    }
}

#[test]
fn an_edit_list_is_read_from_a_key_frame_decoded_and_shown_by_its_start() {
    let fixtures = Fixtures::new("late-key");
    let mut joined = Vec::new();
    for params in ["fake-interlaced=1", "tff=1", "bff=1"] {
        let params = format!("{params}:keyint=10:bframes=0");
        joined.extend(std::fs::read(encode(&fixtures, "part.h264", &params, &[])).unwrap());
    }
    fixtures.write("joined.h264", &joined);
    let options = ["-r", "25", "-i", "joined.h264", "-c", "copy"];
    let timescale = ["-video_track_timescale", "12800"];
    let path = fixtures.make("joined.mp4", &[&options[..], &timescale].concat());
    let file = std::fs::read(path).unwrap();
    // Ten pictures a part, 512 ticks each. The second key frame is shown
    // four pictures late, or the third four pictures early.
    let offsets = |version: u8, key: usize, by: i32| {
        let mut values = Vec::new();
        for picture in 0..30 {
            let moved = if picture == key { by * 512 } else { 0 };
            values.extend([1, u32::from_ne_bytes(i32::to_ne_bytes(moved))]);
        }
        table(*b"ctts", version, 2, &values)
    };
    for (name, composition, start, expected) in [
        ("shown-late", offsets(1, 10, 4), 10, "progressive"),
        ("shown-late", offsets(1, 10, 4), 13, "progressive"),
        ("shown-late", offsets(1, 10, 4), 14, "tt"),
        ("decoded-late", offsets(1, 20, -4), 16, "tt"),
        ("decoded-late", offsets(1, 20, -4), 19, "tt"),
        ("decoded-late", offsets(1, 20, -4), 20, "bb"),
        ("unsigned", offsets(0, 20, -4), 19, "tt"),
        ("unsigned", offsets(0, 20, -4), 20, "bb"),
    ] {
        for lead in [&[][..], &[(200, -1, UNIT)]] {
            let edits = [lead, &[(200, start * 512, UNIT)]].concat();
            let bytes = edited(&file, &edits, std::slice::from_ref(&composition));
            let path = fixtures.write(&format!("{name}-{start}-{}.mp4", lead.len()), &bytes);
            same_entry(&path, expected);
        }
    }
    let empty = edited(&file, &[(200, -1, UNIT)], &[]);
    same_entry(&fixtures.write("empty.mp4", &empty), "unknown");
}

#[test]
fn an_edit_list_does_not_reach_into_fragments_for_the_field_order() {
    let fixtures = Fixtures::new("hybrid");
    let mut joined = Vec::new();
    for params in ["fake-interlaced=1", "tff=1"] {
        let params = format!("{params}:keyint=10:bframes=0");
        joined.extend(std::fs::read(encode(&fixtures, "part.h264", &params, &[])).unwrap());
    }
    fixtures.write("joined.h264", &joined);
    let options = ["-r", "25", "-i", "joined.h264", "-c", "copy"];
    let fragments = ["-movflags", "frag_keyframe+default_base_moof"];
    let path = fixtures.make("hybrid.mp4", &[&options[..], &fragments].concat());
    let file = std::fs::read(path).unwrap();
    let timescale = file.windows(4).position(|w| w == b"mdhd").unwrap() + 16;
    let timescale = i32::from_be_bytes(file[timescale..timescale + 4].try_into().unwrap());
    // The movie box holds the first ten pictures.
    let bytes = edited(&file, &[(200, timescale / 25 * 14, UNIT)], &[]);
    same_entry(&fixtures.write("from14.mp4", &bytes), "progressive");
}

#[test]
fn a_first_slice_past_the_read_limit_gives_no_field_order() {
    let fixtures = Fixtures::new("limit");
    for (user_data, expected) in [(60_000, "tt"), (66_000, "unknown")] {
        let coded = Coded {
            deltas: Some([0, 1]),
            user_data,
            ..Coded::of(&[Frame; 4])
        };
        let [mp4, ..] = coded.files(&fixtures, &format!("after{user_data}"));
        assert_eq!(order(reference(&mp4, &ORDER), &mp4), "tt");
        assert_eq!(order(native(&mp4, &ORDER), &mp4), expected);
    }
}

#[test]
fn cover_pictures_list_the_fields_the_pinned_ffmpeg_lists() {
    let fixtures = Fixtures::new("covers");
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=25",
        "-frames:v",
        "1",
    ];
    let sound = ["-f", "lavfi", "-i", "sine=d=0.4"];
    for (image, media_type) in [("cover.png", "image/png"), ("cover.jpg", "image/jpeg")] {
        fixtures.make(image, &picture);
        let mut boxed = sound.to_vec();
        boxed.extend(["-i", image, "-map", "0", "-map", "1", "-c:a", "aac"]);
        boxed.extend(["-c:v", "copy", "-disposition:v", "attached_pic"]);
        let tag = format!("mimetype={media_type}");
        let mut attached = sound.to_vec();
        attached.extend(["-c:a", "aac", "-attach", image, "-metadata:s:t", &tag]);
        for path in [
            fixtures.make(&format!("{image}.m4a"), &boxed),
            fixtures.make(&format!("{image}.mkv"), &attached),
        ] {
            let streams = same_streams(&path);
            assert_eq!(streams["streams"][1]["codec_type"], "video", "{path:?}");
        }
    }
}
