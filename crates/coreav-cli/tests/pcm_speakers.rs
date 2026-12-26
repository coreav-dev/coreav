//! The speakers that PCM in MOV and MP4 states: `coreav ffprobe` names those
//! that the pinned FFmpeg names.
#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn fixture(name: &str) -> Fixture {
    let name = format!("pcm-speakers-{}-{name}", std::process::id());
    Fixture(Path::new(env!("CARGO_TARGET_TMPDIR")).join(name))
}

fn names(program: &OsStr, args: &[&str], file: &Path) -> Vec<String> {
    let entries = ["-show_entries", "stream=channels,channel_layout"];
    let out = Command::new(program)
        .args(args)
        .args(["-v", "error", "-of", "csv=p=0"])
        .args(entries)
        .arg(file)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines().map(str::to_owned).collect()
}

/// What the pinned `ffprobe` names in each track, which `coreav ffprobe` must
/// name too.
fn same(file: &Path) -> Vec<String> {
    let expected = names(test_oracle::require().ffprobe().as_ref(), &[], file);
    let found = names(env!("CARGO_BIN_EXE_coreav").as_ref(), &["ffprobe"], file);
    assert_eq!(found, expected, "{file:?}");
    expected
}

fn sized(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + body.len()).unwrap();
    [&size.to_be_bytes(), &kind[..], body].concat()
}

/// A box of version 0 whose fields are `words` of 32 bits, and then `rest`.
fn full(kind: &[u8; 4], words: &[u32], rest: &[u8]) -> Vec<u8> {
    let words = words.iter().flat_map(|word| word.to_be_bytes());
    let body: Vec<u8> = [0; 4].into_iter().chain(words).collect();
    sized(kind, &[&body, rest].concat())
}

/// A sound sample entry of 16-bit samples.
struct Entry {
    kind: [u8; 4],
    channels: u8,
    boxes: Vec<u8>,
}

const MATRIX: [u32; 9] = [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30];

/// A track of one sample.
fn track(id: u32, entry: &Entry) -> Vec<u8> {
    let head = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &[0; 8]].concat();
    let sound = [0, entry.channels, 0, 16, 0, 0, 0, 0, 0xBB, 0x80, 0, 0];
    let entry_box = sized(&entry.kind, &[&head, &sound[..], &entry.boxes].concat());
    let url = full(b"url ", &[], &[]);
    let mut url = url;
    url[11] = 1;
    let table = [
        full(b"stsd", &[1], &entry_box),
        full(b"stts", &[1, 1, 1], &[]),
        full(b"stsc", &[1, 1, 1, 1], &[]),
        full(b"stsz", &[u32::from(entry.channels) * 2, 1], &[]),
        full(b"stco", &[1, 40], &[]),
    ];
    let media = [
        full(b"smhd", &[0], &[]),
        sized(b"dinf", &full(b"dref", &[1], &url)),
        sized(b"stbl", &table.concat()),
    ];
    let handler = [&[0; 4][..], b"soun", &[0; 13]].concat();
    let mdia = [
        full(b"mdhd", &[0, 0, 48_000, 1, 0x55C4_0000], &[]),
        full(b"hdlr", &[], &handler),
        sized(b"minf", &media.concat()),
    ];
    let words = [&[0, 0, id, 0, 1, 0, 0, 0, 0][..], &MATRIX, &[0, 0]].concat();
    let mut header = full(b"tkhd", &words, &[]);
    header[11] = 7;
    sized(b"trak", &[header, sized(b"mdia", &mdia.concat())].concat())
}

fn movie(name: &str, brand: &[u8; 4], entries: &[Entry]) -> Fixture {
    let next = u32::try_from(entries.len() + 1).unwrap();
    let words = [
        &[0, 0, 48_000, 1, 1 << 16, 1 << 24, 0, 0][..],
        &MATRIX,
        &[0, 0, 0, 0, 0, 0, next],
    ];
    let mut moov = full(b"mvhd", &words.concat(), &[]);
    for (id, entry) in (1..).zip(entries) {
        moov.extend(track(id, entry));
    }
    let file = [
        sized(b"ftyp", &[&brand[..], &[0; 4], brand].concat()),
        sized(b"mdat", &[0; 400]),
        sized(b"moov", &moov),
    ];
    let fixture = fixture(name);
    std::fs::write(&fixture.0, file.concat()).unwrap();
    fixture
}

/// The named layouts of files that `ffmpeg` writes.
#[test]
fn pcm_that_ffmpeg_writes_keeps_the_oracles_layout() {
    for (kind, codec) in [("mov", "pcm_s16le"), ("mp4", "pcm_s24le")] {
        for layout in [
            "mono",
            "stereo",
            "2.1",
            "3.0",
            "3.0(back)",
            "4.0",
            "quad",
            "quad(side)",
            "3.1",
            "5.0",
            "5.0(side)",
            "4.1",
            "5.1",
            "5.1(side)",
            "6.0",
            "hexagonal",
            "6.1",
            "6.1(back)",
            "7.0",
            "7.1",
            "7.1(wide)",
            "7.1(wide-side)",
            "5.1.2",
            "octagonal",
            "7.1.4",
            "7.1.2",
            "7.2.3",
            "9.1.4",
            "9.1.6",
            "hexadecagonal",
            "22.2",
        ] {
            let file = fixture(&format!("written.{kind}"));
            let source = format!("anullsrc=r=48000:cl={layout},atrim=end_sample=64");
            let done = Command::new(test_oracle::require().ffmpeg())
                .args([
                    "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", &source,
                ])
                .args(["-c:a", codec])
                .arg(&file.0)
                .output()
                .unwrap();
            assert!(done.status.success(), "{layout} in {kind}: {done:?}");
            same(&file.0);
        }
    }
}

/// A `chan` box, with a description for each label.
fn chan(tag: u32, bitmap: u32, labels: &[u32]) -> Vec<u8> {
    let count = u32::try_from(labels.len()).unwrap();
    let labels = labels.iter().flat_map(|label| [*label, 0, 0, 0, 0]);
    let words: Vec<u32> = [tag, bitmap, count].into_iter().chain(labels).collect();
    full(b"chan", &words, &[])
}

fn sowt(channels: u8, boxes: Vec<u8>) -> Entry {
    let kind = *b"sowt";
    Entry {
        kind,
        channels,
        boxes,
    }
}

#[test]
fn every_core_audio_tag_names_the_oracles_speakers() {
    let mut named = 0;
    for channels in 1..=24 {
        let tagged = |tag: u32| sowt(channels, chan(tag << 16 | u32::from(channels), 0, &[]));
        let entries: Vec<Entry> = (98..183).chain([190, 191, 220]).map(tagged).collect();
        let file = movie(&format!("tags-{channels}.mov"), b"qt  ", &entries);
        let names = same(&file.0);
        named += names
            .iter()
            .filter(|name| !name.ends_with("unknown"))
            .count();
    }
    assert!(named > 75, "{named}");
}

/// Core Audio defines more tags and labels than the pinned FFmpeg knows
/// (docs/known-divergences-ffprobe9.md).
#[test]
fn later_core_audio_tags_and_labels_name_apples_speakers() {
    let tags = [
        (183, 8, "8 channels (FC+FL+FR+SL+SR+BL+BR+LFE)"),
        (184, 8, "8 channels (FC+FL+FR+SL+SR+LFE+TFL+TFR)"),
        (185, 4, "quad"),
        (186, 5, "5.0"),
        (187, 6, "5.1"),
        (188, 7, "6.1"),
        (189, 8, "7.1"),
        (
            192,
            12,
            "12 channels (FL+FR+FC+LFE+SL+SR+BL+BR+TFL+TFR+TBL+TBR)",
        ),
        (
            193,
            16,
            "16 channels (FL+FR+FC+LFE+SL+SR+BL+BR+WL+WR+TFL+TFR+TSL+TSR+TBL+TBR)",
        ),
        (194, 8, "8 channels (FL+FR+FC+LFE+SL+SR+TSL+TSR)"),
        (195, 10, "5.1.4"),
        (196, 10, "10 channels (FL+FR+FC+LFE+SL+SR+BL+BR+TSL+TSR)"),
        (197, 4, "4 channels (FL+FR+BC+FC)"),
        (198, 6, "6 channels (FL+FR+SL+SR+BC+FC)"),
        (199, 7, "7 channels (FL+FR+SL+SR+BC+FC+LFE)"),
        (200, 7, "7 channels (FL+FC+FR+SL+BC+SR+LFE)"),
        (201, 8, "8 channels (FL+FR+SL+SR+BL+BR+FC+LFE)"),
        (
            202,
            12,
            "12 channels (FL+FR+BL+BR+SL+SR+FC+LFE+TFL+TFR+TBL+TBR)",
        ),
        (
            203,
            14,
            "14 channels (FL+FR+BL+BR+SL+SR+FC+LFE+TFL+TFR+TSL+TSR+TBL+TBR)",
        ),
        (205, 8, "5.1.2"),
        (
            210,
            12,
            "12 channels (FL+FR+FC+LFE+BL+BR+SSL+SSR+TFL+TFR+TBL+TBR)",
        ),
        (212, 5, "5 channels (FL+FC+FR+BL+BR)"),
        (213, 6, "6 channels (FL+FC+FR+BL+BR+LFE)"),
        (214, 7, "7 channels (FL+FC+FR+SL+SR+BC+LFE)"),
        (215, 8, "8 channels (FL+FC+FR+SL+SR+BL+BR+LFE)"),
        (216, 5, "5 channels (FL+FR+BL+BR+FC)"),
        (217, 6, "6 channels (FL+FR+BL+BR+FC+LFE)"),
        (218, 7, "7 channels (FL+FR+SL+SR+FC+BC+LFE)"),
        (219, 8, "8 channels (FL+FR+BL+BR+SL+SR+FC+LFE)"),
    ];
    // Channels that no speaker name stands for.
    let unnamed = [
        (204, 24),
        (206, 12),
        (207, 10),
        (208, 12),
        (209, 14),
        (211, 14),
    ];
    let labels = [
        (49, "TSL"),
        (51, "TSR"),
        (52, "TBL"),
        (53, "TBC"),
        (54, "TBR"),
        (55, "SSL"),
        (56, "SSR"),
        (57, "BFL"),
        (58, "BFR"),
        (59, "BFC"),
    ];
    let tagged =
        |tag: u32, channels: u8| sowt(channels, chan(tag << 16 | u32::from(channels), 0, &[]));
    let (mut entries, mut native, mut oracle) = (Vec::new(), Vec::new(), Vec::new());
    for (tag, channels, name) in tags {
        entries.push(tagged(tag, channels));
        native.push(format!("{channels},{name}"));
        oracle.push(format!("{channels},unknown"));
    }
    for (tag, channels) in unnamed {
        entries.push(tagged(tag, channels));
        native.push(format!("{channels},unknown"));
        oracle.push(format!("{channels},unknown"));
    }
    for (label, name) in labels {
        entries.push(sowt(2, chan(0, 0, &[label, 2])));
        native.push(format!("2,2 channels ({name}+FR)"));
        oracle.push("2,2 channels (UNK+FR)".to_owned());
    }
    let file = movie("later.mov", b"qt  ", &entries);
    let coreav = env!("CARGO_BIN_EXE_coreav").as_ref();
    assert_eq!(names(coreav, &["ffprobe"], &file.0), native);
    let reference = test_oracle::require().ffprobe();
    assert_eq!(names(reference.as_ref(), &[], &file.0), oracle);
}

#[test]
fn labels_and_bitmaps_name_the_oracles_speakers() {
    let labels = (0..49).chain([50, 60, 61, 62, 63]).chain(200..212).chain([
        301,
        305,
        400,
        0x1_0000,
        0x1_0003,
        u32::MAX,
    ]);
    let mut entries: Vec<Entry> = labels
        .map(|label| sowt(2, chan(0, 0, &[label, 2])))
        .collect();
    entries.extend((1..32).map(|bit| sowt(2, chan(1 << 16, 1 | 1 << bit, &[]))));
    let quad = [101 << 16 | 2, 0, 0];
    let mut cut = chan(0, 0, &[1, 2]);
    cut.truncate(cut.len() - 8);
    let size = u32::try_from(cut.len()).unwrap();
    cut[..4].copy_from_slice(&size.to_be_bytes());
    let (downmix, side) = (chan(103 << 16 | 2, 0, &[]), chan(0, 0, &[5, 6]));
    // Two descriptions stored and another number stated.
    let miscounted = |stated: u8| {
        let mut chan = chan(0, 0, &[1, 2]);
        chan[23] = stated;
        sowt(2, chan)
    };
    // One description stated and none stored, after a box that is whole.
    let missing = |tag: u32, bitmap: u32| {
        let mut chan = chan(tag, bitmap, &[]);
        chan[23] = 1;
        sowt(2, [side.clone(), chan].concat())
    };
    let wave = |inner: &[u8]| sized(b"wave", &[&sized(b"frma", b"sowt")[..], inner].concat());
    entries.extend([
        sowt(6, chan(1 << 16, 3, &[])),
        sowt(2, chan(1 << 16, 0x3F, &[])),
        sowt(2, chan(1 << 16, 0, &[])),
        sowt(6, chan(0, 0, &[1, 2])),
        sowt(2, chan(0, 0, &[3, 1, 2])),
        sowt(6, chan(0, 0, &[3, 1, 2, 5, 6, 4])),
        sowt(6, chan(0, 0, &[1, 2, 3, 4, 5, 6])),
        sowt(2, chan(0, 0, &[1, 1])),
        sowt(6, chan(121 << 16 | 5, 0, &[])),
        sowt(2, cut),
        miscounted(1),
        miscounted(3),
        missing(1 << 16, 1 | 1 << 4),
        missing(103 << 16 | 2, 0),
        sowt(2, full(b"chan", &quad[..2], &[])),
        sowt(2, Vec::new()),
        sowt(2, wave(&downmix)),
        sowt(2, [side.clone(), downmix.clone()].concat()),
        sowt(2, [downmix.clone(), side.clone()].concat()),
        sowt(2, [downmix.clone(), chan(121 << 16 | 6, 0, &[])].concat()),
        sowt(2, [wave(&side), downmix.clone()].concat()),
        sowt(2, [downmix.clone(), wave(&side)].concat()),
        sowt(2, [wave(&downmix), side.clone(), wave(&[])].concat()),
        sowt(2, [wave(&downmix), wave(&side)].concat()),
        sowt(2, [wave(&side), wave(&downmix)].concat()),
        sowt(2, wave(&[side.clone(), downmix.clone()].concat())),
        sowt(2, wave(&[downmix.clone(), side.clone()].concat())),
    ]);
    for kind in [
        b"twos", b"in24", b"in32", b"fl32", b"fl64", b"raw ", b"ulaw", b"alaw", b"ima4", b"lpcm",
    ] {
        for boxes in [Vec::new(), downmix.clone()] {
            entries.push(Entry {
                kind: *kind,
                channels: 2,
                boxes,
            });
        }
    }
    same(&movie("labels.mov", b"qt  ", &entries).0);
}

/// Reading the first box again for each of the others would take minutes here.
#[test]
fn many_wave_boxes_are_each_read_once() {
    let full = sized(b"wave", &sized(b"free", &[]).repeat(60_000));
    let last = sized(b"wave", &chan(103 << 16 | 2, 0, &[]));
    let boxes = [full, sized(b"wave", &[]).repeat(60_000), last].concat();
    let file = movie("waves.mov", b"qt  ", &[sowt(2, boxes)]);
    assert_eq!(same(&file.0), ["2,downmix"]);
}

/// An `ipcm` entry whose `chnl` box holds `body`.
fn ipcm(channels: u8, body: &[u8]) -> Entry {
    let config = full(b"pcmC", &[], &[1, 16]);
    let boxes = [config, sized(b"chnl", body)].concat();
    Entry {
        kind: *b"ipcm",
        channels,
        boxes,
    }
}

/// Version 0, or version 1 with the count of base channels.
fn defined(base: Option<u8>, configuration: u8, omitted: u64) -> Vec<u8> {
    let omitted = omitted.to_be_bytes();
    match base {
        None => [&[0, 0, 0, 0, 1, configuration], &omitted[..]].concat(),
        Some(base) => [&[1, 0, 0, 0, 0x11, base, configuration, 1], &omitted[..]].concat(),
    }
}

fn explicit(base: Option<u8>, positions: &[u8]) -> Vec<u8> {
    let count = u8::try_from(positions.len()).unwrap();
    match base {
        None => [&[0, 0, 0, 0, 1, 0], positions].concat(),
        Some(base) => [&[1, 0, 0, 0, 0x11, base, 0, count], positions].concat(),
    }
}

#[test]
fn channel_configurations_and_positions_name_the_oracles_speakers() {
    let mut entries = Vec::new();
    for channels in [1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 24] {
        entries.extend((1..24).map(|kind| ipcm(channels, &defined(None, kind, 0))));
    }
    entries.extend((0..126).map(|position| ipcm(2, &explicit(None, &[position, 1]))));
    entries.push(ipcm(2, &explicit(None, &[126, 0, 30, 0, 1])));
    entries.push(ipcm(6, &explicit(None, &[2, 0, 1, 4, 5, 3])));
    entries.push(ipcm(2, &explicit(None, &[0, 0])));
    for omitted in [0, 1, 2, 8, 0x20, 0x40, 0x60, 0x41, 1 << 63 | 1] {
        for base in [None, Some(6)] {
            entries.extend([5, 6].map(|channels| ipcm(channels, &defined(base, 6, omitted))));
        }
    }
    for base in [0, 1, 2, 3, 4, 255] {
        entries.push(ipcm(3, &explicit(Some(base), &[2, 0, 1])));
        entries.push(ipcm(3, &defined(Some(base), 3, 0)));
    }
    let raw: [(u8, &[u8]); 15] = [
        (6, &[1, 0, 0, 0, 0x10, 6, 6, 0]),
        (6, &[1, 0, 0, 0, 0x10, 6, 6, 2]),
        (6, &[1, 0, 0, 0, 0x10, 6, 6, 0x10]),
        (3, &[1, 0, 0, 0, 0x11, 3, 0, 4, 0, 1, 2, 3]),
        (2, &[0, 0, 0, 0, 2, 2]),
        (2, &[0, 0, 0, 0, 2, 0, 2, 3]),
        (2, &[0, 0, 0, 0, 3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        (2, &[0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
        (2, &[1, 0, 0, 0, 0x21, 2, 2, 0]),
        (2, &[1, 0, 0, 0, 0x31, 2, 2, 0]),
        (2, &[2, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
        (2, &[0, 0, 0, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0]),
        (2, &[0, 0, 0, 0, 1, 2]),
        (2, &[0, 0, 0, 0]),
        (2, &[]),
    ];
    entries.extend(raw.iter().map(|(channels, body)| ipcm(*channels, body)));
    let stereo = sized(b"chnl", &defined(None, 2, 0));
    let mut both = ipcm(2, &explicit(None, &[3, 2]));
    both.boxes.extend(stereo);
    entries.push(both);
    for (k, chunk) in entries.chunks(200).enumerate() {
        same(&movie(&format!("positions-{k}.mp4"), b"isom", chunk).0);
    }
}
