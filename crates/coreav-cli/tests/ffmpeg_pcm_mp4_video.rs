//! 16-bit PCM in MP4 (`-c:a pcm_s16le`) beside an encoded video, with the
//! samples, times, durations, edits and sample entry the pinned FFmpeg writes.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

mod encoded_mp4;

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, movie_timing, native, observed, probe};

const PCM: [&str; 2] = ["-c:a", "pcm_s16le"];
const SINE: &str = "sine=frequency=440:sample_rate=48000:duration=2";

/// `file` with ten frames a second of video and `audio`, a lavfi source,
/// encoded as `options` say.
fn source(fixture: &Fixture, file: &str, audio: &str, options: &[&str]) {
    let video = "testsrc2=size=64x48:rate=10:duration=2";
    let inputs = ["-f", "lavfi", "-i", video, "-f", "lavfi", "-i", audio];
    let codec = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-strict", "-2"];
    ffmpeg(
        &[&inputs[..], &codec, options, &[file]].concat(),
        &fixture.0,
    );
}

/// The box of `kind` in `file`, header included; its type appears once.
fn only_box(file: &Path, kind: &[u8; 4]) -> Vec<u8> {
    let bytes = std::fs::read(file).unwrap();
    let mut found = bytes.windows(4).enumerate().filter(|(_, w)| w == kind);
    let at = found.next().unwrap().0;
    assert!(found.next().is_none());
    let size = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap()) as usize;
    bytes[at - 4..at - 4 + size].to_vec()
}

/// The presented audio of `file` as 16-bit samples.
fn samples(dir: &Path, file: &str) -> Vec<u8> {
    ffmpeg(&["-i", file, "-map", "0:a", "-f", "s16le", "out.pcm"], dir);
    std::fs::read(dir.join("out.pcm")).unwrap()
}

/// The raw 16-bit PCM CoreAV writes from `file`.
fn raw(dir: &Path, file: &str) -> Vec<u8> {
    let options = ["-map", "0:a", "-f", "s16le"];
    let result = native(dir, &[], file, &options, "raw.pcm");
    assert!(result.status.success(), "{file}: {result:?}");
    std::fs::read(dir.join("raw.pcm")).unwrap()
}

fn streams(dir: &Path, file: &str) -> String {
    let entries = "stream=index,codec_name,codec_tag_string,sample_rate,channels,channel_layout,\
                   start_pts,duration_ts,nb_frames,bit_rate";
    probe(dir, &["-show_entries", entries, "-of", "json", file])
}

#[test]
fn pcm_beside_encoded_video_matches_the_pinned_ffmpeg() {
    let fixture = Fixture::new("pcm-video-match");
    let dir = &fixture.0;
    let sine = |rate: u32, samples: u32| {
        format!("sine=frequency=440:sample_rate={rate},atrim=end_sample={samples}")
    };
    let noise = "anoisesrc=duration=1.5:color=pink:sample_rate=44100:amplitude=0.3:seed=1";
    let flac = ["-c:a", "flac"];
    for (file, audio, options) in [
        ("mono.mp4", sine(48_000, 96_000), &[][..]),
        (
            "stereo.mp4",
            noise.to_owned(),
            &["-ac", "2", "-sample_fmt", "s16"],
        ),
        (
            "deep.mp4",
            noise.to_owned(),
            &["-sample_fmt", "s32", "-bits_per_raw_sample", "24"],
        ),
        ("low.mp4", sine(24_000, 30_001), &[]),
        ("telephone.mp4", sine(8_000, 12_345), &[]),
        ("longer.mp4", sine(48_000, 144_001), &[]),
        ("short.mp4", sine(48_000, 100), &[]),
    ] {
        source(&fixture, file, &audio, &[&flac, options].concat());
    }
    ffmpeg(
        &[
            "-i", "mono.mp4", "-c:v", "copy", "-c:a", "aac", "-aac_pns", "0", "aac.mp4",
        ],
        dir,
    );
    ffmpeg(
        &["-ss", "0.5", "-i", "aac.mp4", "-c", "copy", "cut.mp4"],
        dir,
    );
    source(
        &fixture,
        "mp3.mp4",
        SINE,
        &["-c:a", "libmp3lame", "-ac", "2"],
    );
    let repeated: &[&str] = &["-ac", "1", "-ar", "48000"];
    for (index, (file, options)) in [
        ("mono.mp4", &[][..]),
        ("mono.mp4", repeated),
        ("mono.mp4", &["-b:a", "128k"]),
        ("mono.mp4", &["-movflags", "+faststart"]),
        ("mono.mp4", &["-map", "0:v", "-map", "0:a"]),
        ("stereo.mp4", &[]),
        ("stereo.mp4", &["-ac", "2", "-ar", "44100"]),
        ("deep.mp4", &[]),
        ("low.mp4", &[]),
        ("telephone.mp4", &[]),
        ("longer.mp4", &[]),
        ("short.mp4", &[]),
        ("aac.mp4", repeated),
        ("cut.mp4", repeated),
        ("mp3.mp4", &[]),
    ]
    .into_iter()
    .enumerate()
    {
        let (mine, theirs) = (format!("native-{index}.mp4"), format!("oracle-{index}.mp4"));
        let options = [&PCM, options].concat();
        let result = native(dir, &[], file, &options, &mine);
        assert!(result.status.success(), "{file} {options:?}: {result:?}");
        ffmpeg(
            &[&["-i", file], &options[..], &[theirs.as_str()]].concat(),
            dir,
        );
        // FFmpeg reads 1,024 PCM samples of a chunk at once, so what it
        // lists as packets follows how a writer fills the chunks: with the
        // source's decoded frames in its own files, 1,024 samples in all of
        // these but the last.
        if !matches!(file, "low.mp4" | "telephone.mp4" | "cut.mp4" | "mp3.mp4") {
            assert_eq!(
                observed(dir, &mine),
                observed(dir, &theirs),
                "{file} {options:?}"
            );
        }
        let (a, b) = (dir.join(&mine), dir.join(&theirs));
        assert_eq!(streams(dir, &mine), streams(dir, &theirs), "{file}");
        assert_eq!(movie_timing(&a), movie_timing(&b), "{file}");
        assert_eq!(only_box(&a, b"ipcm"), only_box(&b, b"ipcm"), "{file}");
        let decoded = samples(dir, &mine);
        // CoreAV's AAC and MP3 decodes are not bit-exact with FFmpeg's:
        // the samples are the ones its raw PCM output holds.
        let expected = if matches!(file, "aac.mp4" | "cut.mp4" | "mp3.mp4") {
            raw(dir, file)
        } else {
            samples(dir, &theirs)
        };
        assert!(decoded == expected, "{file} {options:?}: other samples");
    }
}

/// FFmpeg also writes the decoded samples after the end of an Opus source's
/// edit. The edit list states the presentation (ISO/IEC 14496-12 8.6.6), so
/// CoreAV ends with it.
#[test]
fn an_opus_source_ends_where_its_edit_does() {
    let fixture = Fixture::new("pcm-video-opus");
    let dir = &fixture.0;
    source(&fixture, "source.mp4", SINE, &["-c:a", "libopus"]);
    let result = native(dir, &[], "source.mp4", &PCM, "native.mp4");
    assert!(result.status.success(), "{result:?}");
    ffmpeg(
        &[&["-i", "source.mp4"], &PCM[..], &["oracle.mp4"]].concat(),
        dir,
    );
    let presented = |file: &str| {
        let entries = ["-show_entries", "stream=duration_ts", "-of", "csv=p=0"];
        let audio = ["-select_streams", "a:0", file];
        let duration = probe(dir, &[&entries[..], &audio].concat());
        duration.trim().to_owned()
    };
    assert_eq!(presented("native.mp4"), "96000");
    assert_eq!(presented("oracle.mp4"), "96648");
    assert!(samples(dir, "native.mp4") == raw(dir, "source.mp4"));
}

#[test]
fn unmatched_pcm_beside_video_refuses_without_touching_the_destination() {
    let fixture = Fixture::new("pcm-video-refuse");
    let dir = &fixture.0;
    let flac = ["-c:a", "flac"];
    source(&fixture, "source.mp4", SINE, &flac);
    for (file, options) in [
        ("high.mp4", ["-ar", "96000"]),
        ("surround.mp4", ["-ac", "6"]),
        ("wide.mp4", ["-sample_fmt", "s32"]),
    ] {
        source(&fixture, file, SINE, &[&flac[..], &options].concat());
    }
    ffmpeg(
        &[
            "-i",
            "source.mp4",
            "-itsoffset",
            "0.25",
            "-i",
            "source.mp4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "-strict",
            "-2",
            "delayed.mp4",
        ],
        dir,
    );
    let twice = ["-map", "0:v", "-map", "0:a", "-map", "0:a"];
    let cases: &[(&str, &str, &[&str])] = &[
        ("high.mp4", "kept.mp4", &[]),
        ("surround.mp4", "kept.mp4", &[]),
        ("wide.mp4", "kept.mp4", &[]),
        ("delayed.mp4", "kept.mp4", &[]),
        ("source.mp4", "kept.mkv", &[]),
        ("source.mp4", "kept.mp4", &twice),
        ("source.mp4", "kept.mp4", &["-c:v", "copy"]),
        ("source.mp4", "kept.mp4", &["-c:a", "pcm_f32le"]),
        ("source.mp4", "kept.mp4", &["-t", "1"]),
        ("source.mp4", "kept.mp4", &["-frames:v", "3"]),
        ("source.mp4", "kept.mp4", &["-ss", "0.5"]),
        ("source.mp4", "kept.mp4", &["-ar", "44100"]),
        ("source.mp4", "kept.mp4", &["-ac", "2"]),
    ];
    for (file, kept, options) in cases {
        let output = dir.join(kept);
        std::fs::write(&output, b"kept").unwrap();
        let options = [&PCM, *options].concat();
        let result = native(dir, &[], file, &options, kept);
        assert_eq!(
            result.status.code(),
            Some(4),
            "{file} {kept} {options:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"kept",
            "{file} {options:?}"
        );
    }
    let mut left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "delayed.mp4",
            "high.mp4",
            "kept.mkv",
            "kept.mp4",
            "source.mp4",
            "surround.mp4",
            "wide.mp4"
        ]
    );
}
