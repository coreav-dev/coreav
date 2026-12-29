//! Raw PCM to MP3 on standard output: the pinned FFmpeg's bytes, each frame
//! as soon as it is encoded, and a pipe that no refused command has read.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const NONE: &str = "/nonexistent/no-whole-command-fallback";

/// `count` samples of a tone under noise, loud enough to reach full scale.
fn pcm(count: usize) -> Vec<u8> {
    let mut noise = 1u32;
    (0..count)
        .flat_map(|at| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let tone = (at as f64 * 0.05).sin() * 30_000.0;
            let sample = tone + f64::from(noise >> 16) / 8.0 - 4_096.0;
            (sample as i16).to_le_bytes()
        })
        .collect()
}

fn coreav(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .arg("ffmpeg")
        .args(args)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_FALLBACK", NONE)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs `command` with `input` on its standard input.
fn run(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    std::thread::scope(|scope| {
        // A command that refuses closes the pipe before it is all written.
        scope.spawn(move || drop(stdin.write_all(input)));
        child.wait_with_output().unwrap()
    })
}

fn oracle(args: &[&str], input: &[u8]) -> Output {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command
        .args(["-v", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run(&mut command, input)
}

fn line<'a>(rate: &'a str, channels: &'a str, input: &'a str, options: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["-ac", channels, "-ar", rate, "-f", "s16le", "-i", input];
    args.extend(options);
    args.extend(["-f", "mp3", "-"]);
    args
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("coreav-mp3-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn piped_pcm_to_mp3_matches_the_oracle() {
    let long = pcm(96_000);
    let mut cases = Vec::new();
    for (rate, frame) in [
        ("8000", 576),
        ("11025", 576),
        ("12000", 576),
        ("16000", 576),
        ("22050", 576),
        ("24000", 576),
        ("32000", 1152),
        ("44100", 1152),
        ("48000", 1152),
    ] {
        // Whole frames, the lengths around them that other outputs pad
        // differently, and inputs that end inside a sample.
        for (channels, bytes) in [
            ("1", 2 * frame),
            ("1", 2 * (3 * frame + 1)),
            ("2", 4 * (2 * frame + 46)),
            ("2", 4 * (2 * frame + 47) + 3),
            ("1", 2 * (5 * frame - 7) + 1),
        ] {
            cases.push((rate, channels, bytes, vec!["-c:a", "libmp3lame"]));
        }
    }
    for options in [
        vec![],
        vec!["-b:a", "128k", "-c:a", "libmp3lame"],
        vec!["-b:a", "100k"],
        vec!["-q:a", "3"],
        vec!["-q:a", "0", "-b:a", "64k", "-vn"],
        vec!["-ar", "48000", "-ac", "2", "-map_metadata", "-1"],
    ] {
        cases.push(("48000", "2", long.len(), options));
    }
    // Nothing at all, and one sample.
    cases.push(("48000", "1", 0, vec![]));
    cases.push(("48000", "1", 2, vec![]));
    let mut differ = Vec::new();
    for (rate, channels, bytes, options) in cases {
        let args = line(rate, channels, "pipe:0", &options);
        let expected = oracle(&args, &long[..bytes]);
        let result = run(&mut coreav(&args), &long[..bytes]);
        assert!(expected.status.success(), "{args:?}: {expected:?}");
        if !result.status.success() || result.stdout != expected.stdout {
            differ.push((args.join(" "), bytes, result.status, result.stdout.len()));
        }
    }
    assert!(differ.is_empty(), "{differ:#?}");

    let scratch = Scratch::new("file");
    let file = scratch.0.join("in.raw");
    std::fs::write(&file, &long).unwrap();
    let piped = run(&mut coreav(&line("44100", "2", "-", &[])), &long);
    let read = run(
        &mut coreav(&line("44100", "2", file.to_str().unwrap(), &[])),
        &[],
    );
    assert!(read.status.success(), "{read:?}");
    assert!(read.stdout == piped.stdout);
}

#[test]
fn pcm_without_one_whole_sample_fails_as_the_oracle_does() {
    let args = line("48000", "2", "pipe:0", &[]);
    let expected = oracle(&args, &[1, 2, 3]);
    let result = run(&mut coreav(&args), &[1, 2, 3]);
    assert!(!expected.status.success());
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert_eq!(result.stdout, expected.stdout);
}

/// What `child` writes, as it arrives.
fn received(child: &mut Child) -> mpsc::Receiver<Vec<u8>> {
    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count) = stdout.read(&mut buffer)
            && count > 0
            && sender.send(buffer[..count].to_vec()).is_ok()
        {}
    });
    receiver
}

#[test]
fn mp3_frames_arrive_while_the_input_is_still_open() {
    let samples = pcm(48_000);
    let args = line("48000", "1", "pipe:0", &["-b:a", "128k"]);
    let mut child = coreav(&args).spawn().unwrap();
    let output = received(&mut child);
    let mut stdin = child.stdin.take().unwrap();
    let mut written = Vec::new();
    // The frames the pinned FFmpeg has written once it got half a second, and
    // then a second: the encoder and its reader hold back the rest. The first
    // part ends inside a sample.
    for (part, frames) in samples.chunks(48_001).zip([13, 35]) {
        stdin.write_all(part).unwrap();
        while written.len() < 44 + frames * 384 {
            match output.recv_timeout(Duration::from_secs(60)) {
                Ok(bytes) => written.extend(bytes),
                Err(error) => {
                    child.kill().unwrap();
                    panic!("{error} after {} bytes", written.len());
                }
            }
        }
    }
    drop(stdin);
    written.extend(output.iter().flatten());
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(written == oracle(&args, &samples).stdout);
}

/// FFmpeg ends its input at the signal too, but only once the pipe gives more
/// or ends.
#[test]
fn a_signal_ends_the_input_and_keeps_what_was_read() {
    let samples = pcm(48_001);
    let args = line("48000", "1", "pipe:0", &["-b:a", "128k"]);
    let expected = oracle(&args, &samples).stdout;
    // To the command alone, and to its group, as a terminal does.
    for (signal, group) in [("INT", ""), ("INT", "-"), ("TERM", ""), ("TERM", "-")] {
        let mut child = coreav(&args).process_group(0).spawn().unwrap();
        let output = received(&mut child);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&samples).unwrap();
        let mut written = Vec::new();
        while written.len() < 44 + 35 * 384 {
            written.extend(output.recv_timeout(Duration::from_secs(60)).unwrap());
        }
        std::thread::sleep(Duration::from_millis(200));
        let target = format!("{group}{}", child.id());
        let sent = Command::new("kill")
            .args(["-s", signal, "--", &target])
            .status()
            .unwrap();
        assert!(sent.success());
        written.extend(output.iter().flatten());
        let result = child.wait_with_output().unwrap();
        drop(stdin);
        assert_eq!(result.status.code(), Some(255), "{target}: {result:?}");
        assert!(written == expected, "{target}: {}", written.len());
    }
}

/// The input has ended, and the rest of the output waits for its reader.
#[test]
fn a_signal_after_the_end_of_the_input_has_the_same_exit_status() {
    let samples = pcm(200_000);
    let args = line("48000", "1", "pipe:0", &["-b:a", "320k"]);
    let expected = oracle(&args, &samples).stdout;
    for signal in ["INT", "TERM"] {
        let mut child = coreav(&args).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&samples).unwrap();
        drop(stdin);
        std::thread::sleep(Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_none());
        let sent = Command::new("kill")
            .args(["-s", signal, &child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        std::thread::sleep(Duration::from_millis(200));
        let result = child.wait_with_output().unwrap();
        assert_eq!(result.status.code(), Some(255), "{signal}");
        assert!(
            result.stdout == expected,
            "{signal}: {}",
            result.stdout.len()
        );
    }
}

/// Two blocks have been read but not sent to the encoder while the output
/// waits for its reader. The second signal belongs to the first.
#[test]
fn a_signal_keeps_every_block_read_while_the_output_waits() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    /// The most that a pipe holds.
    const PIPE: usize = 65_536;
    let args = line("48000", "1", "pipe:0", &["-b:a", "128k"]);
    let mut child = coreav(&args).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&sent);
    let writer = std::thread::spawn(move || {
        while stdin.write_all(&[0; 4096]).is_ok() {
            count.fetch_add(4096, Ordering::SeqCst);
        }
    });
    let mut before = 0;
    let begun = Instant::now();
    let written = loop {
        std::thread::sleep(Duration::from_secs(1));
        assert!(begun.elapsed() < Duration::from_secs(120));
        assert_eq!(child.try_wait().unwrap(), None);
        let now = sent.load(Ordering::SeqCst);
        if now > PIPE && now == before {
            break now;
        }
        before = now;
    };
    for _ in 0..2 {
        let kill = Command::new("kill")
            .args(["-s", "INT", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(kill.success());
        std::thread::sleep(Duration::from_millis(100));
    }
    let result = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert_eq!(result.status.code(), Some(255), "{:?}", result.status);
    let read = written - PIPE;
    let frames = (result.stdout.len() - 44) / 384;
    assert!(frames > read.div_ceil(2 * 1152), "{frames} of {read} bytes");
}

#[test]
fn a_refused_command_leaves_the_pipe_to_the_fallback() {
    let scratch = Scratch::new("refused");
    let fallback = scratch.script("ffmpeg", "cat");
    let without = scratch.script(
        "without",
        "echo \"Unknown encoder 'libmp3lame'\" >&2; exit 1",
    );
    let samples = pcm(100_000);
    let refused: [(&[&str], Option<&Path>); 10] = [
        (&["-ar", "44100"], None),
        (&["-ac", "2"], None),
        (&["-t", "1"], None),
        (&["-ss", "1"], None),
        (&["-map", "0:a"], None),
        (&["-c:a", "copy"], None),
        (&["-q:a", "10"], None),
        (&["-b:a", "400k"], None),
        (&[], Some(&without)),
        (&[], Some(Path::new(NONE))),
    ];
    for (options, encoder) in refused {
        let args = line("48000", "1", "pipe:0", options);
        let mut command = coreav(&args);
        command.env("COREAV_FALLBACK", &fallback);
        if let Some(encoder) = encoder {
            command.env("COREAV_FFMPEG", encoder);
            command.env("PATH", "/usr/bin:/bin");
        }
        let result = run(&mut command, &samples);
        assert!(result.status.success(), "{args:?} {encoder:?}: {result:?}");
        assert!(result.stdout == samples, "{args:?} {encoder:?}");
    }
    let args = line("48000", "1", "pipe:0", &[]);
    let mut command = coreav(&args);
    command
        .env("COREAV_FALLBACK", &fallback)
        .env("COREAV_STRICT_SAFE", "1");
    let result = run(&mut command, &samples);
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    assert!(result.stdout.is_empty());
}

#[test]
fn an_encoder_that_fails_after_the_input_started_is_an_error() {
    let scratch = Scratch::new("failing");
    let fallback = scratch.script("ffmpeg", "cat");
    // The first run, without input, finds the encoder.
    let encoder = scratch.script(
        "encoder",
        "printf 'ID3\\004\\000\\000\\000\\000\\000\\000'\ntest -z \"$(head -c 1 | od -An -tx1)\"",
    );
    // It fails while there is more to write, and once all is written.
    for count in [100_000, 1] {
        let mut command = coreav(&line("48000", "1", "pipe:0", &[]));
        command
            .env("COREAV_FFMPEG", &encoder)
            .env("COREAV_FALLBACK", &fallback);
        let result = run(&mut command, &pcm(count));
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty(), "{result:?}");
        let message = String::from_utf8(result.stderr).unwrap();
        assert!(message.contains("MP3 encoder"), "{message}");
    }
}

#[test]
fn an_encoder_that_ends_ends_the_command_while_the_input_is_open() {
    let scratch = Scratch::new("ended");
    let encoder = scratch.script(
        "encoder",
        "printf 'ID3\\004\\000\\000\\000\\000\\000\\000'\ntest -z \"$(head -c 1 | od -An -tx1)\"",
    );
    let mut command = coreav(&line("48000", "1", "pipe:0", &[]));
    let mut child = command.env("COREAV_FFMPEG", &encoder).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&pcm(1)).unwrap();
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("still waiting for input");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = child.wait_with_output().unwrap();
    drop(stdin);
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let message = String::from_utf8(result.stderr).unwrap();
    assert!(message.contains("MP3 encoder"), "{message}");
}

#[test]
fn a_closed_reader_of_mp3_output_ends_it_quietly() {
    const NAME: &str = "a_closed_reader_of_mp3_output_ends_it_quietly";
    const PROBE: &str = "COREAV_MP3_CLOSED_READER_PROBE";
    // A process another test starts meanwhile could inherit the pipe's
    // reading end, so the check runs in a test process of its own.
    if std::env::var_os(PROBE).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--color", "never", "--test-threads=1"])
            .env(PROBE, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&result.stdout).into_owned();
        assert!(
            result.status.success() && text.contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let mut child = coreav(&line("48000", "1", "pipe:0", &[])).spawn().unwrap();
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(&pcm(200_000));
    drop(stdin);
    let closed = child.wait_with_output().unwrap();
    assert_eq!(closed.status.code(), Some(141), "{closed:?}");
    assert!(closed.stderr.is_empty(), "{closed:?}");
}

#[test]
fn a_live_encoder_has_the_limits_of_others_and_a_day_of_processor_time() {
    let scratch = Scratch::new("limits");
    // The first run, without input, finds the encoder.
    let encoder = scratch.script(
        "encoder",
        "if test -z \"$(head -c 1 | od -An -tx1)\"; then\n\
         printf 'ID3\\004\\000\\000\\000\\000\\000\\000'; exit 0\nfi\n\
         echo \"limits $(ulimit -Ht) $(ulimit -Hf) $(ulimit -Hc) $(ulimit -Hn) $(ulimit -Hv) .\" >&2; exit 1",
    );
    let source = scratch.0.join("in.m4a");
    let source = source.to_str().unwrap();
    let made = oracle(
        &[
            "-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "-", "-c:a", "aac", source,
        ],
        &pcm(48_000),
    );
    assert!(made.status.success(), "{made:?}");
    let file = scratch.0.join("out.mp3");
    let to_file = ["-i", source, "-c:a", "libmp3lame", file.to_str().unwrap()];
    for (args, live) in [
        (line("48000", "1", "pipe:0", &[]), true),
        (to_file.to_vec(), false),
    ] {
        let result = run(coreav(&args).env("COREAV_FFMPEG", &encoder), &pcm(1000));
        let message = String::from_utf8(result.stderr).unwrap();
        let limits = message
            .split("limits ")
            .nth(1)
            .unwrap_or_else(|| panic!("{message}"));
        let limits: Vec<_> = limits.split(' ').take(5).collect();
        let [cpu, file, core, files, memory] = limits[..] else {
            panic!("{message}");
        };
        assert_ne!(cpu, "unlimited", "{message}");
        // Another encode's is what is left of its deadline on every processor.
        assert_eq!(cpu == "86400", live, "{message}");
        assert_eq!([file, core, files], ["0", "0", "64"], "{message}");
        if cfg!(target_os = "linux") {
            assert_ne!(memory, "unlimited", "{message}");
        }
    }
}
