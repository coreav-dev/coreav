//! MP3 in MP4 (`-c:a libmp3lame`), alone and beside an encoded video, with
//! the packets, times, durations and edits the pinned FFmpeg writes.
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

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, native, observed, probe};

const VIDEO: &str = "testsrc2=size=64x48:rate=10:duration=2";

/// `file` with ten frames a second of video and `audio`, a lavfi source,
/// as FLAC with `options`.
fn lossless(fixture: &Fixture, file: &str, audio: &str, options: &[&str]) {
    let inputs = ["-f", "lavfi", "-i", VIDEO, "-f", "lavfi", "-i", audio];
    let video = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    let codec = ["-c:a", "flac", "-strict", "-2"];
    ffmpeg(
        &[&inputs[..], &video, &codec, options, &[file]].concat(),
        &fixture.0,
    );
}

fn compared(dir: &Path, index: usize, source: &str, options: &[&str]) -> [String; 2] {
    let (mine, theirs) = (format!("native-{index}.mp4"), format!("oracle-{index}.mp4"));
    let result = native(dir, &[], source, options, &mine);
    assert!(result.status.success(), "{source} {options:?}: {result:?}");
    ffmpeg(
        &[&["-i", source], options, &[theirs.as_str()]].concat(),
        dir,
    );
    [mine, theirs]
}

/// Every audio packet's times, size, sync flag and content hash, in order.
fn audio_packets(dir: &Path, output: &str) -> String {
    probe(
        dir,
        &[
            "-select_streams",
            "a:0",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=pts,dts,duration,size,flags,data_hash",
            "-of",
            "csv=p=0",
            output,
        ],
    )
}

#[test]
fn mp3_in_mp4_matches_the_pinned_ffmpeg() {
    let fixture = Fixture::new("mp3-mp4-match");
    let dir = &fixture.0;
    let sine = |rate: u32, samples: u32| {
        format!("sine=frequency=440:sample_rate={rate},atrim=end_sample={samples}")
    };
    let noise = "anoisesrc=duration=1.5:color=pink:sample_rate=44100:amplitude=0.3:seed=1";
    for (file, audio, options) in [
        ("mono.mp4", sine(48_000, 96_000), &[][..]),
        ("stereo.mp4", noise.to_owned(), &["-ac", "2"]),
        ("longer.mp4", sine(32_000, 80_000), &[]),
        ("low.mp4", sine(24_000, 30_001), &[]),
        ("lower.mp4", sine(22_050, 40_000), &[]),
        ("lowest.mp4", sine(16_000, 20_000), &[]),
        ("whole.mp4", sine(48_000, 11_520), &[]),
        ("tail.mp4", sine(48_000, 11_568), &[]),
        ("tick.mp4", sine(48_000, 12_671), &[]),
        ("short.mp4", sine(48_000, 100), &[]),
    ] {
        lossless(&fixture, file, &audio, options);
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
    let mp3 = ["-c:a", "libmp3lame"];
    let cases: &[(&str, &[&str])] = &[
        ("mono.mp4", &[]),
        ("mono.mp4", &["-b:a", "128k"]),
        ("mono.mp4", &["-ac", "1", "-ar", "48000", "-b:a", "128k"]),
        ("mono.mp4", &["-movflags", "+faststart"]),
        ("mono.mp4", &["-strict", "-2"]),
        ("mono.mp4", &["-map", "0:a:0"]),
        ("stereo.mp4", &[]),
        ("stereo.mp4", &["-b:a", "320k"]),
        ("stereo.mp4", &["-q:a", "2"]),
        ("stereo.mp4", &["-q:a", "9"]),
        ("stereo.mp4", &["-q:a", "2", "-b:a", "400k"]),
        ("stereo.mp4", &["-q", "2"]),
        ("stereo.mp4", &["-q", "2", "-q:a", "5"]),
        ("stereo.mp4", &["-q:a", "5", "-q", "2", "-q:v", "7"]),
        ("longer.mp4", &[]),
        ("low.mp4", &[]),
        ("lower.mp4", &[]),
        ("lowest.mp4", &[]),
        ("whole.mp4", &[]),
        ("tail.mp4", &[]),
        ("tick.mp4", &[]),
        ("short.mp4", &[]),
        ("aac.mp4", &["-b:a", "128k"]),
        ("cut.mp4", &["-b:a", "128k"]),
    ];
    let mut index = 0;
    for (source, options) in cases {
        for video in [&[][..], &["-vn"]] {
            let options = [&mp3, *options, video].concat();
            let [mine, theirs] = compared(dir, index, source, &options);
            index += 1;
            assert_eq!(
                observed(dir, &mine),
                observed(dir, &theirs),
                "{source} {options:?}"
            );
            // CoreAV's AAC decode is not bit-exact with FFmpeg's, so the
            // encoder's input is the same only from a lossless source.
            if !matches!(*source, "aac.mp4" | "cut.mp4") {
                assert_eq!(
                    audio_packets(dir, &mine),
                    audio_packets(dir, &theirs),
                    "{source} {options:?}"
                );
            }
        }
    }
}

/// The object type and rates of an `esds` with the 13-byte decoder
/// configuration of MPEG audio, whose descriptor lengths take four bytes.
fn decoder_configuration(path: &Path) -> [u32; 4] {
    let bytes = std::fs::read(path).unwrap();
    let at = bytes.windows(4).position(|w| w == b"esds").unwrap() + 21;
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let kind = u32::from(bytes[at]);
    [kind, word(at + 1) & 0xFF_FFFF, word(at + 5), word(at + 9)]
}

/// The rates of the `esds` (ISO/IEC 14496-1 7.2.6.6.2): the buffer, the
/// busiest second and the constant rate, 0 for a variable one. FFmpeg
/// writes no buffer and the measured average twice.
#[test]
fn the_esds_states_the_buffer_and_the_bit_rates() {
    let fixture = Fixture::new("mp3-mp4-rates");
    let noise = "anoisesrc=duration=3:sample_rate=48000:amplitude=0.3:seed=1";
    lossless(&fixture, "source.mp4", noise, &["-ac", "2"]);
    let dir = &fixture.0;
    let mp3 = ["-vn", "-c:a", "libmp3lame"];
    let constant = [&mp3[..], &["-b:a", "128k"]].concat();
    let [mine, theirs] = compared(dir, 0, "source.mp4", &constant);
    assert_eq!(
        decoder_configuration(&dir.join(mine)),
        [0x6B, 384, 42 * 384 * 8, 128_000]
    );
    let [_, buffer, maximum, average] = decoder_configuration(&dir.join(theirs));
    assert_eq!((buffer, maximum), (0, average));
    let variable = [&mp3[..], &["-q:a", "2"]].concat();
    let [mine, _] = compared(dir, 1, "source.mp4", &variable);
    let sizes: Vec<u32> = audio_packets(dir, &mine)
        .lines()
        .map(|line| line.split(',').nth(3).unwrap().parse().unwrap())
        .collect();
    let busiest = sizes.windows(42).map(|w| w.iter().sum::<u32>() * 8).max();
    let [_, buffer, maximum, average] = decoder_configuration(&dir.join(&mine));
    assert_eq!((Some(maximum), average), (busiest, 0));
    assert!(buffer >= *sizes.iter().max().unwrap());
}

/// N samples of N mod 1,152 from 1 to 47: FFmpeg times the last packet less
/// than a frame after the one before it. Up to 23 its edit presents some of
/// the encoder's padding. From 24 on that packet starts inside the edit, so
/// its file lists one more packet and decodes to N mod 1,152 more samples. An
/// MP3 frame decodes to 1,152 samples, so the time between two samples is
/// 1,152 (ISO/IEC 14496-12 8.6.1.2), and the edit presents the N samples
/// encoded.
#[test]
fn boundary_lengths_keep_whole_frames_and_the_presented_samples() {
    let fixture = Fixture::new("mp3-mp4-boundary");
    let dir = &fixture.0;
    for (index, (past, presented)) in [(1, 46), (23, 24), (24, 24), (47, 47)]
        .into_iter()
        .enumerate()
    {
        let samples = 11_520 + past;
        let audio = format!("sine=sample_rate=48000,atrim=end_sample={samples}");
        lossless(&fixture, "source.mp4", &audio, &[]);
        let [mine, theirs] = compared(dir, index, "source.mp4", &["-vn", "-c:a", "libmp3lame"]);
        let edit = |file: &str| {
            observed(dir, file)
                .1
                .into_iter()
                .find(|line| line.starts_with("edit"))
                .unwrap()
        };
        let expected = |samples: u32| {
            let (mut a, mut b) = (samples, 48_000);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            format!("edit {}/{} from 221/9600", samples / a, 48_000 / a)
        };
        assert_eq!(edit(&mine), expected(samples));
        assert_eq!(edit(&theirs), expected(11_520 + presented));
        let packets = |file: &str| -> Vec<(i64, String)> {
            audio_packets(dir, file)
                .lines()
                .map(|line| {
                    let fields: Vec<&str> = line.split(',').collect();
                    let [pts, dts, duration, size, _, hash, ..] = fields.as_slice() else {
                        panic!("{line}");
                    };
                    assert_eq!((pts, *duration), (dts, "1152"));
                    (pts.parse().unwrap(), format!("{size} {hash}"))
                })
                .collect()
        };
        // The edit ends in the 11th frame, so FFmpeg's reader leaves the
        // 12th out of CoreAV's file, where it starts a whole frame later.
        assert!(observed(dir, &mine).0.contains(r#""nb_frames": "12""#));
        ffmpeg(&["-i", &mine, "-f", "s16le", "mine.pcm"], dir);
        ffmpeg(&["-i", &theirs, "-f", "s16le", "theirs.pcm"], dir);
        let decoded = |file: &str| std::fs::metadata(dir.join(file)).unwrap().len() / 2;
        let inside = past > 23;
        let padding = if inside { past } else { presented - past };
        assert_eq!(decoded("mine.pcm"), u64::from(samples));
        assert_eq!(decoded("theirs.pcm"), u64::from(samples + padding));
        let (mine, theirs) = (packets(&mine), packets(&theirs));
        assert_eq!(theirs.len(), if inside { 12 } else { 11 });
        let times: Vec<i64> = mine.iter().map(|packet| packet.0).collect();
        assert_eq!(
            times,
            (0..11).map(|n| n * 1152 - 1105).collect::<Vec<i64>>()
        );
        let contents = |packets: &[(i64, String)]| -> Vec<String> {
            packets.iter().take(11).map(|p| p.1.clone()).collect()
        };
        assert_eq!(contents(&mine), contents(&theirs));
    }
}

/// A seek and a limit can end the audio at such a length too: 47 samples past
/// whole frames, where FFmpeg's file lists one more packet and decodes to 47
/// more samples, and 48, where the files are alike. Of fewer than 47 samples
/// in all, FFmpeg's edit presents 47.
#[test]
fn limits_at_boundary_lengths_decode_to_the_presented_samples() {
    let fixture = Fixture::new("mp3-mp4-limit-boundary");
    let dir = &fixture.0;
    let tone = "sine=frequency=440:sample_rate=44100:duration=2";
    lossless(&fixture, "source.mp4", tone, &[]);
    let options = ["-c:a", "libmp3lame", "-q", "2"];
    // The stored frames, the edit's samples, the listed packets and the
    // decoded samples, of CoreAV's file and of FFmpeg's.
    for (limit, expected) in [
        (
            "0.680249",
            [(28, 29_999, 27, 29_999), (28, 29_999, 28, 30_046)],
        ),
        ("0.680272", [(28, 30_000, 28, 30_000); 2]),
        ("0.000726", [(2, 32, 1, 32), (2, 47, 1, 47)]),
    ] {
        let input = ["-ss", "0.24", "-t", limit];
        let result = native(dir, &input, "source.mp4", &options, "mine.mp4");
        assert!(result.status.success(), "{limit}: {result:?}");
        let source = ["-i", "source.mp4"];
        ffmpeg(
            &[&input[..], &source, &options, &["theirs.mp4"]].concat(),
            dir,
        );
        let audio = |file: &str| {
            let stated = |entry: &str| -> u64 {
                let select = ["-select_streams", "a", "-show_entries", entry];
                probe(dir, &[&select[..], &["-of", "csv=p=0", file]].concat())
                    .trim()
                    .parse()
                    .unwrap()
            };
            let decode = ["-i", file, "-map", "0:a", "-f", "s16le", "audio.pcm"];
            ffmpeg(&decode, dir);
            let decoded = std::fs::metadata(dir.join("audio.pcm")).unwrap().len() / 2;
            let packets = audio_packets(dir, file).lines().count();
            let frames = stated("stream=nb_frames");
            (frames, stated("stream=duration_ts"), packets, decoded)
        };
        assert_eq!(["mine.mp4", "theirs.mp4"].map(audio), expected, "{limit}");
        if expected[0] == expected[1] {
            assert_eq!(observed(dir, "mine.mp4"), observed(dir, "theirs.mp4"));
        }
    }
}

/// `file`, whose last box is `moov`, with one more empty edit before those of
/// its second track, and its media edit moved to 1 second (48,000 ticks), past
/// the packets a probe of the start reads.
fn two_empty_edits(mut file: Vec<u8>) -> Vec<u8> {
    let find = |kind: &[u8; 4], from: usize| {
        let at = file[from..].windows(4).position(|w| w == kind).unwrap();
        from + at - 4
    };
    let moov = find(b"moov", 0);
    let track = find(b"trak", find(b"trak", moov) + 8);
    let edts = find(b"edts", track);
    let elst = edts + 8;
    let word = |file: &[u8], at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    assert_eq!(word(&file, elst + 8), 0, "a version 0 edit list");
    assert_eq!(word(&file, elst + 12), 2, "an empty edit and a media edit");
    for (at, value) in [moov, track, edts, elst]
        .map(|at| (at, word(&file, at) + 12))
        .into_iter()
        .chain([(elst + 12, 3), (elst + 16 + 12 + 4, 48_000)])
    {
        file[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
    let empty = [1, u32::MAX, 0x0001_0000].map(u32::to_be_bytes).concat();
    file.splice(elst + 16..elst + 16, empty);
    file
}

/// `-q` changes FFmpeg's AAC, and has no audio to apply to with `-an`.
#[test]
fn quality_without_mp3_audio_refuses() {
    let fixture = Fixture::new("mp3-mp4-quality");
    let dir = &fixture.0;
    let sine = "sine=frequency=440:sample_rate=48000:duration=2";
    lossless(&fixture, "source.mp4", sine, &[]);
    // The last two name libmp3lame, which then encodes nothing.
    let cases: [&[&str]; 5] = [
        &["-c:a", "aac"],
        &["-an"],
        &[],
        &["-c:a", "libmp3lame", "-c:a", "aac"],
        &["-c:a", "libmp3lame", "-an"],
    ];
    for options in cases {
        let result = native(dir, &[], "source.mp4", options, "taken.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        let options = [options, &["-q", "2"]].concat();
        let result = native(dir, &[], "source.mp4", &options, "refused.mp4");
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(!dir.join("refused.mp4").exists());
    }
}

/// MP3 that starts late has FFmpeg's packets. Only CoreAV's file leaves the
/// encoder's delay out of the sound, so the first has side data there. Where the sound comes after two
/// empty edits and starts inside a packet, FFmpeg plays it from that packet's
/// start, 19 ms early; CoreAV plays it where the edit list has it (ISO/IEC
/// 14496-12 8.6.6).
#[test]
fn late_mp3_starts_where_the_edit_list_has_it() {
    let fixture = Fixture::new("mp3-mp4-late");
    let dir = &fixture.0;
    let sine = "sine=frequency=440:sample_rate=48000:duration=2";
    lossless(&fixture, "source.mp4", sine, &[]);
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
    let delayed = std::fs::read(dir.join("delayed.mp4")).unwrap();
    std::fs::write(dir.join("late.mp4"), two_empty_edits(delayed)).unwrap();
    let start = |file: &str| {
        let shown = ["-select_streams", "a", "-show_entries", "stream=start_time"];
        probe(dir, &[&shown[..], &["-of", "csv=p=0", file]].concat())
    };
    let mp3 = ["-c:a", "libmp3lame"];
    let [mine, theirs] = compared(dir, 0, "delayed.mp4", &mp3);
    let packets = |file: &str| -> Vec<String> {
        let lines = audio_packets(dir, file);
        let whole = lines.lines().map(|line| line.trim_end_matches(','));
        whole.map(str::to_owned).collect()
    };
    assert_eq!(packets(&mine), packets(&theirs));
    assert_eq!(start(&mine).trim(), "0.250000");
    let [mine, _] = compared(dir, 1, "late.mp4", &mp3);
    assert_eq!(start(&mine).trim(), "0.250000");
    ffmpeg(&["-i", "delayed.mp4", "-c", "copy", "delayed.mkv"], dir);
    let [mine, theirs] = compared(dir, 2, "delayed.mkv", &mp3);
    assert_eq!(packets(&mine), packets(&theirs));
    assert_eq!(start(&mine).trim(), "0.250000");
}

#[test]
fn unmatched_mp3_encodes_refuse_without_touching_the_destination() {
    let fixture = Fixture::new("mp3-mp4-refuse");
    let dir = &fixture.0;
    let sine = "sine=frequency=440:sample_rate=48000:duration=2";
    lossless(&fixture, "source.mp4", sine, &[]);
    lossless(&fixture, "high.mp4", sine, &["-ar", "96000"]);
    lossless(&fixture, "telephone.mp4", sine, &["-ar", "8000"]);
    lossless(&fixture, "surround.mp4", sine, &["-ac", "6"]);
    let cases: &[(&str, &str, &[&str])] = &[
        ("high.mp4", "kept.mp4", &[]),
        ("high.mp4", "kept.mp4", &["-vn"]),
        ("telephone.mp4", "kept.mp4", &[]),
        ("telephone.mp4", "kept.mp4", &["-vn"]),
        ("surround.mp4", "kept.mp4", &[]),
        ("surround.mp4", "kept.mp4", &["-vn"]),
        ("source.mp4", "kept.mkv", &[]),
        ("source.mp4", "kept.m4a", &["-vn"]),
        ("source.mp4", "kept.mp4", &["-c:v", "copy"]),
        ("source.mp4", "kept.mp4", &["-t", "1", "-vn"]),
        ("source.mp4", "kept.mp4", &["-frames:v", "3"]),
        ("source.mp4", "kept.mp4", &["-ss", "0.5", "-vn"]),
        ("source.mp4", "kept.mp4", &["-ar", "44100"]),
        ("source.mp4", "kept.mp4", &["-ac", "2"]),
        ("source.mp4", "kept.mp4", &["-b:a", "400k"]),
        ("source.mp4", "kept.mp4", &["-b:a", "400k", "-vn"]),
        ("source.mp4", "kept.mp4", &["-q:a", "10"]),
        ("source.mp4", "kept.mp4", &["-q:a", "10", "-vn"]),
        ("source.mp4", "kept.mp4", &["-q", "10"]),
        ("source.mp4", "kept.mp4", &["-q", "10", "-vn"]),
    ];
    for (source, file, options) in cases {
        let output = dir.join(file);
        std::fs::write(&output, b"kept").unwrap();
        let options = [&["-c:a", "libmp3lame"], *options].concat();
        let result = native(dir, &[], source, &options, file);
        assert_eq!(
            result.status.code(),
            Some(4),
            "{source} {file} {options:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"kept",
            "{source} {file} {options:?}"
        );
    }
}
