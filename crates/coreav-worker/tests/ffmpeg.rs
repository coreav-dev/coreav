//! The FFmpeg fallback through the worker, shared memory and pipe, against
//! FFmpeg reading the file itself. Needs `ffmpeg` (with libx264) on `PATH`
//! and the `ffmpeg` feature; ignored by default.
// Test-only sources outside `#[test]` functions.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#![cfg(feature = "ffmpeg")]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::Command;

use coreav_decode::{Codec, CodecConfig, ConfigKind, Decoder, Limits, Packet, StreamConfig};
use coreav_frame::Pixels;
use coreav_isobmff::{Allowlist, Budget, FileSource, Source, probe};
use coreav_worker::{SandboxedDecoder, TransferMode, WorkerBackend, WorkerCommand, WorkerOptions};

fn ffmpeg() -> PathBuf {
    test_oracle::require().ffmpeg().to_path_buf()
}

fn reference(file: &Path) -> Vec<u8> {
    let out = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ignore_editlist",
            "1",
            "-i",
        ])
        .arg(file)
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .expect("ffmpeg runs");
    assert!(out.status.success());
    out.stdout
}

fn decode(file: &Path, transfer: TransferMode, lend_frames: bool) -> Vec<u8> {
    let mut source = FileSource::open(file).expect("open");
    let movie = probe(&mut source, &Default::default(), &Allowlist::default()).expect("probe");
    let track = movie.tracks.first().expect("track");
    let stream = StreamConfig {
        config: track
            .description
            .codec_config
            .as_ref()
            .map(|c| CodecConfig {
                kind: ConfigKind::Avcc,
                data: c.data.clone(),
            }),
        width: track.description.width.map(u32::from),
        height: track.description.height.map(u32::from),
        ..StreamConfig::new(Codec::H264)
    };
    let options = WorkerOptions {
        transfer,
        lend_frames,
        ffmpeg: Some(ffmpeg()),
        ..WorkerOptions::new(WorkerCommand {
            program: env!("CARGO_BIN_EXE_coreav-worker").into(),
            args: Vec::new(),
        })
    };
    let mut decoder =
        SandboxedDecoder::open(&options, WorkerBackend::Ffmpeg, &stream, &Limits::default())
            .expect("open");
    assert!(decoder.info().fell_back());
    let mut budget = Budget::new(&Default::default());
    let packets: Vec<_> = movie
        .packets(0, &mut source, &Default::default(), &mut budget)
        .expect("packets")
        .collect::<Result<_, _>>()
        .expect("packet list");
    let mut out = Vec::new();
    let take = |d: &mut SandboxedDecoder, out: &mut Vec<u8>| {
        while let Some(frame) = d.receive_frame().expect("receive") {
            assert_eq!(
                matches!(frame.pixels, Pixels::Shared(_)),
                cfg!(target_os = "linux") && lend_frames && transfer == TransferMode::Shared,
            );
            frame
                .to_cpu()
                .expect("cpu")
                .write_packed(out)
                .expect("packed");
        }
    };
    for p in &packets {
        let mut data = vec![0u8; p.size as usize];
        source.read_exact_at(p.offset, &mut data).expect("read");
        decoder
            .send_packet(&Packet {
                data: &data,
                pts: Some(p.cts),
                dts: Some(p.dts),
                keyframe: p.keyframe,
                discard: false,
            })
            .expect("send");
        take(&mut decoder, &mut out);
    }
    decoder.send_eof().expect("eof");
    take(&mut decoder, &mut out);
    out
}

#[test]
#[ignore = "needs ffmpeg"]
fn fallback_through_the_worker_matches_ffmpeg() {
    let dir = std::env::temp_dir().join(format!("coreav-worker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("b.mp4");
    let status = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .args([
            "testsrc2=size=320x240:rate=25",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-bf",
            "2",
        ])
        .arg(&file)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let expected = reference(&file);
    for (transfer, lend) in [
        (TransferMode::Shared, false),
        (TransferMode::Shared, true),
        (TransferMode::Pipe, false),
    ] {
        let ours = decode(&file, transfer, lend);
        assert_eq!(ours.len(), expected.len(), "{transfer:?} {lend}");
        assert!(ours == expected, "{transfer:?} {lend}: frames differ");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every packet first, then the end, then frames received slowly: the
/// worker's queues fill and FFmpeg waits on its output while the end of
/// its input is still being written. Before the backpressure fix this hung
/// (`docs/design/decode.md`, "Threads and backpressure").
#[test]
#[ignore = "needs ffmpeg"]
fn slow_consumer_after_the_end_of_input() {
    let dir = std::env::temp_dir().join(format!("coreav-worker-slow-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("big.mp4");
    let status = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .args([
            "testsrc2=size=1280x720:rate=25",
            "-t",
            "3",
            "-c:v",
            "libx264",
            "-bf",
            "2",
        ])
        .arg(&file)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let mut source = FileSource::open(&file).expect("open");
    let movie = probe(&mut source, &Default::default(), &Allowlist::default()).expect("probe");
    let track = movie.tracks.first().expect("track");
    let stream = StreamConfig {
        config: track
            .description
            .codec_config
            .as_ref()
            .map(|c| CodecConfig {
                kind: ConfigKind::Avcc,
                data: c.data.clone(),
            }),
        width: track.description.width.map(u32::from),
        height: track.description.height.map(u32::from),
        ..StreamConfig::new(Codec::H264)
    };
    let options = WorkerOptions {
        ffmpeg: Some(ffmpeg()),
        ..WorkerOptions::new(WorkerCommand {
            program: env!("CARGO_BIN_EXE_coreav-worker").into(),
            args: Vec::new(),
        })
    };
    let limits = Limits {
        timeout: std::time::Duration::from_secs(60),
        ..Limits::default()
    };
    let mut decoder =
        SandboxedDecoder::open(&options, WorkerBackend::Ffmpeg, &stream, &limits).expect("open");
    let mut budget = Budget::new(&Default::default());
    let packets: Vec<_> = movie
        .packets(0, &mut source, &Default::default(), &mut budget)
        .expect("packets")
        .collect::<Result<_, _>>()
        .expect("packet list");
    for p in &packets {
        let mut data = vec![0u8; p.size as usize];
        source.read_exact_at(p.offset, &mut data).expect("read");
        decoder
            .send_packet(&Packet {
                data: &data,
                pts: Some(p.cts),
                dts: Some(p.dts),
                keyframe: p.keyframe,
                discard: false,
            })
            .expect("send");
    }
    decoder.send_eof().expect("eof");
    let mut frames = 0;
    while let Some(_frame) = decoder.receive_frame().expect("receive") {
        frames += 1;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(frames, packets.len());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every packet, then frames waited for without another packet or the
/// end: the frames FFmpeg decodes meanwhile reach the parent, as a caller
/// that paces its packets on the frames it gets needs. Before the worker
/// handed frames on while idle they waited for the next message, and such
/// a caller stalled.
#[test]
#[ignore = "needs ffmpeg"]
fn frames_come_while_no_packet_does() {
    let dir = std::env::temp_dir().join(format!("coreav-worker-idle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("idle.mp4");
    let status = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .args([
            "testsrc2=size=640x360:rate=25",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-bf",
            "2",
        ])
        .arg(&file)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let mut source = FileSource::open(&file).expect("open");
    let movie = probe(&mut source, &Default::default(), &Allowlist::default()).expect("probe");
    let track = movie.tracks.first().expect("track");
    let stream = StreamConfig {
        config: track
            .description
            .codec_config
            .as_ref()
            .map(|c| CodecConfig {
                kind: ConfigKind::Avcc,
                data: c.data.clone(),
            }),
        width: track.description.width.map(u32::from),
        height: track.description.height.map(u32::from),
        ..StreamConfig::new(Codec::H264)
    };
    let options = WorkerOptions {
        ffmpeg: Some(ffmpeg()),
        threads: 1,
        ..WorkerOptions::new(WorkerCommand {
            program: env!("CARGO_BIN_EXE_coreav-worker").into(),
            args: Vec::new(),
        })
    };
    let limits = Limits {
        timeout: std::time::Duration::from_secs(60),
        ..Limits::default()
    };
    let mut decoder =
        SandboxedDecoder::open(&options, WorkerBackend::Ffmpeg, &stream, &limits).expect("open");
    let mut budget = Budget::new(&Default::default());
    let packets: Vec<_> = movie
        .packets(0, &mut source, &Default::default(), &mut budget)
        .expect("packets")
        .collect::<Result<_, _>>()
        .expect("packet list");
    for p in &packets {
        let mut data = vec![0u8; p.size as usize];
        source.read_exact_at(p.offset, &mut data).expect("read");
        decoder
            .send_packet(&Packet {
                data: &data,
                pts: Some(p.cts),
                dts: Some(p.dts),
                keyframe: p.keyframe,
                discard: false,
            })
            .expect("send");
    }
    // FFmpeg holds back a few frames (its reordering) until the end; every
    // other frame comes without another message from the parent.
    let wanted = packets.len() - 8;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut frames = 0;
    while frames < wanted && std::time::Instant::now() < until {
        match decoder.receive_frame().expect("receive") {
            Some(_) => frames += 1,
            None => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    assert!(frames >= wanted, "{frames} of {} frames", packets.len());
    decoder.send_eof().expect("eof");
    while decoder.receive_frame().expect("receive").is_some() {
        frames += 1;
    }
    assert_eq!(frames, packets.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs ffmpeg"]
fn packets_past_the_pending_limit_fail_with_limit() {
    // Packets the worker has not handed to the decoder are capped by
    // `max_pending_bytes`; past it the session ends with `Limit`, not a
    // generic backend error. One slot, and every packet sent before any
    // frame is received, so that when the cap is passed the worker is
    // waiting for the slot back: acknowledgements must keep reaching it.
    let dir = std::env::temp_dir().join(format!("coreav-cap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("c.mp4");
    let status = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .args([
            "testsrc2=size=320x240:rate=25",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-bf",
            "0",
        ])
        .arg(&file)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let mut source = FileSource::open(&file).expect("open");
    let movie = probe(&mut source, &Default::default(), &Allowlist::default()).expect("probe");
    let track = movie.tracks.first().expect("track");
    let stream = StreamConfig {
        config: track
            .description
            .codec_config
            .as_ref()
            .map(|c| CodecConfig {
                kind: ConfigKind::Avcc,
                data: c.data.clone(),
            }),
        width: track.description.width.map(u32::from),
        height: track.description.height.map(u32::from),
        ..StreamConfig::new(Codec::H264)
    };
    let mut budget = Budget::new(&Default::default());
    let packets: Vec<_> = movie
        .packets(0, &mut source, &Default::default(), &mut budget)
        .expect("packets")
        .collect::<Result<_, _>>()
        .expect("packet list");
    // The first packets decode into more frames than the slot and the
    // parent's queue hold, so the worker ends up waiting for the slot; the
    // rest then pass the cap.
    const FIRST: usize = 30;
    let rest: u64 = packets.iter().skip(FIRST).map(|p| u64::from(p.size)).sum();
    let options = WorkerOptions {
        slots: 1,
        ffmpeg: Some(ffmpeg()),
        ..WorkerOptions::new(WorkerCommand {
            program: env!("CARGO_BIN_EXE_coreav-worker").into(),
            args: Vec::new(),
        })
    };
    let limits = Limits {
        max_pending_bytes: rest / 2,
        timeout: std::time::Duration::from_secs(20),
        ..Limits::default()
    };
    let mut decoder =
        SandboxedDecoder::open(&options, WorkerBackend::Ffmpeg, &stream, &limits).expect("open");
    let mut kind = None;
    for (i, p) in packets.iter().enumerate() {
        if i == FIRST {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let mut data = vec![0u8; p.size as usize];
        source.read_exact_at(p.offset, &mut data).expect("read");
        let sent = decoder.send_packet(&Packet {
            data: &data,
            pts: Some(p.cts),
            dts: Some(p.dts),
            keyframe: p.keyframe,
            discard: false,
        });
        if let Err(e) = sent {
            kind = Some(e.kind);
            break;
        }
    }
    if kind.is_none() {
        kind = decoder.send_eof().err().map(|e| e.kind);
    }
    while kind.is_none() {
        match decoder.receive_frame() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => kind = Some(e.kind),
        }
    }
    assert_eq!(kind, Some(coreav_decode::ErrorKind::Limit));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs ffmpeg"]
fn running_into_the_memory_limit_fails_with_limit() {
    // 4K ProRes 4444 (about 66 MB a frame) with no declared size, so that
    // nothing is fitted before FFmpeg starts, and one decoder thread: the
    // frame buffers, not the host's CPU count, run into a 512 MiB budget,
    // and the session ends with `Limit`, not a backend fault.
    let dir = std::env::temp_dir().join(format!("coreav-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("m.mov");
    let status = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .args([
            "testsrc2=size=3840x2160:rate=25",
            "-t",
            "0.4",
            "-c:v",
            "prores_ks",
            "-profile:v",
            "4444",
            "-pix_fmt",
            "yuva444p10le",
        ])
        .arg(&file)
        .status()
        .expect("ffmpeg");
    assert!(status.success());
    let mut source = FileSource::open(&file).expect("open");
    let movie = probe(&mut source, &Default::default(), &Allowlist::default()).expect("probe");
    let stream = StreamConfig::new(Codec::ProRes);
    let mut budget = Budget::new(&Default::default());
    let packets: Vec<_> = movie
        .packets(0, &mut source, &Default::default(), &mut budget)
        .expect("packets")
        .collect::<Result<_, _>>()
        .expect("packet list");
    let options = WorkerOptions {
        ffmpeg: Some(ffmpeg()),
        threads: 1,
        ..WorkerOptions::new(WorkerCommand {
            program: env!("CARGO_BIN_EXE_coreav-worker").into(),
            args: Vec::new(),
        })
    };
    let limits = Limits {
        max_memory_bytes: 512 << 20,
        timeout: std::time::Duration::from_secs(30),
        ..Limits::default()
    };
    let started = std::time::Instant::now();
    let mut kind = None;
    match SandboxedDecoder::open(&options, WorkerBackend::Ffmpeg, &stream, &limits) {
        Err(e) => kind = Some(e.kind),
        Ok(mut decoder) => {
            for p in &packets {
                let mut data = vec![0u8; p.size as usize];
                source.read_exact_at(p.offset, &mut data).expect("read");
                let sent = decoder.send_packet(&Packet {
                    data: &data,
                    pts: Some(p.cts),
                    dts: Some(p.dts),
                    keyframe: p.keyframe,
                    discard: false,
                });
                if let Err(e) = sent {
                    kind = Some(e.kind);
                    break;
                }
                while kind.is_none() {
                    match decoder.receive_frame() {
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(e) => kind = Some(e.kind),
                    }
                }
                if kind.is_some() {
                    break;
                }
            }
            if kind.is_none() {
                kind = decoder.send_eof().err().map(|e| e.kind);
            }
            while kind.is_none() {
                match decoder.receive_frame() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => kind = Some(e.kind),
                }
            }
        }
    }
    assert_eq!(kind, Some(coreav_decode::ErrorKind::Limit));
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A worker that hosts an FFmpeg which answers nothing, started as another
/// program could start it, and the processes around it.
#[cfg(unix)]
struct Started {
    worker: std::process::Child,
    sibling: std::process::Child,
    /// The process id of the worker's FFmpeg.
    backend: String,
    dir: PathBuf,
}

#[cfg(unix)]
impl Started {
    /// Starts the worker in one process group with a process that it did not
    /// start. `worker_leads` says which of the two leads the group, `marked`
    /// whether the worker is told that the group was made for it.
    fn new(name: &str, worker_leads: bool, marked: bool) -> Self {
        use coreav_worker::protocol::{Incoming, Open, ParentMessage, Transfer, read_message};
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!("coreav-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        // Written by a child, because a program that this process holds open
        // for writing while another test forks fails to start with ETXTBSY.
        let idle = dir.join("ffmpeg");
        // It ends at once if it inherits what the worker is told.
        let script = r#"
            printf '#!/bin/sh\n[ -z "$COREAV_WORKER_OWN_GROUP" ] && exec /bin/sleep 120\n' > "$1"
            chmod 755 "$1""#;
        let written = Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(&idle)
            .status()
            .expect("sh");
        assert!(written.success());
        let group = |of: Option<&std::process::Child>| of.map_or(0, |c| c.id() as i32);
        let sibling = |of: Option<&std::process::Child>| {
            Command::new("/bin/sleep")
                .arg("120")
                .process_group(group(of))
                .spawn()
                .expect("sleep")
        };
        let first = (!worker_leads).then(|| sibling(None));
        let mut worker = Command::new(env!("CARGO_BIN_EXE_coreav-worker"))
            .envs(marked.then_some(("COREAV_WORKER_OWN_GROUP", "1")))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(group(first.as_ref()))
            .spawn()
            .expect("worker");
        let sibling = first.unwrap_or_else(|| sibling(Some(&worker)));
        let open = ParentMessage::Open(Box::new(Open {
            backend: WorkerBackend::Ffmpeg,
            stream: StreamConfig {
                width: Some(64),
                height: Some(48),
                ..StreamConfig::new(Codec::Vp8)
            },
            limits: Limits::default(),
            transfer: Transfer::Pipe,
            sandbox: coreav_worker::SandboxLimits {
                address_space: None,
                cpu_seconds: None,
                open_files: None,
            },
            ffmpeg: Some(idle.to_str().expect("path").into()),
            threads: 1,
            as_coded: false,
        }));
        open.write(worker.stdin.as_mut().expect("stdin"))
            .expect("open");
        let ready = read_message(worker.stdout.as_mut().expect("stdout"), |_| 1 << 20);
        let Ok(Incoming::Message(0x81, _)) = ready else {
            panic!("the worker is not ready");
        };
        let all = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid="])
            .output()
            .expect("ps");
        let all = String::from_utf8(all.stdout).expect("text");
        let parent = worker.id().to_string();
        let backends: Vec<&str> = all
            .lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(_, of)| of.trim() == parent)
            .map(|(process, _)| process)
            .collect();
        let [backend] = backends.as_slice() else {
            panic!("the worker's children: {backends:?}");
        };
        let backend = (*backend).to_string();
        Self {
            worker,
            sibling,
            backend,
            dir,
        }
    }

    fn send(&mut self, message: &coreav_worker::protocol::ParentMessage) {
        message
            .write(self.worker.stdin.as_mut().expect("stdin"))
            .expect("write");
    }

    /// Waits for the worker to end, and asserts that its FFmpeg is gone. Gives
    /// how the worker ended, and how the process that it did not start did, if
    /// that isn't running.
    fn ends(mut self) -> (std::process::ExitStatus, Option<std::process::ExitStatus>) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut status = self.worker.try_wait().expect("wait");
        while status.is_none() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
            status = self.worker.try_wait().expect("wait");
        }
        let running = |process: &str| {
            let out = Command::new("ps")
                .args(["-o", "stat=", "-p", process])
                .output()
                .expect("ps");
            let state = String::from_utf8(out.stdout).expect("text");
            !state.trim().is_empty() && !state.trim().starts_with('Z')
        };
        while running(&self.backend) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let backend_left = running(&self.backend);
        let sibling = self.sibling.try_wait().expect("wait");
        if backend_left {
            let _ = Command::new("kill")
                .args(["-s", "KILL", &self.backend])
                .status();
        }
        for child in [&mut self.worker, &mut self.sibling] {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        assert!(!backend_left, "the worker left its FFmpeg");
        (status.expect("the worker ends"), sibling)
    }

    /// The worker must exit with 0 and leave the other process running.
    fn ends_alone(self) {
        let (worker, sibling) = self.ends();
        assert_eq!(worker.code(), Some(0), "{worker:?}");
        assert!(sibling.is_none(), "another process ended: {sibling:?}");
    }
}

#[cfg(unix)]
#[test]
#[ignore = "runs with the other FFmpeg tests"]
fn a_worker_whose_parent_is_gone_ends_only_its_own_ffmpeg() {
    use coreav_worker::protocol::ParentMessage;
    for (worker_leads, marked) in [(true, false), (false, false), (false, true)] {
        // After `Eof` the worker waits for frames that never come.
        for waits in [false, true] {
            let mut started = Started::new("gone", worker_leads, marked);
            if waits {
                started.send(&ParentMessage::Eof);
            }
            drop(started.worker.stdin.take());
            started.ends_alone();
        }
    }
}

#[cfg(unix)]
#[test]
#[ignore = "runs with the other FFmpeg tests"]
fn a_worker_whose_parent_is_gone_ends_the_group_made_for_it() {
    use std::os::unix::process::ExitStatusExt;
    // The sibling stands for a process that the worker's FFmpeg started. Only
    // `SandboxedDecoder` tells a worker that a group was made for it, right
    // when it makes the group, and it kills the same group itself when it is
    // done with the worker. So a stranger is in it only if it joined on purpose.
    for waits in [false, true] {
        let mut started = Started::new("group", true, true);
        if waits {
            started.send(&coreav_worker::protocol::ParentMessage::Eof);
        }
        drop(started.worker.stdin.take());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut other = None;
        while other.is_none() && std::time::Instant::now() < end {
            other = started.sibling.try_wait().expect("wait");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(other.and_then(|s| s.signal()), Some(9), "{waits}");
        started.ends();
    }
}

#[cfg(unix)]
#[test]
#[ignore = "runs with the other FFmpeg tests"]
fn a_closed_session_ends_the_worker_in_order() {
    for (worker_leads, marked) in [(true, true), (true, false), (false, false)] {
        let mut started = Started::new("closed", worker_leads, marked);
        started.send(&coreav_worker::protocol::ParentMessage::Close);
        // The input stays open until the worker has ended.
        let input = started.worker.stdin.take();
        started.ends_alone();
        drop(input);
    }
}
