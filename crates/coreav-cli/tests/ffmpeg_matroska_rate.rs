//! An H.264 encode of a Matroska file, or of an MP4 or MOV file whose frames are
//! not evenly spaced, gives every frame the time the pinned FFmpeg gives it, at
//! the rate FFmpeg works out for the file.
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

#[allow(dead_code)]
mod encoded_mp4;

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, native, probe};

/// The length of an AAC frame at 48 kHz, in seconds.
const AUDIO_FRAME: f64 = 1024.0 / 48_000.0;

/// `frames` frames at `rate` beside a tone, as `file`. `before` are options
/// of the tone's input, and `coded` those of the output.
fn source(dir: &Path, file: &str, rate: &str, frames: u32, before: &[&str], coded: &[&str]) {
    let video = format!("testsrc2=size=64x48:rate={rate}");
    let (num, den) = rate.split_once('/').unwrap_or((rate, "1"));
    let (num, den): (f64, f64) = (num.parse().unwrap(), den.parse().unwrap());
    let seconds = f64::from(frames) * den / num;
    let tone = format!("sine=frequency=440:sample_rate=48000:duration={seconds}");
    let frames = frames.to_string();
    let inputs = [&["-f", "lavfi", "-i", &video], before].concat();
    let tone = ["-f", "lavfi", "-i", &tone];
    let codecs = ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"];
    let ends = ["-aac_pns", "0", "-frames:v", &frames];
    ffmpeg(
        &[&inputs, &tone[..], &codecs, &ends, coded, &[file]].concat(),
        dir,
    );
}

/// What `ffprobe` prints of an output's video and of its length, the decoded
/// pictures, and the times of its audio packets.
fn observed(dir: &Path, output: &str) -> (String, String, Vec<f64>) {
    let stream = "stream=r_frame_rate,avg_frame_rate,start_time,duration,nb_frames";
    let shown = format!("format=start_time:{stream}:packet=pts_time,dts_time,duration_time,flags");
    let video = ["-select_streams", "v", "-show_entries", &shown];
    let video = probe(dir, &[&video[..], &["-of", "csv", output]].concat());
    let decoded = ["-select_streams", "v", "-show_entries", "frame=pts_time"];
    let decoded = probe(dir, &[&decoded[..], &["-of", "csv", output]].concat());
    let audio = ["-select_streams", "a", "-show_entries", "packet=pts_time"];
    let audio = probe(dir, &[&audio[..], &["-of", "csv=p=0", output]].concat());
    let times = audio
        .lines()
        .filter_map(|l| l.trim_matches(',').parse().ok());
    (video, decoded, times.collect())
}

/// The length that `ffprobe` prints of a file.
fn length(dir: &Path, file: &str) -> f64 {
    let shown = ["-show_entries", "format=duration", "-of", "csv=p=0", file];
    probe(dir, &shown).trim().parse().unwrap()
}

/// Encodes `file` with both programs to MP4 and Matroska and compares them.
fn compare(dir: &Path, input: &[&str], file: &str, options: &[&str]) {
    for kind in ["mp4", "mkv"] {
        compare_in(dir, input, file, options, kind);
    }
}

fn compare_in(dir: &Path, input: &[&str], file: &str, options: &[&str], kind: &str) {
    let case = format!("{input:?} {file} {options:?} to {kind}");
    let options = [&["-c:v", "libx264"], options].concat();
    let (ours, theirs) = (format!("native.{kind}"), format!("oracle.{kind}"));
    let _ = std::fs::remove_file(dir.join(&ours));
    let result = native(dir, input, file, &options, &ours);
    assert!(result.status.success(), "{case}: {result:?}");
    ffmpeg(&[input, &["-i", file], &options, &[&theirs]].concat(), dir);
    let lengths = (length(dir, &ours), length(dir, &theirs));
    // Copied sound keeps its last frame whole in MP4, where FFmpeg cuts
    // it to the time that Matroska states.
    let whole = kind == "mp4" && options.ends_with(&["-c:a", "copy"]);
    let most = if whole { AUDIO_FRAME } else { 0.0 };
    assert!((lengths.0 - lengths.1).abs() <= most, "{case}: {lengths:?}");
    if kind == "mp4" {
        let brands = |file: &str| {
            let shown = "format_tags=major_brand,minor_version,compatible_brands";
            probe(dir, &["-show_entries", shown, "-of", "csv", file])
        };
        assert_eq!(brands(&ours), brands(&theirs), "{case}");
    }
    let (ours, theirs) = (observed(dir, &ours), observed(dir, &theirs));
    assert_eq!(ours.0, theirs.0, "{case}");
    assert_eq!(ours.1, theirs.1, "{case}");
    assert_eq!(ours.2.is_empty(), theirs.2.is_empty(), "{case}");
    for (a, b) in [
        (ours.2.first(), theirs.2.first()),
        (ours.2.last(), theirs.2.last()),
    ] {
        if let (Some(a), Some(b)) = (a, b) {
            assert!((a - b).abs() <= AUDIO_FRAME + 0.001, "{case}: {a} {b}");
        }
    }
}

/// Checks that an encode of `file` is left to FFmpeg.
fn refused(dir: &Path, file: &str, options: &[&str], output: &str) {
    let options = [&["-c:v", "libx264"], options].concat();
    let result = native(dir, &[], file, &options, output);
    assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
    assert!(!dir.join(output).exists());
}

/// Matroska rounds the times of these rates to milliseconds, so its frames
/// are not evenly spaced.
#[test]
fn constant_rates_keep_the_rate_and_times_of_ffmpeg() {
    let fixture = Fixture::new("matroska-rate");
    let dir = &fixture.0;
    for (name, rate) in [
        ("film", "24"),
        ("ntsc-film", "24000/1001"),
        ("ntsc", "30000/1001"),
        ("thirty", "30"),
        ("sixty", "60"),
        ("ten", "10"),
    ] {
        let file = format!("{name}.mkv");
        source(dir, &file, rate, 40, &[], &[]);
        for audio in [&["-an"][..], &["-c:a", "copy"], &["-c:a", "aac"]] {
            compare(dir, &[], &file, audio);
        }
    }
}

#[test]
fn the_shortest_files_keep_every_frame() {
    let fixture = Fixture::new("matroska-short");
    let dir = &fixture.0;
    for frames in 1..=3 {
        for rate in ["24000/1001", "30"] {
            source(dir, "short.mkv", rate, frames, &[], &["-bf", "0"]);
            compare(dir, &[], "short.mkv", &["-an"]);
        }
    }
    // The sound starts last, and FFmpeg takes its start for the file's.
    let late = ["-itsoffset", "0.01"];
    source(dir, "late-sound.mkv", "30", 5, &late, &["-bf", "0"]);
    compare(dir, &[], "late-sound.mkv", &["-an"]);
}

/// A copy from MP4 can state a frame duration that the frames do not have,
/// and a file can start late or leave out frames.
#[test]
fn times_that_are_not_even_match_ffmpeg() {
    let fixture = Fixture::new("matroska-uneven");
    let dir = &fixture.0;
    source(dir, "short-last.mp4", "10", 20, &[], &[]);
    let trimmed = ["-i", "short-last.mp4", "-c", "copy", "-t", "1.55"];
    ffmpeg(&[&trimmed[..], &["stated.mkv"]].concat(), dir);
    let late = ["-output_ts_offset", "1.5"];
    source(dir, "late.mkv", "30000/1001", 40, &[], &late);
    let gap = [
        "-vf",
        "select=not(between(n\\,9\\,14)+eq(n\\,44))",
        "-fps_mode",
        "vfr",
    ];
    source(dir, "gap.mkv", "25", 40, &[], &gap);
    // Its last frame comes too early for its number.
    let gaps = "select=not(between(n\\,9\\,14)+eq(n\\,42))";
    let gaps = ["-vf", gaps, "-fps_mode", "vfr", "-bf", "3"];
    source(dir, "gaps.mp4", "50", 40, &[], &gaps);
    ffmpeg(&["-i", "gaps.mp4", "-c", "copy", "gaps.mkv"], dir);
    // Here the frame decoded last lasts longer than the last one shown.
    let sparse = "select=lt(n\\,30)+not(mod(n\\,2))";
    let sparse = ["-vf", sparse, "-fps_mode", "vfr", "-bf", "0"];
    source(dir, "sparse.mp4", "50", 36, &[], &sparse);
    ffmpeg(&["-i", "sparse.mp4", "-c", "copy", "sparse.mkv"], dir);
    for file in [
        "stated.mkv",
        "late.mkv",
        "gap.mkv",
        "gaps.mkv",
        "sparse.mkv",
    ] {
        for audio in [&["-an"][..], &["-c:a", "copy"]] {
            compare(dir, &[], file, audio);
        }
    }
}

/// mkvmerge and HandBrake state no duration for AAC packets.
#[test]
fn sound_without_a_duration_still_gives_the_length() {
    let fixture = Fixture::new("matroska-length");
    let dir = &fixture.0;
    source(dir, "stated.mkv", "24", 24, &[], &[]);
    let mut file = std::fs::read(dir.join("stated.mkv")).unwrap();
    // DefaultDuration (RFC 9559 5.1.4.1.13) of 4 bytes becomes a Void element.
    let mut found: Vec<_> = (0..file.len())
        .filter(|at| file[*at..].starts_with(&[0x23, 0xE3, 0x83, 0x84]))
        .collect();
    let sound = found.pop().unwrap();
    assert_eq!(found.len(), 1);
    file[sound..sound + 4].copy_from_slice(&[0xEC, 0x86, 0, 0]);
    std::fs::write(dir.join("unstated.mkv"), file).unwrap();
    compare(dir, &[], "unstated.mkv", &["-c:a", "copy"]);
    // The last sound packet of a cut states no duration either.
    for codec in ["libopus", "libvorbis", "flac"] {
        for rate in ["25", "30"] {
            let sound = ["-c:a", codec, "-ac", "2"];
            source(dir, "whole.mkv", rate, 60, &[], &sound);
            let cut = ["-i", "whole.mkv", "-c", "copy", "-t", "0.8", "cut.mkv"];
            ffmpeg(&cut, dir);
            compare_in(dir, &[], "cut.mkv", &["-c:a", "copy"], "mkv");
        }
    }
}

/// FFmpeg's encoder frames count the samples they get, so behind a pause in
/// the sound they do not lie at whole frames from the start.
#[test]
fn a_frame_limit_ends_the_sound_at_a_whole_frame_behind_a_pause() {
    let fixture = Fixture::new("matroska-pause");
    let dir = &fixture.0;
    let fragmented = ["-movflags", "+frag_keyframe+empty_moov"];
    source(dir, "whole.mp4", "20", 60, &[], &fragmented);
    let cut = ["-i", "whole.mp4", "-c", "copy", "-t", "2.79", "cut.mkv"];
    ffmpeg(&cut, dir);
    let pause = ["-af", "aselect=not(between(t\\,0.452\\,1.055))"];
    let pause = [&pause[..], &["-c:a", "libmp3lame"]].concat();
    source(dir, "pause.mkv", "30", 60, &[], &pause);
    for frames in ["1", "3", "5"] {
        compare(dir, &[], "cut.mkv", &["-frames:v", frames, "-c:a", "aac"]);
    }
    // The first ends inside the pause.
    for frames in ["31", "40"] {
        compare(dir, &[], "pause.mkv", &["-frames:v", frames, "-c:a", "aac"]);
    }
}

/// The same holds for an MP4 source.
#[test]
fn a_frame_limit_behind_a_pause_in_mp4_ends_the_sound_as_ffmpeg_does() {
    let fixture = Fixture::new("mp4-pause");
    let dir = &fixture.0;
    source(dir, "whole.mp4", "25", 75, &[], &["-bf", "0"]);
    let moved = "setts=ts=if(gte(N\\,7)\\,PTS+0.5/TB\\,PTS)";
    let moved = ["-c", "copy", "-bsf:a", moved, "gap.mp4"];
    ffmpeg(&[&["-i", "whole.mp4"][..], &moved].concat(), dir);
    let options = ["-frames:v", "24", "-c:a", "aac"];
    compare_in(dir, &[], "gap.mp4", &options, "mp4");
    let sound = |output| observed(dir, output).2;
    assert_eq!(sound("native.mp4"), sound("oracle.mp4"));
}

/// A copy with `-ss` keeps the sound since the keyframe before it, and a
/// second copy to Matroska states all of that as the track's delay. The first
/// packet then starts before time 0 or, when the cut is at a keyframe or
/// between frames, after it.
#[test]
fn copied_sound_with_a_long_delay_starts_at_its_first_packet() {
    let fixture = Fixture::new("matroska-delay");
    let dir = &fixture.0;
    let cuts = [
        ("20", ["0.5", "1.4"]),
        ("24", ["1.0", "1.3"]),
        ("25", ["0.5", "1.3"]),
    ];
    for (rate, starts) in cuts {
        source(dir, "whole.mp4", rate, 72, &[], &["-g", "25"]);
        for start in starts {
            let cut = ["-ss", start, "-i", "whole.mp4", "-c", "copy", "cut.mp4"];
            ffmpeg(&cut, dir);
            ffmpeg(&["-i", "cut.mp4", "-c", "copy", "cut.mkv"], dir);
            compare_in(dir, &[], "cut.mkv", &["-c:a", "copy"], "mp4");
        }
    }
}

/// The sound of each part of a join begins before the last packet of the part
/// before it ends, so a copy that keeps every packet whole gets later with
/// each part. Here the packets after a join share the cut.
#[test]
fn copied_sound_of_joined_files_stays_beside_the_video() {
    let fixture = Fixture::new("matroska-join");
    let dir = &fixture.0;
    let mut list = String::new();
    for (part, frames) in [50, 51, 52, 53, 50, 51, 52, 53].into_iter().enumerate() {
        let name = format!("part{part}.mp4");
        source(dir, &name, "25", frames, &[], &[]);
        list += &format!("file {name}\n");
    }
    std::fs::write(dir.join("list"), list).unwrap();
    let join = ["-f", "concat", "-i", "list", "-c", "copy", "join.mkv"];
    ffmpeg(&join, dir);
    compare_in(dir, &[], "join.mkv", &["-c:a", "copy"], "mp4");
    let sound = |output| observed(dir, output).2;
    let (ours, theirs) = (sound("native.mp4"), sound("oracle.mp4"));
    assert_eq!(ours.len(), theirs.len());
    for (a, b) in ours.iter().zip(&theirs) {
        assert!((a - b).abs() <= AUDIO_FRAME + 0.001, "{a} {b}");
    }
    let end = ours.last().unwrap() - theirs.last().unwrap();
    assert!(end.abs() <= 0.011, "{end}");
}

/// One packet that is early, a pause and an overlap move the packets that they
/// move in the source, and no other. The 32 packets after a cut of less than
/// one share it.
#[test]
fn copied_sound_comes_back_to_its_times_as_in_ffmpeg() {
    let fixture = Fixture::new("matroska-early");
    let dir = &fixture.0;
    let encode = ["-c:v", "libx264", "-c:a", "copy"];
    for (codec, rate, options) in [
        ("aac", 48_000.0, &encode[..]),
        ("aac", 8_000.0, &encode),
        ("ac3", 48_000.0, &["-c", "copy"]),
    ] {
        let hertz = format!("{rate}");
        let sound = ["-bf", "0", "-c:a", codec, "-ar", &hertz];
        source(dir, "whole.mkv", "25", 150, &[], &sound);
        let frame = if codec == "ac3" { 1536.0 } else { 1024.0 } / rate;
        for (packets, frames) in [("eq", -0.6), ("gte", -0.7), ("gte", 1.6)] {
            let moved = format!("setts=ts=PTS+{packets}(N\\,20)*{}/TB", frames * frame);
            let moved = ["-c", "copy", "-bsf:a", &moved, "moved.mkv"];
            ffmpeg(&[&["-i", "whole.mkv"][..], &moved].concat(), dir);
            let result = native(dir, &[], "moved.mkv", options, "native.mp4");
            assert!(result.status.success(), "{result:?}");
            ffmpeg(
                &[&["-i", "moved.mkv"][..], options, &["oracle.mp4"]].concat(),
                dir,
            );
            let sound = |output| observed(dir, output).2;
            let (ours, theirs) = (sound("native.mp4"), sound("oracle.mp4"));
            assert_eq!(ours.len(), theirs.len());
            for (n, (a, b)) in ours.iter().zip(&theirs).enumerate() {
                let sharing = (-1.0..0.0).contains(&frames) && (20..52).contains(&n);
                assert!(
                    (a - b).abs() <= if sharing { frame } else { 0.002 },
                    "{codec} {rate} {packets} {frames}, packet {n}: {a} {b}"
                );
            }
        }
    }
}

/// The last file of a split can have a sound track without packets, which
/// tells nothing of where the file starts.
#[test]
fn a_sound_track_without_packets_does_not_set_the_start() {
    let fixture = Fixture::new("matroska-segment");
    let dir = &fixture.0;
    let split = ["-f", "segment", "-segment_time", "1", "-g", "30"];
    let split = [&["-c:a", "libopus", "-af", "atrim=end=1.5"], &split[..]].concat();
    source(dir, "part%d.mkv", "30", 63, &[], &split);
    for options in [&["-an"][..], &["-an", "-r", "30", "-t", "2.05"]] {
        compare(dir, &[], "part2.mkv", options);
    }
}

/// FFmpeg loses the times of video frames before 0 and works out others.
#[test]
fn video_before_the_start_goes_to_ffmpeg() {
    let fixture = Fixture::new("matroska-negative");
    let dir = &fixture.0;
    source(dir, "whole.mp4", "24", 48, &[], &["-bf", "3"]);
    let cut = ["-ss", "0.7", "-i", "whole.mp4", "-c", "copy"];
    let kept = ["-avoid_negative_ts", "disabled", "cut.mkv"];
    ffmpeg(&[&cut[..], &kept].concat(), dir);
    refused(dir, "cut.mkv", &["-an"], "native.mp4");
}

/// FFmpeg declares a Matroska sound track that gets no packet.
#[test]
fn sound_too_short_for_a_packet_goes_to_ffmpeg() {
    let fixture = Fixture::new("matroska-no-sound");
    let dir = &fixture.0;
    source(dir, "low.mkv", "50", 20, &[], &["-ar", "11025"]);
    let one = ["-frames:v", "1", "-c:a", "aac"];
    refused(dir, "low.mkv", &one, "native.mkv");
    // Its MP4 has no such track.
    let options = [&["-c:v", "libx264"][..], &one].concat();
    let result = native(dir, &[], "low.mkv", &options, "native.mp4");
    assert!(result.status.success(), "{result:?}");
    let split = ["-f", "segment", "-segment_time", "1", "-g", "30"];
    let split = [&["-af", "atrim=end=1.5"], &split[..]].concat();
    source(dir, "part%d.mkv", "30", 63, &[], &split);
    refused(dir, "part2.mkv", &["-r", "30", "-c:a", "aac"], "part2.mp4");
}

#[test]
fn seeks_limits_and_rates_match_ffmpeg() {
    let fixture = Fixture::new("matroska-window");
    let dir = &fixture.0;
    source(dir, "film.mkv", "24000/1001", 60, &[], &[]);
    source(
        dir,
        "thirty.mkv",
        "30",
        60,
        &[],
        &["-output_ts_offset", "0.7"],
    );
    let cases: &[(&[&str], &[&str])] = &[
        (&["-ss", "0.35"], &[]),
        (&[], &["-ss", "0.35"]),
        (&[], &["-t", "0.7"]),
        (&[], &["-to", "0.7"]),
        (&["-to", "0.7"], &[]),
        (&["-ss", "0.35", "-t", "0.5"], &[]),
        (&["-ss", "0.35"], &["-t", "0.5"]),
        (&[], &["-ss", "0.35", "-to", "0.9"]),
        (&[], &["-frames:v", "3"]),
        (&[], &["-r", "25"]),
        (&[], &["-r", "60"]),
        (&[], &["-r", "12"]),
        (&["-ss", "0.35"], &["-r", "12"]),
    ];
    for file in ["film.mkv", "thirty.mkv"] {
        for (input, output) in cases {
            compare(dir, input, file, &[*output, &["-an"]].concat());
        }
    }
    compare(dir, &["-ss", "0.35"], "film.mkv", &["-c:a", "aac"]);
    compare(dir, &[], "film.mkv", &["-t", "0.7", "-c:a", "aac"]);
}

/// No reordered frames, and times in ticks of 1/90000 s.
const FINE: [&str; 4] = ["-bf", "0", "-video_track_timescale", "90000"];

/// Encodes an MP4 or MOV `file` with both programs to every container that
/// takes such a source, without its sound, and with it encoded and copied.
fn compare_mp4(dir: &Path, file: &str) {
    for kind in ["mp4", "mkv", "m3u8", "flv"] {
        for audio in [&["-an"][..], &["-c:a", "aac"]] {
            compare_in(dir, &[], file, audio, kind);
        }
    }
    compare(dir, &[], file, &["-c:a", "copy"]);
}

/// Copies `file` with the video packets at the times that `times` gives them,
/// in ticks of 1/90000 s, as `output`. `file` counts in them.
fn retimed(dir: &Path, file: &str, times: &str, filters: &str, output: &str) {
    let filters = format!("setts=ts='{times}'{filters}");
    let copy = ["-i", file, "-c", "copy", "-bsf:v", &filters];
    let clock = ["-video_track_timescale", "90000", output];
    ffmpeg(&[&copy[..], &clock].concat(), dir);
}

#[test]
fn uneven_mp4_frames_get_the_numbers_of_ffmpeg() {
    let fixture = Fixture::new("mp4-uneven");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    let jitter = "N*3000+mod(N*7919\\,900)";
    for file in ["jitter.mp4", "jitter.mov"] {
        retimed(dir, "even.mp4", jitter, "", file);
        compare_mp4(dir, file);
    }
    // Some frames last 60 ticks, 0.02 frames.
    let short = "N*3000-floor(N/5)*2940";
    retimed(dir, "even.mp4", short, "", "short.mp4");
    compare_mp4(dir, "short.mp4");
    let dropped = "select=not(between(n\\,9\\,14)+eq(n\\,42))";
    let dropped = ["-vf", dropped, "-fps_mode", "vfr", "-bf", "3"];
    source(dir, "gaps.mp4", "50", 40, &[], &dropped);
    compare_mp4(dir, "gaps.mp4");
}

/// FFmpeg takes the average rate where the listed one is above 210 frames a
/// second and the average below 70.
#[test]
fn uneven_mp4_frames_of_a_fast_clock_get_the_average_rate() {
    let fixture = Fixture::new("mp4-average");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    let clock = ",h264_metadata=tick_rate=180000";
    let jitter = "N*3011+mod(N*N*37+N\\,997)*2+mod(N\\,2)";
    retimed(dir, "even.mp4", jitter, clock, "phone.mp4");
    let listed = [
        "-select_streams",
        "v",
        "-show_entries",
        "stream=r_frame_rate",
    ];
    let listed = probe(
        dir,
        &[&listed[..], &["-of", "csv=p=0", "phone.mp4"]].concat(),
    );
    assert_eq!(listed.trim(), "90000/1");
    compare_mp4(dir, "phone.mp4");
}

/// At a listed rate above the 90,000 ticks a second of MPEG-TS, HLS output has
/// no time for each frame.
#[test]
fn uneven_mp4_frames_of_a_faster_clock_than_mpegts_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-too-fast");
    let dir = &fixture.0;
    let clock = ["-video_track_timescale", "1000000"];
    let coded = [&clock[..], &["-bf", "0"]].concat();
    source(dir, "even.mp4", "100", 40, &[], &coded);
    let jitter = "N*10007+mod(N*N*37+N\\,997)*2+mod(N\\,2)";
    let filters = format!("setts=ts='{jitter}',h264_metadata=tick_rate=2000000");
    let copy = ["-i", "even.mp4", "-c", "copy", "-bsf:v", &filters];
    ffmpeg(&[&copy[..], &clock, &["fast.mp4"]].concat(), dir);
    refused(dir, "fast.mp4", &["-an"], "out.m3u8");
    compare_in(dir, &[], "fast.mp4", &["-an"], "mp4");
}

/// Until a late sound starts, FFmpeg reads more frames for the rate it lists,
/// and numbers the frames at that one.
#[test]
fn uneven_mp4_frames_before_a_late_sound_get_the_listed_rate() {
    let fixture = Fixture::new("mp4-late-sound");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 90, &[], &FINE);
    let jitter = "N*3000+if(lt(N\\,20)\\,mod(N*7919\\,2200))";
    retimed(dir, "even.mp4", jitter, "", "uneven.mp4");
    let inputs = ["-i", "uneven.mp4", "-itsoffset", "1.4", "-i", "even.mp4"];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let clock = ["-video_track_timescale", "90000", "late.mp4"];
    ffmpeg(&[&inputs[..], &maps, &clock].concat(), dir);
    let listed = ["-select_streams", "v", "-show_entries"];
    let format = ["stream=r_frame_rate", "-of", "csv=p=0", "late.mp4"];
    let listed = probe(dir, &[&listed[..], &format].concat());
    assert_eq!(listed.trim(), "60/1");
    for output in ["mp4", "mkv"] {
        compare_in(dir, &[], "late.mp4", &["-an"], output);
    }
}

/// Frames up to half a frame late are near the edge of what fits a rate, and a
/// second video changes what FFmpeg reads for it.
#[test]
fn uneven_mp4_frames_of_an_unclear_rate_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-unclear");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    retimed(dir, "even.mp4", "N*3000+mod(N*7919\\,900)", "", "clear.mp4");
    compare_in(dir, &[], "clear.mp4", &["-an"], "mp4");
    let unclear = "N*3000+mod(N*7919\\,1400)";
    retimed(dir, "even.mp4", unclear, "", "unclear.mp4");
    let inputs = ["-i", "clear.mp4", "-itsoffset", "0.5", "-i", "even.mp4"];
    let maps = ["-map", "0:v", "-map", "1:v", "-c", "copy", "two.mp4"];
    ffmpeg(&[&inputs[..], &maps].concat(), dir);
    for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
        refused(dir, "unclear.mp4", &["-an"], output);
    }
    refused(dir, "two.mp4", &["-map", "0:v:0"], "out.mp4");
    let even = ["-i", "even.mp4", "-map", "0:v", "-map", "1:v"];
    ffmpeg(
        &[&["-i", "even.mp4"], &even[..], &["-c", "copy", "same.mp4"]].concat(),
        dir,
    );
    let options = ["-c:v", "libx264", "-map", "0:v:0"];
    let same = native(dir, &[], "same.mp4", &options, "out.mp4");
    assert!(same.status.success(), "{same:?}");
}

/// With `-r`, frames are dropped and repeated to fill every number, whatever
/// rate the source has.
#[test]
fn a_given_rate_places_mp4_frames_as_ffmpeg_does() {
    let fixture = Fixture::new("mp4-given-rate");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    // Refused without `-r`, as no rate fits clearly.
    let unclear = "N*3000+mod(N*7919\\,1400)";
    retimed(dir, "even.mp4", unclear, "", "unclear.mp4");
    let paused = "N*3000+gte(N\\,20)*130000";
    retimed(dir, "even.mp4", paused, "", "paused.mp4");
    for file in ["even.mp4", "unclear.mp4", "paused.mp4"] {
        for kind in ["mp4", "mkv", "m3u8", "flv"] {
            for rate in ["12", "60"] {
                compare_in(dir, &[], file, &["-r", rate, "-an"], kind);
            }
            compare_in(dir, &[], file, &["-r", "25", "-c:a", "aac"], kind);
        }
        compare(dir, &[], file, &["-r", "30000/1001", "-c:a", "copy"]);
        compare(dir, &[], file, &["-r", "1/2", "-an"]);
    }
    // FFmpeg takes each pause for a whole number of frames and a half.
    for ticks in ["8011060", "8014814"] {
        let pause = format!("N*3000+gte(N\\,58)*{ticks}");
        retimed(dir, "even.mp4", &pause, "", "long.mp4");
        compare(dir, &[], "long.mp4", &["-r", "23.976", "-an"]);
    }
    // These take another rate, whose terms are smaller.
    for rate in ["29.970001", "1000.0001", "90000.001"] {
        let few = ["-r", rate, "-frames:v", "4", "-an"];
        compare_in(dir, &[], "even.mp4", &few, "mp4");
        let clock = [
            "-show_entries",
            "stream=time_base,r_frame_rate",
            "-of",
            "csv",
        ];
        let clock = |file| probe(dir, &[&clock[..], &[file]].concat());
        assert_eq!(clock("native.mp4"), clock("oracle.mp4"), "{rate}");
    }
    let cases: &[(&[&str], &[&str])] = &[
        (&["-ss", "0.35"], &[]),
        (&[], &["-ss", "0.35"]),
        (&[], &["-t", "0.7"]),
        (&["-ss", "0.35", "-t", "0.5"], &[]),
        (&[], &["-frames:v", "10"]),
    ];
    for (input, output) in cases {
        let options = [*output, &["-r", "25", "-an"]].concat();
        compare_in(dir, input, "unclear.mp4", &options, "mp4");
    }
}

#[test]
fn a_given_rate_that_cannot_be_kept_goes_to_ffmpeg() {
    let fixture = Fixture::new("mp4-given-rate-refused");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 30, &[], &FINE);
    let kept = ["-r", "25", "-fps_mode", "passthrough", "-an"];
    refused(dir, "even.mp4", &kept, "out.mp4");
    // MPEG-TS counts 90,000 ticks a second. Nothing is encoded before.
    let many = ["-c:v", "libx264", "-r", "100000", "-an"];
    let result = native(dir, &[], "even.mp4", &many, "out.m3u8");
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    let message = String::from_utf8_lossy(&result.stderr);
    assert!(message.contains("-r on a video"), "{message}");
    ffmpeg(&["-i", "even.mp4", "-c", "copy", "even.mkv"], dir);
    refused(dir, "even.mkv", &["-r", "25", "-an"], "out.m3u8");
    for copied in [&["-c", "copy"][..], &["-c:v", "copy"]] {
        let result = native(
            dir,
            &[],
            "even.mp4",
            &[copied, &["-r", "25"]].concat(),
            "out.mp4",
        );
        assert_eq!(result.status.code(), Some(4), "{copied:?}: {result:?}");
    }
    // More than a million repeated frames.
    refused(dir, "even.mp4", &["-r", "2000000", "-an"], "out.mp4");
    let jitter = "N*3000+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "jitter.mp4");
    let parts = ["-movflags", "frag_keyframe+empty_moov", "parts.mp4"];
    let copy = ["-i", "jitter.mp4", "-c", "copy"];
    ffmpeg(&[&copy[..], &parts].concat(), dir);
    refused(dir, "parts.mp4", &["-r", "25", "-an"], "out.mp4");
}

/// `cfr` fills the gaps and the time before a late first frame, and `vfr` leaves
/// both. Evenly spaced frames also get the listed rate then.
#[test]
fn a_named_frame_mode_places_frames_as_ffmpeg_does() {
    let fixture = Fixture::new("named-mode");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    let paused = "N*3000+gte(N\\,20)*130000";
    retimed(dir, "even.mp4", paused, "", "paused.mp4");
    ffmpeg(&["-i", "paused.mp4", "-c", "copy", "paused.mkv"], dir);
    for (file, kinds) in [
        ("even.mp4", &["mp4", "mkv", "flv", "m3u8"][..]),
        ("paused.mp4", &["mp4", "mkv", "flv", "m3u8"]),
        ("paused.mkv", &["mp4", "mkv", "m3u8"]),
    ] {
        for kind in kinds {
            compare_in(dir, &[], file, &["-fps_mode", "cfr", "-an"], kind);
            if *kind != "m3u8" {
                compare_in(dir, &[], file, &["-fps_mode", "vfr", "-an"], kind);
            }
        }
    }
    for file in ["even.mp4", "paused.mp4"] {
        for kind in ["mp4", "mkv", "flv", "m3u8"] {
            compare_in(dir, &[], file, &["-fps_mode", "auto", "-an"], kind);
        }
    }
    // Without another stream the late first frame could start the output.
    ffmpeg(&["-i", "even.mp4", "-an", "-c", "copy", "alone.mp4"], dir);
    for mode in ["cfr", "vfr"] {
        let input = ["-ss", "0.35"];
        compare_in(dir, &input, "alone.mp4", &["-fps_mode", mode], "mp4");
    }
    let rate = ["-r", "25", "-fps_mode", "cfr", "-an"];
    compare(dir, &[], "paused.mp4", &rate);
    let cases: &[(&[&str], &[&str])] = &[
        (&["-ss", "0.35"], &[]),
        // The first frame comes after the pause.
        (&["-ss", "0.7"], &[]),
        (&[], &["-ss", "0.7"]),
        (&[], &["-t", "0.7"]),
        (&["-ss", "0.35", "-t", "0.5"], &[]),
        (&[], &["-frames:v", "10"]),
    ];
    for (input, output) in cases {
        for mode in ["cfr", "vfr"] {
            let options = [*output, &["-fps_mode", mode, "-an"]].concat();
            for file in ["even.mp4", "paused.mp4"] {
                compare_in(dir, input, file, &options, "mp4");
            }
        }
    }
}

/// The last of several modes counts. FFmpeg does not know `-vsync`, so a
/// command with both goes to it and ends with its error.
#[test]
fn the_last_named_frame_mode_counts() {
    let fixture = Fixture::new("mode-pairs");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 30, &[], &FINE);
    let modes = ["auto", "cfr", "vfr", "passthrough"];
    for first in modes {
        for last in modes {
            let options = ["-fps_mode", first, "-fps_mode", last, "-an"];
            if last != "passthrough" {
                compare_in(dir, &[], "even.mp4", &options, "mp4");
                let clock = ["-select_streams", "v", "-show_entries", "stream=time_base"];
                let clock = |file| probe(dir, &[&clock[..], &[file]].concat());
                assert_eq!(clock("native.mp4"), clock("oracle.mp4"), "{options:?}");
            } else if first != "passthrough" {
                refused(dir, "even.mp4", &options, "out.mp4");
            }
        }
    }
    for old in [
        "passthrough",
        "0",
        "auto",
        "cfr",
        "vfr",
        "drop",
        "1",
        "2",
        "-1",
    ] {
        for mode in ["auto", "cfr", "vfr"] {
            let (old, mode) = (["-vsync", old], ["-fps_mode", mode]);
            for options in [[old, mode], [mode, old]] {
                let options = [options.as_flattened(), &["-an"]].concat();
                refused(dir, "even.mp4", &options, "out.mp4");
            }
        }
    }
}

/// FFmpeg's clock then counts for every output, and neither `passthrough` nor
/// `-vsync` goes with a mode of another output.
#[test]
fn a_named_mode_of_one_output_counts_beside_the_others() {
    let fixture = Fixture::new("mode-outputs");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 30, &[], &FINE);
    let outputs = |first: &[&'static str], last: &[&'static str]| {
        let between = ["-an", "first.mp4", "-c:v", "libx264", "-an"];
        [first, &between, last].concat()
    };
    let cfr = ["-fps_mode", "cfr"];
    for (first, last) in [
        (&cfr[..], &[][..]),
        (&[], &["-fps_mode", "auto"]),
        (&cfr, &["-fps_mode", "vfr"]),
    ] {
        compare_in(dir, &[], "even.mp4", &outputs(first, last), "mp4");
        let theirs = std::fs::read(dir.join("first.mp4")).unwrap();
        let options = [&["-c:v", "libx264"], &outputs(first, last)[..]].concat();
        let result = native(dir, &[], "even.mp4", &options, "last.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        assert!(std::fs::read(dir.join("first.mp4")).unwrap() != theirs);
        let shown = "stream=time_base,nb_frames:packet=pts,dts,duration";
        let shown = ["-show_entries", shown, "-of", "csv"];
        let times = |file| probe(dir, &[&shown[..], &[file]].concat());
        assert_eq!(times("first.mp4"), times("oracle.mp4"), "{options:?}");
        assert_eq!(times("last.mp4"), times("oracle.mp4"), "{options:?}");
        std::fs::remove_file(dir.join("first.mp4")).unwrap();
    }
    for kept in [["-fps_mode", "passthrough"], ["-vsync", "0"]] {
        for (first, last) in [(&cfr, &kept), (&kept, &cfr)] {
            refused(dir, "even.mp4", &outputs(first, last), "out.mp4");
            assert!(!dir.join("first.mp4").exists());
        }
    }
    let lossless = ["-c:v", "ffv1", "-vsync", "0"];
    refused(dir, "even.mp4", &outputs(&cfr, &lossless), "out.mkv");
}

/// A pause of 9,000 seconds takes 1,080,000 frames at 120 frames a second.
#[test]
fn a_named_mode_never_leaves_a_gap_it_has_to_fill() {
    let fixture = Fixture::new("mode-limit");
    let dir = &fixture.0;
    source(dir, "even.mp4", "120", 150, &[], &FINE);
    let pause = "N*750+gte(N\\,120)*810000000";
    retimed(dir, "even.mp4", pause, "", "long.mp4");
    let pause = ["-vf", "setpts=PTS+gte(N\\,120)*9000/TB"];
    let kept = ["-fps_mode", "passthrough"];
    source(dir, "long.mkv", "120", 150, &[], &[pause, kept].concat());
    compare(dir, &[], "long.mkv", &["-fps_mode", "vfr", "-an"]);
    // Without `-r` the pause alone sends the MP4 file to FFmpeg.
    for (file, rate) in [("long.mp4", &["-r", "120"][..]), ("long.mkv", &[])] {
        let mode = |mode| [rate, &["-fps_mode", mode, "-an"]].concat();
        for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
            refused(dir, file, &mode("cfr"), output);
        }
        refused(dir, file, &mode("auto"), "out.m3u8");
    }
}

#[test]
fn a_frame_mode_that_cannot_be_kept_goes_to_ffmpeg() {
    let fixture = Fixture::new("mode-refused");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    retimed(
        dir,
        "even.mp4",
        "N*3000+mod(N*7919\\,1400)",
        "",
        "unclear.mp4",
    );
    for mode in ["cfr", "vfr"] {
        refused(dir, "unclear.mp4", &["-fps_mode", mode, "-an"], "out.mp4");
    }
    // FFmpeg lists 60 frames a second for the cut, and encodes it at 30.
    let coded = ["-bf", "0", "-g", "600"];
    source(dir, "long.mp4", "30", 300, &[], &coded);
    let slow = "if(lt(N\\,120)\\,N*375\\,45000+(N-120)*3000)";
    retimed(dir, "long.mp4", slow, "", "slow.mp4");
    let cut = ["-ss", "0.6", "-i", "slow.mp4", "-an", "-c", "copy"];
    ffmpeg(&[&cut[..], &["cut.mp4"]].concat(), dir);
    for mode in ["auto", "cfr", "vfr"] {
        refused(dir, "cut.mp4", &["-fps_mode", mode, "-an"], "out.mp4");
    }
    // FFmpeg encodes it at 50 or 60 frames a second, depending on the pause.
    let pause = "N*1800+gte(N\\,31)*3738*90000";
    retimed(dir, "long.mp4", pause, "", "pause.mp4");
    for mode in ["auto", "cfr", "vfr"] {
        refused(dir, "pause.mp4", &["-fps_mode", mode, "-an"], "out.mp4");
    }
    // Frame 150 comes 5 seconds after frame 149, and then a tick later.
    for (ticks, taken) in [(76_319, true), (76_320, false)] {
        let late = format!("N*512+mod(N*7919\\,150)+gte(N\\,150)*{ticks}");
        retimed(dir, "long.mp4", &late, "", "late-pause.mp4");
        for mode in ["auto", "cfr", "vfr"] {
            let options = ["-fps_mode", mode, "-an"];
            if taken {
                compare(dir, &[], "late-pause.mp4", &options);
            } else {
                refused(dir, "late-pause.mp4", &options, "out.mp4");
            }
        }
    }
    // The edit ends 10/90000 s after frame 30 starts. FFmpeg leaves it out.
    let clocks = ["-movie_timescale", "90000", "-video_track_timescale", "600"];
    let copy = ["-i", "long.mp4", "-an", "-c", "copy"];
    ffmpeg(&[&copy[..], &clocks, &["edit.mp4"]].concat(), dir);
    let mut edit = std::fs::read(dir.join("edit.mp4")).unwrap();
    let list = edit.windows(4).position(|kind| kind == b"elst").unwrap();
    edit[list + 12..list + 16].copy_from_slice(&90_010_u32.to_be_bytes());
    std::fs::write(dir.join("edit.mp4"), edit).unwrap();
    // The limit ends before the first frame, which `cfr` repeats up to it.
    let late = ["-itsoffset", "1", "-i", "even.mp4", "-i", "long.mp4"];
    let both = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mkv"];
    ffmpeg(&[&late[..], &both].concat(), dir);
    for mode in ["cfr", "vfr"] {
        refused(dir, "edit.mp4", &["-fps_mode", mode, "-an"], "out.mp4");
        let limit = ["-fps_mode", mode, "-c:a", "aac", "-t", "0.5"];
        refused(dir, "late.mkv", &limit, "out.mp4");
    }
    // FFmpeg leaves out the sound before the frame that it seeks to.
    ffmpeg(&["-i", "late.mkv", "-c", "copy", "late.mp4"], dir);
    for file in ["late.mkv", "late.mp4"] {
        for mode in ["auto", "cfr", "vfr"] {
            let seek = |at| ["-ss", at];
            let encode = ["-c:v", "libx264", "-c:a", "aac", "-fps_mode", mode];
            for (at, code) in [("0", 4), ("0.9", 4), ("1.2", 0)] {
                let result = native(dir, &seek(at), file, &encode, "sought.mp4");
                assert_eq!(
                    result.status.code(),
                    Some(code),
                    "{file} {at} {mode}: {result:?}"
                );
            }
        }
    }
    refused(dir, "even.mp4", &["-fps_mode", "vfr", "-an"], "out.m3u8");
    let both = ["-r", "25", "-fps_mode", "vfr", "-an"];
    refused(dir, "even.mp4", &both, "out.mp4");
}

/// The rate that `coreav ffprobe` lists, which has to be that of FFmpeg's.
fn listed_alike(dir: &Path, file: &str) -> String {
    let shown = ["-v", "error", "-select_streams", "v", "-show_entries"];
    let shown = [&shown[..], &["stream=r_frame_rate", "-of", "csv=p=0", file]].concat();
    let ours = std::process::Command::new(env!("CARGO_BIN_EXE_coreav"))
        .arg("ffprobe")
        .args(&shown)
        .env("COREAV_FALLBACK", dir.join("no-fallback"))
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(ours.status.success(), "{file}: {ours:?}");
    let ours = String::from_utf8(ours.stdout).unwrap();
    assert_eq!(ours, probe(dir, &shown[2..]), "{file}");
    ours.trim().to_owned()
}

/// No standard rate is below one frame a second, however long a pause is. Where
/// few frames would have a number of their own, or many numbers would lie
/// between two, the rate is hard to tell.
#[test]
fn uneven_mp4_frames_around_a_long_pause_match_or_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-long-pause");
    let dir = &fixture.0;
    source(dir, "thirty.mp4", "30", 90, &[], &FINE);
    let pause = "N*3000+gte(N\\,9)*33*90000+mod(N*7919\\,900)";
    retimed(dir, "thirty.mp4", pause, "", "pause.mp4");
    assert_eq!(listed_alike(dir, "pause.mp4"), "30/1");
    compare_mp4(dir, "pause.mp4");
    source(dir, "sixty.mp4", "60", 90, &[], &FINE);
    for (at, seconds) in [("9", "33"), ("3", "120")] {
        let pause = format!("N*1500+gte(N\\,{at})*{seconds}*90000+mod(N*7919\\,900)");
        retimed(dir, "sixty.mp4", &pause, "", "few.mp4");
        for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
            refused(dir, "few.mp4", &["-an"], output);
        }
    }
    source(dir, "slow.mp4", "30", 110, &[], &FINE);
    for slow in [
        "N*900000+mod(N*7919\\,90000)",
        "N*225000+mod(N*7919\\,90000)",
    ] {
        retimed(dir, "slow.mp4", slow, "", "far.mp4");
        refused(dir, "far.mp4", &["-an"], "out.mp4");
    }
}

/// Pauses end FFmpeg's reading for the rate early: it encodes this at 59 frames
/// a second.
#[test]
fn uneven_mp4_frames_with_several_pauses_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-pauses");
    let dir = &fixture.0;
    source(dir, "sixty.mp4", "60", 200, &[], &FINE);
    let clock = ",h264_metadata=tick_rate=180000";
    let pauses = "N*1500+floor((N+3)/8)*253211+mod(N*7919\\,300)";
    retimed(dir, "sixty.mp4", pauses, clock, "pauses.mp4");
    for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
        refused(dir, "pauses.mp4", &["-an"], output);
    }
}

/// The first 99 packets of this fit 240 frames a second, and FFmpeg still finds
/// 60. At 240 an encode takes the average rate, which keeps 25 of the 90 frames.
#[test]
fn uneven_mp4_frames_of_a_slower_rate_at_the_start_go_to_ffmpeg() {
    const TIMES: [u32; 90] = [
        1, 513, 1028, 1285, 1538, 2308, 2564, 3332, 3588, 3840, 4100, 4353, 4609, 4866, 5123, 5379,
        5635, 5891, 6658, 6914, 7171, 7425, 46538, 46793, 47048, 47816, 48072, 48329, 48838, 49354,
        49866, 50374, 51144, 51911, 52425, 52678, 52935, 53450, 54214, 54471, 54729, 54985, 55238,
        55496, 56009, 56265, 56521, 56777, 57034, 57287, 57543, 103456, 103710, 103966, 104221,
        104734, 141699, 141955, 142214, 142722, 142982, 143237, 143492, 144003, 144262, 144515,
        144773, 145283, 145541, 146310, 146566, 147078, 147333, 147589, 148102, 148357, 148610,
        149381, 149895, 150660, 150918, 151171, 151683, 152196, 152450, 152710, 152966, 153220,
        153990, 154244,
    ];
    fn time(first: usize, times: &[u32]) -> String {
        if let [time] = times {
            return time.to_string();
        }
        let (before, after) = times.split_at(times.len() / 2);
        let middle = first + before.len();
        let (before, after) = (time(first, before), time(middle, after));
        format!("if(lt(N\\,{middle})\\,{before}\\,{after})")
    }
    let fixture = Fixture::new("mp4-slower-start");
    let dir = &fixture.0;
    let frames = format!("settb=1/15360,setpts={}", time(0, &TIMES));
    let video = ["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=60"];
    let times = [
        "-vf",
        &frames,
        "-frames:v",
        "90",
        "-fps_mode",
        "passthrough",
    ];
    let coded = ["-enc_time_base", "1/15360", "-c:v", "libx264", "-bf", "2"];
    let clock = ["-video_track_timescale", "15360", "fast.mp4"];
    ffmpeg(&[&video[..], &times, &coded, &clock].concat(), dir);
    for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
        refused(dir, "fast.mp4", &["-an"], output);
    }
}

/// A phone writes slow motion at 240 frames a second between parts at 30. That
/// lists 240, and FFmpeg encodes at the average rate. Apple's encoder moves
/// decode times of reordered frames up to 1/15 second apart.
#[test]
fn uneven_mp4_frames_of_slow_motion_match_ffmpeg() {
    let fixture = Fixture::new("mp4-slow-motion");
    let dir = &fixture.0;
    for (file, times) in [
        ("end.mov", "375*N+2625*min(N\\,90)"),
        ("middle.mp4", "375*N+2625*(min(N\\,40)+max(N-180\\,0))"),
    ] {
        let times = format!("settb=1/90000,setpts={times}");
        let passed = ["-vf", &times, "-fps_mode", "passthrough", "-bf", "2"];
        let clock = ["-enc_time_base", "1/90000", "-video_track_timescale"];
        source(
            dir,
            file,
            "240",
            216,
            &[],
            &[&passed[..], &clock, &["90000"]].concat(),
        );
        assert_eq!(listed_alike(dir, file), "240/1");
        compare_mp4(dir, file);
    }
    let moved = "setts=pts=PTS:dts='DTS-eq(mod(N\\,4)\\,3)*lt(N\\,90)*2999'";
    let copy = ["-i", "end.mov", "-c", "copy", "-bsf:v", moved];
    let clock = ["-video_track_timescale", "90000", "moved.mov"];
    ffmpeg(&[&copy[..], &clock].concat(), dir);
    let shown = ["-select_streams", "v", "-show_entries", "packet=dts"];
    let times = probe(
        dir,
        &[&shown[..], &["-of", "csv=p=0", "moved.mov"]].concat(),
    );
    let times: Vec<i64> = (times.lines())
        .map(|l| l.trim_matches(',').parse().unwrap())
        .collect();
    assert!(times.windows(2).take(90).any(|w| w[1] - w[0] > 4500));
    assert_eq!(listed_alike(dir, "moved.mov"), "240/1");
    compare_mp4(dir, "moved.mov");
}

/// No rule that is known gives FFmpeg's rate for every fragmented video.
#[test]
fn uneven_mp4_frames_in_fragments_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-fragments");
    let dir = &fixture.0;
    let fine = [&FINE[..], &["-g", "30"]].concat();
    source(dir, "even.mp4", "30", 90, &[], &fine);
    retimed(dir, "even.mp4", "N*3000+mod(N*7919\\,900)", "", "whole.mp4");
    for flags in ["frag_keyframe+empty_moov", "frag_keyframe"] {
        let copy = ["-i", "whole.mp4", "-c", "copy", "-movflags", flags];
        ffmpeg(&[&copy[..], &["parts.mp4"]].concat(), dir);
        for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
            refused(dir, "parts.mp4", &["-an"], output);
        }
        refused(dir, "parts.mp4", &["-c:a", "copy"], "out.mp4");
    }
    // All the pictures are in the movie box, which announces fragments.
    let few = [&FINE[..], &["-g", "250"]].concat();
    source(dir, "short.mp4", "30", 40, &[], &few);
    retimed(dir, "short.mp4", "N*3000+mod(N*7919\\,900)", "", "one.mp4");
    let copy = [
        "-i",
        "one.mp4",
        "-an",
        "-c",
        "copy",
        "-movflags",
        "frag_keyframe",
    ];
    ffmpeg(&[&copy[..], &["held.mp4"]].concat(), dir);
    let bytes = std::fs::read(dir.join("held.mp4")).unwrap();
    let has = |name: &[u8]| bytes.windows(4).any(|part| part == name);
    assert!(has(b"mvex") && !has(b"moof"));
    refused(dir, "held.mp4", &["-an"], "out.mp4");
}

/// FFmpeg conceals what it cannot read of such a file.
#[test]
fn a_late_mp4_video_with_damaged_sizes_goes_to_ffmpeg() {
    let fixture = Fixture::new("mp4-late-damaged");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 120, &[], &FINE);
    retimed(dir, "even.mp4", "N*3000+45000", "", "late.mp4");
    let mut bytes = std::fs::read(dir.join("late.mp4")).unwrap();
    let sizes = bytes.windows(4).position(|name| name == b"stsz").unwrap();
    // The size of the hundredth picture, which a look at the first ones misses.
    let size = sizes + 16 + 4 * 99;
    bytes[size..size + 4].copy_from_slice(&0x6200_0000_u32.to_be_bytes());
    std::fs::write(dir.join("late.mp4"), bytes).unwrap();
    for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
        refused(dir, "late.mp4", &["-an"], output);
    }
}

/// FFmpeg reads the sound that a cut hides from a second before it on.
#[test]
fn copied_sound_hidden_by_a_cut_starts_a_second_before_it() {
    let fixture = Fixture::new("mp4-cut-sound");
    let dir = &fixture.0;
    let fine = [&FINE[..], &["-g", "250"]].concat();
    source(dir, "even.mp4", "30", 144, &[], &fine);
    let jitter = "N*3000+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "whole.mp4");
    for start in ["0.5", "3"] {
        let cut = ["-ss", start, "-i", "whole.mp4", "-c", "copy", "cut.mp4"];
        ffmpeg(&cut, dir);
        compare(dir, &[], "cut.mp4", &["-c:a", "copy"]);
        let times = |file| observed(dir, file).2;
        assert_eq!(times("native.mkv"), times("oracle.mkv"), "{start}");
    }
}

/// The x264 program finds one time base for all the times, and stops where
/// that is past 32 bits.
#[test]
fn uneven_mp4_frames_that_the_encoder_refuses_go_to_ffmpeg() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("mp4-refused");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 40, &[], &FINE);
    let jitter = "N*3000+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "jitter.mp4");
    // What `native` names as the x264 program.
    let program = dir.join("no-x264-program");
    let refuse = "#!/bin/sh\necho 'x264 [error]: x264_encoder_open failed' >&2\nexit 255\n";
    std::fs::write(&program, refuse).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    for output in ["out.mp4", "out.mkv", "out.flv", "out.m3u8"] {
        refused(dir, "jitter.mp4", &["-an"], output);
    }
    let options = ["-c:v", "libx264", "-an"];
    let even = native(dir, &[], "even.mp4", &options, "out.mp4");
    assert_eq!(even.status.code(), Some(1), "{even:?}");
}

#[test]
fn an_mp4_video_that_starts_late_keeps_its_start() {
    let fixture = Fixture::new("mp4-late");
    let dir = &fixture.0;
    source(dir, "even.mp4", "25", 40, &[], &[]);
    let late = ["-itsoffset", "0.31", "-i", "even.mp4", "-i", "even.mp4"];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mp4"];
    ffmpeg(&[&late[..], &maps].concat(), dir);
    compare_mp4(dir, "late.mp4");
}

/// FFmpeg leaves out a frame that starts before the edit list does, and starts
/// the next one where the edit does.
#[test]
fn an_mp4_video_cut_inside_a_frame_starts_with_the_next() {
    let fixture = Fixture::new("mp4-cut-frame");
    let dir = &fixture.0;
    source(dir, "even.mp4", "25", 40, &[], &FINE);
    let jitter = "N*3600+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "uneven.mp4");
    let cut = |input: &[&str], maps: &[&str]| {
        let copy = ["-c", "copy", "-copyts", "-y", "cut.mp4"];
        ffmpeg(&[input, maps, &copy].concat(), dir);
        let mut bytes = std::fs::read(dir.join("cut.mp4")).unwrap();
        let at = bytes.windows(4).position(|w| w == b"elst").unwrap();
        let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let media_time = at + 12 + 12 * (word(at + 8) as usize - 1) + 4;
        let moved = word(media_time) + 700;
        bytes[media_time..media_time + 4].copy_from_slice(&moved.to_be_bytes());
        std::fs::write(dir.join("cut.mp4"), bytes).unwrap();
    };
    let late = ["-itsoffset", "0.31", "-i"];
    for input in [
        &["-i", "uneven.mp4"][..],
        &[&late[..], &["even.mp4"]].concat(),
        &[&late[..], &["uneven.mp4"]].concat(),
    ] {
        cut(input, &["-map", "0:v"]);
        for output in ["mp4", "mkv"] {
            compare_in(dir, &[], "cut.mp4", &[], output);
        }
        if input.len() > 2 {
            let sound = ["-i", "even.mp4", "-map", "0:v", "-map", "1:a"];
            cut(&[input, &sound[..2]].concat(), &sound[2..]);
            refused(dir, "cut.mp4", &["-an"], "out.mp4");
        }
    }
}

/// A subtitle or chapter track can start the file before its sound and video,
/// which then keep their distance to it. FFmpeg starts encoded sound earlier
/// there, by the encoder's priming.
#[test]
fn an_mp4_video_that_starts_after_a_text_track_keeps_its_distance() {
    let fixture = Fixture::new("mp4-after-text");
    let dir = &fixture.0;
    source(dir, "even.mp4", "25", 40, &[], &FINE);
    let jitter = "N*3600+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "uneven.mp4");
    let subtitles = "1\n00:00:00,000 --> 00:00:02,000\ntext\n";
    std::fs::write(dir.join("text.srt"), subtitles).unwrap();
    let list = ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=600\ntitle=one\n";
    std::fs::write(dir.join("list.txt"), list).unwrap();
    let subtitles = ["-i", "text.srt", "-map", "1", "-c:s", "mov_text"];
    let chapters = ["-i", "list.txt", "-map_chapters", "1"];
    for file in ["even.mp4", "uneven.mp4"] {
        for text in [&subtitles[..], &chapters] {
            let late = ["-itsoffset", "0.7", "-i", file];
            let (input, options) = text.split_at(2);
            let copy = ["-map", "0", "-c:v", "copy", "-c:a", "copy", "-copyts"];
            ffmpeg(
                &[&late, input, &copy[..], options, &["-y", "late.mp4"]].concat(),
                dir,
            );
            for audio in [&["-an"][..], &["-c:a", "copy"]] {
                compare_in(dir, &[], "late.mp4", audio, "mp4");
            }
            refused(dir, "late.mp4", &["-c:a", "aac"], "out.mp4");
        }
    }
}

/// How FFmpeg rounds the length of a frame that lasts half a frame more than
/// a whole number of them depends on the clock.
#[test]
fn half_frames_round_as_in_ffmpeg() {
    let fixture = Fixture::new("mp4-halves");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 40, &[], &FINE);
    // Every eighth frame lasts 2.5 frames, and the fourth after it 4.5.
    let halves = "3000*(N+floor((N+7)/8)*1.5+floor((N+3)/8)*3.5)";
    for clock in ["90000", "600"] {
        let filters = format!("setts=ts='{halves}'");
        let copy = ["-i", "even.mp4", "-an", "-c", "copy", "-bsf:v", &filters];
        let clock = ["-video_track_timescale", clock, "halves.mp4"];
        ffmpeg(&[&copy[..], &clock].concat(), dir);
        compare_in(dir, &[], "halves.mp4", &["-an"], "mkv");
    }
}

#[test]
fn uneven_mp4_frames_take_seeks_limits_and_several_outputs() {
    let fixture = Fixture::new("mp4-uneven-window");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    let jitter = "N*3000+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "jitter.mp4");
    let cases: &[(&[&str], &[&str])] = &[
        (&["-ss", "0.35"], &[]),
        (&[], &["-ss", "0.35"]),
        (&[], &["-t", "0.7"]),
        (&["-ss", "0.35", "-t", "0.5"], &[]),
        (&["-ss", "0.35"], &["-t", "0.5"]),
    ];
    for (input, output) in cases {
        for audio in [&["-an"][..], &["-c:a", "aac"]] {
            let options = [*output, audio].concat();
            compare_in(dir, input, "jitter.mp4", &options, "mp4");
        }
    }
    compare_in(dir, &[], "jitter.mp4", &["-an", "-frames:v", "3"], "mp4");
    refused(
        dir,
        "jitter.mp4",
        &["-c:a", "aac", "-frames:v", "3"],
        "limited.mp4",
    );
    let first = ["-c:v", "libx264", "-an", "first.mp4"];
    let both = [&first[..], &["-c:v", "libx264", "-an"]].concat();
    let result = native(dir, &[], "jitter.mp4", &both, "second.mkv");
    assert!(result.status.success(), "{result:?}");
    for (output, kind) in [("first.mp4", "mp4"), ("second.mkv", "mkv")] {
        compare_in(dir, &[], "jitter.mp4", &["-an"], kind);
        assert_eq!(
            observed(dir, output),
            observed(dir, &format!("oracle.{kind}"))
        );
    }
}

/// The video of a second input is encoded at its own times, so one that needs
/// others goes to FFmpeg.
#[test]
fn uneven_mp4_frames_beside_another_input_go_to_ffmpeg() {
    let fixture = Fixture::new("mp4-uneven-inputs");
    let dir = &fixture.0;
    source(dir, "even.mp4", "30", 60, &[], &FINE);
    let jitter = "N*3000+mod(N*7919\\,900)";
    retimed(dir, "even.mp4", jitter, "", "jitter.mp4");
    for (first, second, code) in [
        ("even.mp4", "even.mp4", 0),
        ("jitter.mp4", "even.mp4", 4),
        ("even.mp4", "jitter.mp4", 4),
    ] {
        let video = if code == 4 && second == "jitter.mp4" {
            "1:v"
        } else {
            "0:v"
        };
        let sound = if video == "1:v" { "0:a" } else { "1:a" };
        let maps = ["-i", second, "-map", video, "-map", sound];
        let options = [&maps[..], &["-c:v", "libx264", "-c:a", "aac"]].concat();
        let result = native(dir, &[], first, &options, "out.mp4");
        assert_eq!(
            result.status.code(),
            Some(code),
            "{first} {second}: {result:?}"
        );
    }
}

/// FFmpeg takes 66 of the 66.7 ticks that a frame lasts, and half a frame more
/// or less before the late start decides how often it repeats the first one.
#[cfg(feature = "native-vp9")]
#[test]
fn a_late_vp9_video_gets_the_numbers_of_ffmpeg() {
    let fixture = Fixture::new("late-vp9");
    let dir = &fixture.0;
    let clock = ["-video_track_timescale", "1000"];
    let fast = ["-c:v", "libvpx-vp9", "-deadline", "realtime"];
    source(
        dir,
        "even.mp4",
        "15",
        45,
        &[],
        &[&fast[..], &clock].concat(),
    );
    let late = ["-i", "even.mp4", "-itsoffset", "0.5", "-i", "even.mp4"];
    let maps = ["-map", "1:v", "-map", "0:a", "-c", "copy"];
    ffmpeg(&[&late[..], &maps, &clock, &["late.mp4"]].concat(), dir);
    for options in [&["-fps_mode", "cfr"][..], &["-fps_mode", "vfr"], &[]] {
        compare(dir, &[], "late.mp4", &[options, &["-an"]].concat());
    }
}

/// A cut that FFmpeg copies out of open groups of pictures starts with a
/// keyframe and frames shown before it that reference some from before the cut.
/// These cannot be decoded, and take no place in the output.
#[cfg(feature = "native-hevc")]
#[test]
fn an_encoded_h265_cut_gets_the_numbers_of_ffmpeg() {
    let fixture = Fixture::new("matroska-h265-cut");
    let dir = &fixture.0;
    let lost = "open-gop=1:keyint=30:bframes=3";
    // These frames can be decoded, and stay.
    let kept = "open-gop=0:radl=3:keyint=30:min-keyint=30:bframes=3:b-adapt=0:scenecut=0";
    for groups in [lost, kept] {
        let params = format!("log-level=none:pools=1:{groups}");
        let coded = ["-c:v", "libx265", "-x265-params", &params];
        source(dir, "whole.mp4", "30", 120, &[], &coded);
        for start in ["1.0", "1.7"] {
            let copy = ["-ss", start, "-i", "whole.mp4", "-c", "copy", "cut.mkv"];
            ffmpeg(&copy, dir);
            compare(dir, &[], "cut.mkv", &["-an"]);
            compare(dir, &["-ss", "0.3"], "cut.mkv", &["-an"]);
            compare(dir, &[], "cut.mkv", &["-an", "-r", "25"]);
            compare_in(dir, &[], "cut.mkv", &["-an"], "m3u8");
        }
    }
}

/// Without sound the keyframe of such a cut is at 0, and the frames that cannot
/// be decoded have times before it.
#[cfg(feature = "native-hevc")]
#[test]
fn an_encoded_h265_cut_without_sound_gets_the_numbers_of_ffmpeg() {
    let fixture = Fixture::new("matroska-silent-h265-cut");
    let dir = &fixture.0;
    let params = "log-level=none:pools=1:open-gop=1:keyint=30:bframes=3";
    let coded = ["-c:v", "libx265", "-x265-params", params];
    source(dir, "whole.mp4", "30", 120, &[], &coded);
    for start in ["1.0", "1.7"] {
        let copy = ["-ss", start, "-i", "whole.mp4", "-an", "-c", "copy"];
        ffmpeg(&[&copy[..], &["cut.mkv"]].concat(), dir);
        let times = ["-show_entries", "packet=pts", "-of", "csv=p=0", "cut.mkv"];
        // ffprobe shows no time for a packet before 0.
        assert!(probe(dir, &times).contains("N/A"), "{start}");
        compare(dir, &[], "cut.mkv", &[]);
        compare(dir, &["-ss", "0.3"], "cut.mkv", &[]);
        compare(dir, &[], "cut.mkv", &["-r", "25"]);
        compare_in(dir, &[], "cut.mkv", &[], "m3u8");
        refused(dir, "cut.mkv", &["-fps_mode", "cfr"], "mode.mp4");
    }
}
