//! Encoded MP4 outputs of `coreav ffmpeg` beside the pinned FFmpeg's: the
//! two runs, and what their comparison sees.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use super::{bounded, test_oracle};

/// Far above what any command here takes: one that reaches it has stopped.
const LIMIT: Duration = Duration::from_secs(60);

/// A directory of one test's own, removed with it.
pub struct Fixture(pub PathBuf);

impl Fixture {
    pub fn new(name: &str) -> Self {
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

pub fn success(result: Output) -> Vec<u8> {
    assert!(result.status.success(), "{result:?}");
    result.stdout
}

pub fn policy() -> impl Iterator<Item = &'static str> {
    include_str!("../../../../scripts/oracle-audio-args.txt").split_whitespace()
}

/// Runs `command`, killing it after `limit` and naming it in the error.
fn bounded(command: &mut Command, limit: Duration) -> io::Result<Output> {
    bounded::output(command, None, limit)
        .map_err(|error| io::Error::new(error.kind(), format!("{command:?}: {error}")))
}

/// Runs an FFmpeg encode, again if it stops: FFmpeg 9.0.2 sometimes never
/// ends a short encode with `-t`, every one of its threads waiting for
/// another. Any other failure, and a third stop, is the caller's.
fn reference(command: &mut Command, limit: Duration) -> io::Result<Output> {
    for _ in 0..2 {
        match bounded(command, limit) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                eprintln!("FFmpeg stopped, running it again: {error}");
            }
            result => return result,
        }
    }
    bounded(command, limit)
}

pub fn ffmpeg(args: &[&str], dir: &Path) {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command
        .args(["-nostdin", "-v", "error", "-y"])
        .args(policy())
        .args(args)
        .current_dir(dir);
    success(reference(&mut command, LIMIT).unwrap());
}

/// CoreAV with the pinned FFmpeg's libx264 as its H.264 encoder program,
/// the encoder the compared outputs come from: the x264 program's MB-tree
/// can code a short stream's frames differently. `input` are the options
/// before `-i`.
pub fn native(dir: &Path, input: &[&str], source: &str, options: &[&str], output: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y"])
        .args(input)
        .args(["-i", source])
        .args(options)
        .arg(output)
        .current_dir(dir)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    bounded(&mut command, LIMIT).unwrap()
}

pub fn probe(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error"])
            .args(policy())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    ))
    .unwrap()
}

/// The movie's timing as stated in its boxes: the movie and track
/// durations and every edit, in seconds (exact fractions), and each edit's
/// media time in seconds of its track's media.
pub fn movie_timing(path: &Path) -> Vec<String> {
    fn boxes(mut bytes: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut found = Vec::new();
        while bytes.len() >= 8 {
            let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
            assert!(size >= 8 && size <= bytes.len());
            found.push((bytes[4..8].try_into().unwrap(), &bytes[8..size]));
            bytes = &bytes[size..];
        }
        found
    }
    fn child<'a>(bytes: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        boxes(bytes)
            .into_iter()
            .find(|(k, _)| k == kind)
            .map(|(_, b)| b)
    }
    fn word(bytes: &[u8], at: usize) -> u64 {
        u64::from(u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()))
    }
    fn fraction(num: i64, den: u64) -> String {
        let (mut a, mut b) = (num.unsigned_abs(), den);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let g = a.max(1);
        format!("{}/{}", num / g as i64, den / g)
    }
    let file = std::fs::read(path).unwrap();
    let moov = child(&file, b"moov").unwrap();
    let mvhd = child(moov, b"mvhd").unwrap();
    assert_eq!(mvhd[0], 0);
    let scale = word(mvhd, 12);
    let mut timing = vec![format!("movie {}", fraction(word(mvhd, 16) as i64, scale))];
    for (kind, trak) in boxes(moov) {
        if &kind != b"trak" {
            continue;
        }
        let tkhd = child(trak, b"tkhd").unwrap();
        let mdhd = child(child(trak, b"mdia").unwrap(), b"mdhd").unwrap();
        assert_eq!((tkhd[0], mdhd[0]), (0, 0));
        let media = word(mdhd, 12);
        timing.push(format!("track {}", fraction(word(tkhd, 20) as i64, scale)));
        if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
            assert_eq!(elst[0], 0);
            for entry in 0..word(elst, 4) as usize {
                let at = 8 + 12 * entry;
                let start = i64::from(word(elst, at + 4) as u32 as i32);
                timing.push(format!(
                    "edit {} from {}",
                    fraction(word(elst, at) as i64, scale),
                    if start < 0 {
                        "empty".into()
                    } else {
                        fraction(start, media)
                    }
                ));
            }
        }
    }
    timing
}

/// What the comparison sees of an output: every stream's declared counts
/// and durations, the movie's stated timing, the decoded video frames with
/// their times, and every stream's packet times in order (not how the
/// streams interleave in the file). The audio samples themselves are
/// left out because the encoder's input is CoreAV's AAC decode, which is
/// not bit-exact with FFmpeg's.
pub fn observed(dir: &Path, output: &str) -> (String, Vec<String>, String, String) {
    let streams = probe(
        dir,
        &[
            "-show_entries",
            "stream=index,codec_type,codec_name,nb_frames,start_pts,duration_ts:format=duration",
            "-of",
            "json",
            output,
        ],
    );
    let packets = probe(
        dir,
        &[
            "-show_entries",
            "packet=stream_index,pts,dts,duration",
            "-of",
            "csv=p=0",
            output,
        ],
    );
    let mut packets: Vec<&str> = packets.lines().collect();
    packets.sort_by_key(|line| line.split(',').next().unwrap_or_default().to_owned());
    let packets = packets.join("\n");
    let video = if streams.contains("\"video\"") {
        framemd5(dir, output)
    } else {
        String::new()
    };
    (streams, movie_timing(&dir.join(output)), video, packets)
}

fn framemd5(dir: &Path, output: &str) -> String {
    let decoded = success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error"])
            .args(policy())
            .args(["-i", output, "-map", "0:v", "-f", "framemd5", "-"])
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    String::from_utf8(decoded)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_encode_that_stops_runs_again() {
        let fixture = Fixture::new("reference-stops");
        let run = |script: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]).current_dir(&fixture.0);
            reference(&mut command, Duration::from_secs(2))
        };
        let once = run("test -e ran && exit 7; touch ran; sleep 600").unwrap();
        assert_eq!(once.status.code(), Some(7), "{once:?}");
        let always = run("echo >> runs; sleep 600").unwrap_err();
        assert_eq!(always.kind(), io::ErrorKind::TimedOut);
        assert!(always.to_string().contains("sleep 600"), "{always}");
        let runs = std::fs::read(fixture.0.join("runs")).unwrap();
        assert_eq!(runs, b"\n\n\n");
    }
}
