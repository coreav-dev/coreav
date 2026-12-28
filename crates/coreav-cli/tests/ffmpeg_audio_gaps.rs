//! Encoded audio plays when the source's packets do: gaps and overlaps
//! between them are where the pinned FFmpeg has them, and in Ogg silence and
//! cuts. MP3 files join the packets, as FFmpeg does.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    feature = "libopus",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn success(result: Output) -> Vec<u8> {
    assert!(result.status.success(), "{result:?}");
    result.stdout
}

fn policy() -> impl Iterator<Item = &'static str> {
    include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace()
}

fn ffmpeg(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(policy())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    )
}

fn coreav(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(
        Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(args)
            .current_dir(dir)
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .env_remove("COREAV_STRICT_SAFE")
            .output()
            .unwrap(),
    )
}

/// The start of every audio packet, in seconds.
fn starts(dir: &Path, file: &str) -> Vec<f64> {
    let args = ["-v", "error", "-select_streams", "a", "-show_entries"];
    let listed = success(
        Command::new(test_oracle::require().ffprobe())
            .args(args)
            .args(["packet=pts_time", "-of", "csv=p=0", file])
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    let listed = String::from_utf8(listed).unwrap();
    let times = listed
        .lines()
        .map(|line| line.trim_end_matches(',').parse().unwrap());
    times.collect()
}

/// The samples `ffmpeg` and `coreav decode-audio` decode.
fn decoded(dir: &Path, file: &str) -> [usize; 2] {
    let theirs = ffmpeg(dir, &["-i", file, "-map", "0:a", "-f", "s16le", "-"]);
    let args = ["decode-audio", "--force", file, "mine.wav"];
    coreav(dir, &args);
    let mine = ffmpeg(dir, &["-i", "mine.wav", "-f", "s16le", "-"]);
    [theirs, mine].map(|samples| samples.len() / 2)
}

/// Three seconds of a 25 fps picture and AAC at 48 kHz, and copies of them
/// whose audio packets from the 51st on are elsewhere:
/// `<shape>.mp4` in ticks of 1/48,000 s and `<shape>.mkv` in milliseconds.
fn fixture(name: &str) -> Fixture {
    let name = format!("coreav-audio-gaps-{name}-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let video = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=3"];
    let audio = ["-f", "lavfi", "-i", "sine=r=48000:d=3"];
    let codecs = ["-c:v", "libx264", "-bf", "0", "-c:a", "aac", "base.mp4"];
    ffmpeg(&dir, &[&video[..], &audio, &codecs].concat());
    for (shape, filter) in [
        ("plain", "setts=ts=PTS"),
        ("gap", "setts=ts=if(gte(N\\,50)\\,PTS+0.5/TB\\,PTS)"),
        ("overlap", "setts=ts=if(gte(N\\,50)\\,PTS-0.1/TB\\,PTS)"),
        ("tail", "setts=ts=if(gte(N\\,138)\\,PTS-0.1/TB\\,PTS)"),
        ("jitter", "setts=ts=PTS+0.003*mod(N\\,2)/TB"),
        ("missing", "noise=drop=eq(n\\,50)"),
        ("broken", "setts=ts=if(gte(N\\,20)\\,PTS-2/TB\\,PTS)"),
    ] {
        for container in ["mp4", "mkv"] {
            let copy = ["-i", "base.mp4", "-map", "0", "-c", "copy", "-bsf:a"];
            let output = format!("{shape}.{container}");
            let clean = ["-map_metadata", "-1", "-bitexact", &output];
            ffmpeg(&dir, &[&copy[..], &[filter], &clean].concat());
        }
    }
    // Each file starts with a packet of AAC priming, which overlaps the end of
    // the one before it.
    let list = "file base.mp4\n".repeat(3);
    std::fs::write(dir.join("list.txt"), list).unwrap();
    for output in ["joined.mp4", "joined.mkv"] {
        let input = ["-f", "concat", "-i", "list.txt", "-map", "0"];
        let clean = ["-c", "copy", "-map_metadata", "-1", "-bitexact", output];
        ffmpeg(&dir, &[&input[..], &clean].concat());
    }
    Fixture(dir)
}

/// The outputs whose packets have times of their own.
const TIMED: [(&str, &[&str]); 6] = [
    ("m4a", &["-vn", "-c:a", "aac"]),
    ("mp4", &["-c:v", "copy", "-c:a", "aac"]),
    ("mp4", &["-c:v", "libx264", "-c:a", "aac"]),
    ("mkv", &["-c:v", "libx264", "-c:a", "libopus"]),
    ("webm", &["-vn", "-c:a", "libopus"]),
    ("mkv", &["-vn", "-c:a", "libopus"]),
];

#[test]
fn encoded_packets_start_when_ffmpegs_do() {
    let fixture = fixture("timed");
    let dir = &fixture.0;
    for shape in [
        "plain", "gap", "overlap", "tail", "jitter", "missing", "joined",
    ] {
        for source in ["mp4", "mkv"] {
            for (output, options) in TIMED {
                let input = format!("{shape}.{source}");
                // The video of the joined files starts late.
                let encoded = options.contains(&"libx264");
                if source == "mkv" && options.contains(&"copy") || shape == "joined" && encoded {
                    continue;
                }
                let case = format!("{input} to {output} {options:?}");
                let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
                let args = [&["-i", &input][..], options].concat();
                coreav(dir, &[&["ffmpeg", "-y"], &args[..], &[&mine]].concat());
                ffmpeg(dir, &[&args[..], &[&theirs]].concat());
                let (ours, wanted) = (starts(dir, &mine), starts(dir, &theirs));
                assert!(ours.len().abs_diff(wanted.len()) <= 1, "{case}");
                // A packet that spans an edge takes its time from the first
                // sample it plays here, and in FFmpeg from one a little later.
                // With jitter that makes 3 ms, and rounding can add one.
                let near = if shape == "jitter" { 0.0045 } else { 0.0015 };
                // The packets of an overlap at the end start with the one on its
                // edge, so only those before it are at the same time.
                let last = ours.len().min(wanted.len()) - 1;
                let last = if shape == "tail" { 135 } else { last };
                for index in [45, 65, last] {
                    let (ours, wanted) = (ours[index], wanted[index]);
                    assert!((ours - wanted).abs() < near, "{case}: {ours} {wanted}");
                }
                let off = ours.iter().zip(&wanted);
                let off = off.filter(|(a, b)| (*a - *b).abs() > near).count();
                let most = match shape {
                    "overlap" | "tail" => 6,
                    "joined" => 4,
                    _ => 1,
                };
                assert!(off <= most, "{case}: {ours:?}\n{wanted:?}");
                // Both programs decode as much of it as of FFmpeg's file, also
                // where many packets start together.
                let (ours, wanted) = (decoded(dir, &mine), decoded(dir, &theirs));
                for (ours, wanted) in ours.iter().zip(wanted) {
                    assert!(ours.abs_diff(wanted) <= 1024, "{case}: {ours} {wanted}");
                }
            }
        }
    }
}

/// Every sample stays where the times go back, also behind the priming and in
/// MP3 packets past the time that their number of samples makes.
#[test]
fn packets_whose_times_go_back_keep_their_samples() {
    let fixture = fixture("back");
    let dir = &fixture.0;
    let mp3 = ["-i", "base.mp4", "-map", "0:a", "-c:a", "libmp3lame"];
    ffmpeg(dir, &[&mp3[..], &["mp3.mkv"]].concat());
    let back = "setts=ts=if(gte(N\\,50)\\,PTS-0.5/TB\\,PTS)";
    for (source, filter, output) in [
        ("base.mp4", "setts=ts=0", "zero.mkv"),
        ("mp3.mkv", back, "back.mp4"),
    ] {
        let copy = ["-i", source, "-map", "0:a", "-c", "copy", "-bsf:a", filter];
        let clean = ["-map_metadata", "-1", "-bitexact", output];
        ffmpeg(dir, &[&copy[..], &clean].concat());
    }
    for (input, output) in [
        ("zero.mkv", "webm"),
        ("zero.mkv", "ogg"),
        ("back.mp4", "webm"),
        ("back.mp4", "m4a"),
    ] {
        let codec = if output == "m4a" { "aac" } else { "libopus" };
        let args = ["ffmpeg", "-y", "-i", input, "-c:a", codec];
        let output = format!("mine.{output}");
        coreav(dir, &[&args[..], &[&output]].concat());
        let samples = ffmpeg(dir, &["-i", &output, "-f", "s16le", "-"]).len() / 2;
        // Three seconds, and what the MP3 encoder adds.
        let added = samples.checked_sub(3 * 48_000);
        assert!(added.is_some_and(|n| n <= 2304), "{input}: {samples}");
    }
    // With the overlaps cut, nothing would be left after two seconds, where
    // this file's edit starts.
    let args = ["-i", "base.mp4", "-map", "0:a", "-c", "copy", "-bsf:a"];
    let clean = [
        "setts=ts=N",
        "-map_metadata",
        "-1",
        "-bitexact",
        "stuck.mp4",
    ];
    ffmpeg(dir, &[&args[..], &clean].concat());
    let mut file = std::fs::read(dir.join("stuck.mp4")).unwrap();
    let edit = file.windows(4).position(|name| name == b"elst").unwrap() + 12;
    file[edit..edit + 4].copy_from_slice(&1000_u32.to_be_bytes());
    file[edit + 4..edit + 8].copy_from_slice(&96_000_u32.to_be_bytes());
    std::fs::write(dir.join("stuck.mp4"), file).unwrap();
    let args = ["ffmpeg", "-y", "-i", "stuck.mp4", "-c:a", "libopus"];
    coreav(dir, &[&args[..], &["mine.ogg"]].concat());
    let samples = ffmpeg(dir, &["-i", "mine.ogg", "-f", "s16le", "-"]).len() / 2;
    assert!((48_000..51_000).contains(&samples), "{samples}");
}

/// Overlapping packets hold more samples than their edit list is long. All of
/// them are decoded, to the last.
#[test]
fn a_decode_of_overlapping_packets_keeps_the_last_samples() {
    let fixture = fixture("read");
    let dir = &fixture.0;
    for (source, played) in [
        ("overlap.mkv", 144_000),
        ("tail.mkv", 144_000),
        // Three times three seconds, and the priming at both joints.
        ("joined.mkv", 3 * 144_000 + 2 * 1024),
    ] {
        for (output, codec) in [("m4a", "aac"), ("mp4", "aac"), ("mp4", "libmp3lame")] {
            let output = format!("mine.{output}");
            let args = ["ffmpeg", "-y", "-i", source, "-vn", "-c:a", codec];
            coreav(dir, &[&args[..], &[&output]].concat());
            for file in [source, &output] {
                let args = ["decode-audio", "--force", file, "mine.wav"];
                coreav(dir, &args);
                let samples = ffmpeg(dir, &["-i", "mine.wav", "-f", "s16le", "-"]);
                let more = (samples.len() / 2).checked_sub(played);
                let case = format!("{source} {codec} {file}: {} {played}", samples.len() / 2);
                assert!(more.is_some_and(|n| n <= 1152), "{case}");
                let end = samples.len() - 2 * 2048;
                assert!(samples[end..].iter().any(|b| *b > 8 && *b < 248), "{case}");
            }
        }
    }
}

/// The positions of an Ogg page only grow by the samples of its packets
/// (RFC 7845 section 4.1), so the time itself is kept, not the packets.
#[test]
fn ogg_has_silence_in_gaps_and_cuts_overlaps() {
    let fixture = fixture("ogg");
    let dir = &fixture.0;
    let encoded = |input: &str| {
        let args = ["ffmpeg", "-y", "-i", input, "-vn", "-c:a", "libopus"];
        coreav(dir, &[&args[..], &["out.ogg"]].concat());
        let samples = ffmpeg(dir, &["-i", "out.ogg", "-f", "s16le", "-"]);
        let starts = starts(dir, "out.ogg");
        assert!(starts.windows(2).all(|w| w[0] < w[1]), "{input}");
        let samples = samples.chunks_exact(2);
        let samples = samples.map(|s| i16::from_le_bytes([s[0], s[1]]));
        samples.collect::<Vec<_>>()
    };
    for source in ["mp4", "mkv"] {
        let plain = encoded(&format!("plain.{source}"));
        let shape = |shape: &str| encoded(&format!("{shape}.{source}"));
        let near = |samples: &[i16], seconds: f64| {
            let wanted = plain.len() as f64 + seconds * 48_000.0;
            let off = samples.len() as f64 - wanted;
            assert!(off.abs() <= 960.0, "{source}: {off}");
        };
        let gap = shape("gap");
        near(&gap, 0.5);
        let silent = |range: std::ops::Range<usize>| gap[range].iter().all(|s| s.abs() < 200);
        assert!(silent(51_600..73_000), "{source}");
        assert!(
            !silent(46_000..50_000) && !silent(75_000..79_000),
            "{source}"
        );
        near(&shape("overlap"), -0.1);
        near(&shape("missing"), 0.0);
        // Only the priming is left out, so the audio stays with the video.
        // Joined MP4 files start with it too.
        let priming = if source == "mp4" {
            1024.0 / 48_000.0
        } else {
            0.0
        };
        near(&shape("joined"), 6.0 + priming);
        // Neither the priming nor times rounded to a millisecond, nor packets
        // three of them off, are gaps.
        assert_eq!(shape("jitter").len(), plain.len(), "{source}");
        // Where the times would cut most of the audio, it is joined. The edit
        // list of such an MP4 file ends early.
        if source == "mkv" {
            near(&shape("broken"), 0.0);
        }
    }
}

/// FFmpeg's `-use_wallclock_as_timestamps` gives the packets of one read from
/// the network the same time, and the next read makes up for it.
#[test]
fn ogg_joins_packets_that_arrive_in_bursts() {
    let fixture = fixture("bursts");
    let dir = &fixture.0;
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=6", "-c:a"];
    ffmpeg(dir, &[&sound[..], &["aac", "aac.mp4"]].concat());
    let mp3 = ["libmp3lame", "-b:a", "128k", "mp3.mkv"];
    ffmpeg(dir, &[&sound[..], &mp3].concat());
    // A frame of 384 bytes has the time at which its last piece of 1,400 comes.
    let pieces = "ceil((N+1)*384/1400)*1400/16000/TB";
    // A live HLS stream starts with three segments of a second at once.
    let live = "max(0\\,floor(N/47)-2)*1.045/TB";
    for (source, times, output) in [
        ("aac.mp4", "floor(N/8)*8*1024", "8.mkv"),
        ("aac.mp4", "floor(N/3)*3*1024", "3.mkv"),
        ("aac.mp4", "floor(N/2)*2*1024", "2.mkv"),
        ("aac.mp4", "floor(N/60)*60*1024", "60.mkv"),
        ("aac.mp4", "floor(N/80)*80*1024", "80.mkv"),
        ("aac.mp4", "floor(N/90)*90*1024", "90.mkv"),
        ("aac.mp4", live, "live.mkv"),
        ("mp3.mkv", pieces, "pieces.mkv"),
        ("mp3.mkv", pieces, "pieces.mp4"),
    ] {
        let filter = format!("setts=ts={times}");
        let copy = ["-i", source, "-c", "copy", "-bsf:a", &filter];
        let clean = ["-map_metadata", "-1", "-bitexact", output];
        ffmpeg(dir, &[&copy[..], &clean].concat());
        let encode = ["ffmpeg", "-y", "-i", output, "-c:a", "libopus", "out.ogg"];
        coreav(dir, &encode);
        let samples = ffmpeg(dir, &["-i", "out.ogg", "-f", "s16le", "-"]);
        let samples: Vec<_> = samples
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
            .collect();
        // Six seconds, and what the MP3 encoder adds.
        let added = samples.len().checked_sub(6 * 48_000);
        assert!(
            added.is_some_and(|n| n <= 2304),
            "{output}: {}",
            samples.len()
        );
        let heard = &samples[2400..6 * 48_000 - 480];
        let silent = heard.chunks(480).filter(|c| c.iter().all(|s| *s < 200));
        assert_eq!(silent.count(), 0, "{output}");
    }
}

/// Where FFmpeg joins files at a time between two key frames, the packets from
/// the key frame on have the time of the join, as those of a burst do. A later
/// gap that makes up for them is all that tells the two apart.
#[test]
fn ogg_cuts_what_a_join_repeats() {
    let fixture = fixture("repeats");
    let dir = &fixture.0;
    let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=20"];
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=20"];
    let codecs = ["-c:v", "libx264", "-g", "250", "-c:a", "aac", "whole.mp4"];
    ffmpeg(dir, &[&picture[..], &sound, &codecs].concat());
    ffmpeg(dir, &["-i", "whole.mp4", "-c", "copy", "whole.mkv"]);
    for kind in ["mp4", "mkv"] {
        let whole = format!("file whole.{kind}\n");
        // From 12.5 seconds, 2.5 after the key frame.
        let cut = format!("{whole}outpoint 6\n{whole}inpoint 12.5\n");
        let paired = format!("{cut}outpoint 16\nduration 6.1\n{whole}outpoint 6\n");
        // The gap in `paired` is as long as the overlap, and all is joined.
        for (list, seconds) in [(cut, 13.5), (paired, 18.1)] {
            std::fs::write(dir.join("list.txt"), list).unwrap();
            let joined = format!("joined.{kind}");
            let join = ["-f", "concat", "-i", "list.txt", "-c", "copy"];
            let clean = ["-map_metadata", "-1", "-bitexact", &joined];
            ffmpeg(dir, &[&join[..], &clean].concat());
            let encode = ["ffmpeg", "-y", "-i", &joined, "-vn", "-c:a", "libopus"];
            coreav(dir, &[&encode[..], &["out.ogg"]].concat());
            let samples = ffmpeg(dir, &["-i", "out.ogg", "-f", "s16le", "-"]);
            let length = (samples.len() / 2) as f64 / 48_000.0;
            assert!((length - seconds).abs() < 0.06, "{joined}: {length}");
            let chunks: Vec<_> = samples.chunks(960).collect();
            let quiet = chunks[5..chunks.len() - 5].iter().filter(|chunk| {
                let mut samples = chunk.chunks_exact(2);
                samples.all(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() < 200)
            });
            assert_eq!(quiet.count(), 0, "{joined}");
        }
    }
}

/// The packets between an overlap and a gap keep their pace, so they are not a
/// burst: both are corrected.
#[test]
fn ogg_corrects_an_overlap_that_a_gap_makes_up_for() {
    let fixture = fixture("apart");
    let dir = &fixture.0;
    let sound = ["-f", "lavfi", "-i", "sine=r=48000:d=16", "-c:a"];
    ffmpeg(dir, &[&sound[..], &["aac", "aac.mp4"]].concat());
    for last in [200, 600] {
        // 0.3 seconds.
        let filter = format!("setts=ts=N*1024-if(between(N\\,50\\,{last})\\,14400\\,0)");
        let copy = ["-i", "aac.mp4", "-c", "copy", "-bsf:a", &filter];
        let clean = ["-map_metadata", "-1", "-bitexact", "apart.mkv"];
        ffmpeg(dir, &[&copy[..], &clean].concat());
        let encode = ["ffmpeg", "-y", "-i", "apart.mkv", "-c:a", "libopus"];
        coreav(dir, &[&encode[..], &["out.ogg"]].concat());
        let samples = ffmpeg(dir, &["-i", "out.ogg", "-f", "s16le", "-"]);
        assert!((samples.len() / 2).abs_diff(16 * 48_000) <= 2048, "{last}");
        let samples: Vec<_> = samples
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
            .collect();
        let chunks = samples[2400..15 * 48_000].chunks(480).enumerate();
        let silent = chunks.filter(|(_, c)| c.iter().all(|s| *s < 200));
        let silent: Vec<_> = silent.map(|(n, _)| 2400 + n * 480).collect();
        assert!((26..=30).contains(&silent.len()), "{last}: {silent:?}");
        // It ends where the packet after the gap starts.
        let end = (last + 1) * 1024;
        let near = |at: &usize| (end - 14_400 - 2048..end + 1024).contains(at);
        assert!(silent.iter().all(near), "{last}: {silent:?}");
    }
}

#[test]
fn mp3_files_join_the_packets() {
    let fixture = fixture("joined");
    let dir = &fixture.0;
    let encoded = |input: &str| {
        let args = ["ffmpeg", "-y", "-i", input, "-vn", "-c:a", "libmp3lame"];
        coreav(dir, &[&args[..], &["out.mp3"]].concat());
        std::fs::read(dir.join("out.mp3")).unwrap()
    };
    for source in ["mkv", "mp4"] {
        let plain = encoded(&format!("plain.{source}"));
        for shape in ["gap", "overlap", "jitter"] {
            let input = format!("{shape}.{source}");
            assert!(encoded(&input) == plain, "{input}");
        }
    }
}
