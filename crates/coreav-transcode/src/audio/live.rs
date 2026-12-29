//! MP3 from raw PCM while it arrives (`docs/design/transcode.md`, "MP3 while
//! the input arrives").

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use coreav_audio::raw::RawS16Format;
use coreav_decode::ErrorKind;
use coreav_isobmff_write::ExtractError;
use coreav_worker::{ExecLauncher, HugePages};

use super::{AAC_ENCODER_MEMORY, check_encoder, encoder_error, probe_encoder};
use crate::encoder::{EncoderLimits, Limit, Process, Sink, command};
use crate::mp3;
use crate::pipeline::Error;

/// An MP3 encode of raw PCM that writes each frame as soon as the encoder
/// has made it. The output is what the encoder writes to a pipe: ID3
/// metadata and frames, without an information frame.
pub struct LiveMp3 {
    process: Process<Frames>,
    channels: usize,
    sent: Arc<AtomicU64>,
    unwritten: Arc<OnceLock<std::io::ErrorKind>>,
}

impl LiveMp3 {
    /// Starts the encoder `program` through `launcher` (or directly when it
    /// is `None`; for tests), for samples of `format`. Whatever keeps this
    /// encode from starting is found here, within `patience` and before there
    /// is any input. After that a live stream may never end, so `patience` is
    /// how long the encoder may leave its input waiting without giving output
    /// ([`Limit::Stall`]).
    pub fn start(
        format: RawS16Format,
        mode: mp3::Mode,
        program: &Path,
        launcher: Option<&ExecLauncher>,
        patience: Duration,
        out: Box<dyn Write + Send>,
    ) -> Result<Self, Error> {
        let rate = format.rate();
        if !mp3::takes_rate(rate) {
            return Err(Error::Unsupported(format!(
                "MP3 encoding at {rate} Hz without resampling"
            )));
        }
        check_encoder(
            "MP3",
            mode.bitrate()?,
            mp3::MIN_BITRATE..=mp3::MAX_BITRATE,
            program,
        )?;
        let channels = u8::try_from(format.channels())
            .map_err(|_| Error::Unsupported("MP3 encoding of more than two channels".into()))?;
        probe_encoder(program, launcher, Instant::now() + patience, "libmp3lame")?;
        let sent = Arc::new(AtomicU64::new(0));
        let unwritten = Arc::new(OnceLock::new());
        let limit = Limit::Stall(patience);
        let process = Process::spawn(
            "the MP3 encoder",
            "sample blocks",
            command(
                program,
                &mp3::encode_args(rate, channels, mode),
                HugePages::Kept,
                launcher,
                &EncoderLimits::new(AAC_ENCODER_MEMORY),
                limit.clone(),
            ),
            program,
            limit,
            Frames {
                reader: mp3::FrameReader::new(
                    rate,
                    channels,
                    matches!(mode, mp3::Mode::Quality(_)),
                ),
                sent: Arc::clone(&sent),
                out,
                unwritten: Arc::clone(&unwritten),
            },
        )
        .map_err(Error::Encode)?;
        Ok(Self {
            process,
            channels: usize::from(channels),
            sent,
            unwritten,
        })
    }

    /// Encodes the next `samples`, whole for every channel.
    pub fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        let mut floats = Vec::with_capacity(samples.len() * 2);
        for sample in samples.chunks_exact(2) {
            let sample = <[u8; 2]>::try_from(sample).map_or(0, i16::from_le_bytes);
            floats.extend_from_slice(&(f32::from(sample) / 32_768.0).to_le_bytes());
        }
        let frames = samples.len() / 2 / self.channels;
        // Counted before the encoder can answer: its output is checked
        // against the samples sent.
        self.sent.fetch_add(frames as u64, Ordering::SeqCst);
        self.process
            .enqueue(floats)
            .map_err(|error| stopped(&self.unwritten, error))
    }

    /// The encode's error once it has stopped by itself or at its limit, for a
    /// caller that waits for its next samples.
    pub fn check(&mut self) -> Result<(), Error> {
        self.process
            .check()
            .map_err(|error| stopped(&self.unwritten, error))
    }

    /// Ends the input and writes the frames that are left.
    pub fn finish(self) -> Result<(), Error> {
        let frames = self
            .process
            .finish()
            .map_err(|error| stopped(&self.unwritten, error))?;
        frames
            .reader
            .finish(self.sent.load(Ordering::SeqCst))
            .map_err(|error| encoder_error(error.to_string()))
    }
}

/// The error of the output, when that is what stopped the encoder.
fn stopped(unwritten: &OnceLock<std::io::ErrorKind>, error: coreav_decode::Error) -> Error {
    match unwritten.get() {
        Some(kind) => Error::Remux(ExtractError::Write(*kind)),
        None => Error::Encode(error),
    }
}

/// The encoder's output on its reader thread: every frame, once checked, into
/// `out`.
struct Frames {
    reader: mp3::FrameReader,
    sent: Arc<AtomicU64>,
    out: Box<dyn Write + Send>,
    unwritten: Arc<OnceLock<std::io::ErrorKind>>,
}

impl Sink for Frames {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
        let whole = self
            .reader
            .push(bytes, self.sent.load(Ordering::SeqCst))
            .map_err(|error| coreav_decode::Error::new(ErrorKind::Backend, error.to_string()))?;
        if whole.is_empty() {
            return Ok(false);
        }
        self.out
            .write_all(&whole)
            .and_then(|()| self.out.flush())
            .map_err(|error| {
                let _ = self.unwritten.set(error.kind());
                coreav_decode::Error::new(ErrorKind::Io, format!("the output: {error}"))
            })?;
        Ok(true)
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);

    impl Write for Kept {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const PATIENCE: Duration = Duration::from_secs(2);

    /// An encode by a stand-in that runs `body` once it gets input, with the
    /// MP3 of `frames` frames in `$out`.
    fn encode(
        name: &str,
        body: &str,
        frames: usize,
        out: Box<dyn Write + Send>,
    ) -> (std::path::PathBuf, Vec<u8>, LiveMp3) {
        let (dir, script) = super::super::tests::ffmpeg_stand_in(
            name,
            &format!(
                "out=\"$(dirname \"$0\")/out.mp3\"\n\
                 test -n \"$(head -c 1 | od -An -tx1)\" || exec head -c 10 \"$out\"\n{body}"
            ),
        );
        let mut frame = vec![0xff, 0xfb, 0x54, 0xc4];
        frame.resize(192, 0);
        let mp3 = mp3::tests::fixture(&vec![frame; frames]);
        std::fs::write(dir.join("out.mp3"), &mp3).unwrap();
        let encode = LiveMp3::start(
            RawS16Format::new(48_000, 1).unwrap(),
            mp3::Mode::Constant(None),
            &script,
            None,
            PATIENCE,
            out,
        )
        .unwrap();
        (dir, mp3, encode)
    }

    /// The samples of one frame.
    const FRAME: [u8; 2 * 1152] = [0; 2 * 1152];

    #[test]
    fn an_idle_input_does_not_count_as_a_stall() {
        let out = Kept::default();
        let (dir, mp3, mut encode) = encode(
            "idle-input",
            "sleep 3.8; cat >/dev/null; sleep 0.8; cat \"$out\"",
            102,
            Box::new(out.clone()),
        );
        encode.write(&FRAME).unwrap();
        std::thread::sleep(PATIENCE * 3 / 2);
        // More than a pipe holds: it waits until the encoder reads again.
        encode.write(&FRAME.repeat(100)).unwrap();
        std::thread::sleep(PATIENCE * 2);
        encode.finish().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(*out.0.lock().unwrap(), mp3);
    }

    #[test]
    fn a_slow_encoder_that_moves_on_is_not_stopped() {
        let out = Kept::default();
        let (dir, mp3, mut encode) = encode(
            "slow-encoder",
            "for i in 1 2 3 4 5 6; do sleep 0.7; head -c 100000 >/dev/null; done\n\
             cat >/dev/null; cat \"$out\"",
            301,
            Box::new(out.clone()),
        );
        let start = Instant::now();
        for _ in 0..30 {
            encode.write(&FRAME.repeat(10)).unwrap();
        }
        encode.finish().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(start.elapsed() > PATIENCE * 2);
        assert_eq!(*out.0.lock().unwrap(), mp3);
    }

    #[test]
    fn every_byte_the_encoder_takes_counts() {
        // Less than a write to the pipe has, of a block that is still going in
        // and of what the pipe holds after the end of the input.
        let body = "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do\n\
                    dd bs=100 count=1 >/dev/null 2>&1; sleep 0.25; done\n\
                    cat >/dev/null; cat \"$out\"";
        for (name, frames) in [("slow-block", 100), ("slow-end", 2)] {
            let out = Kept::default();
            let (dir, mp3, mut encode) = encode(name, body, frames + 2, Box::new(out.clone()));
            let start = Instant::now();
            encode.write(&FRAME).unwrap();
            // `head` may take all it finds.
            std::thread::sleep(PATIENCE / 2);
            encode.write(&FRAME.repeat(frames)).unwrap();
            encode.finish().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(start.elapsed() > PATIENCE * 2, "{name}");
            assert_eq!(*out.0.lock().unwrap(), mp3, "{name}");
        }
    }

    #[test]
    fn the_last_bytes_the_encoder_takes_count() {
        let out = Kept::default();
        let (dir, mp3, mut encode) = encode(
            "last-bytes",
            "sleep 2.4; dd bs=65536 count=1 >/dev/null 2>&1; sleep 1.4\n\
             cat >/dev/null; cat \"$out\"",
            3,
            Box::new(out.clone()),
        );
        encode.write(&FRAME).unwrap();
        std::thread::sleep(PATIENCE / 2);
        encode.write(&FRAME).unwrap();
        let start = Instant::now();
        encode.finish().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(start.elapsed() > PATIENCE);
        assert_eq!(*out.0.lock().unwrap(), mp3);
    }

    #[test]
    fn a_stopped_encoder_is_known_without_more_input() {
        for (name, body, expected) in [
            ("stopped-stall", "exec sleep 60", "took no input"),
            ("stopped-exit", "exit 7", "failed"),
            ("stopped-quiet", "exit 0", "stopped reading"),
        ] {
            let (dir, _, mut encode) = encode(name, body, 1, Box::new(Kept::default()));
            encode.check().unwrap();
            encode.write(&FRAME.repeat(100)).unwrap();
            let start = Instant::now();
            let error = loop {
                match encode.check() {
                    Err(error) => break error.to_string(),
                    Ok(()) => assert!(start.elapsed() < PATIENCE * 4, "{name}"),
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            std::fs::remove_dir_all(dir).unwrap();
            assert!(error.contains(expected), "{name}: {error}");
        }
    }

    #[test]
    fn output_counts_as_progress() {
        let out = Kept::default();
        let (dir, mp3, mut encode) = encode(
            "slow-output",
            "cat >/dev/null; for i in 1 2 3 4; do sleep 1.2; head -c 50; done <\"$out\"\n\
             tail -c +201 \"$out\"",
            2,
            Box::new(out.clone()),
        );
        let start = Instant::now();
        encode.write(&FRAME).unwrap();
        encode.finish().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(start.elapsed() > PATIENCE * 2);
        assert_eq!(*out.0.lock().unwrap(), mp3);
    }

    #[test]
    fn a_process_that_leaves_the_group_and_keeps_the_output_is_not_waited_for() {
        let (dir, _, mut encode) = encode(
            "left-behind",
            "cat >/dev/null; cat \"$out\"\n\
             perl -MPOSIX -e 'if (!fork) { setsid; sleep 15; exit } select undef, undef, undef, 0.3'",
            2,
            Box::new(Kept::default()),
        );
        encode.write(&FRAME).unwrap();
        let start = Instant::now();
        let error = encode.finish().unwrap_err().to_string();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(error.contains("took no input"), "{error}");
        assert!(start.elapsed() < PATIENCE * 4);
    }

    /// A reader of the output that waits before it takes the first bytes.
    struct Late(Option<Duration>, Kept);

    impl Write for Late {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(wait) = self.0.take() {
                std::thread::sleep(wait);
            }
            self.1.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reader_that_pauses_does_not_stop_the_encoder() {
        // The encoder waits for the reader, or has already ended.
        for (name, samples) in [("paused-reader", 2000), ("paused-at-the-end", 2)] {
            let out = Kept::default();
            let (dir, mp3, mut encode) = encode(
                name,
                "cat >/dev/null; cat \"$out\"",
                samples + 1,
                Box::new(Late(Some(PATIENCE * 5 / 2), out.clone())),
            );
            encode.write(&FRAME.repeat(samples)).unwrap();
            encode.finish().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert_eq!(*out.0.lock().unwrap(), mp3, "{name}");
        }
    }

    #[test]
    fn a_stalled_encoder_is_stopped() {
        let stalled = |name: &str, error: Error| {
            let Error::Encode(error) = error else {
                panic!("{name}: {error}");
            };
            assert_eq!(error.kind, ErrorKind::Timeout, "{name}: {error}");
            assert!(error.message.contains("took no input"), "{name}: {error}");
        };
        for (name, body, ends) in [
            ("stalled-input", "exec sleep 60", false),
            ("stalled-end", "cat >/dev/null; exec sleep 60", true),
            ("stalled-loop", "cat >/dev/null; while :; do :; done", true),
        ] {
            let (dir, _, mut encode) = encode(name, body, 1, Box::new(Kept::default()));
            let start = Instant::now();
            let error = if ends {
                encode.write(&FRAME).unwrap();
                encode.finish().unwrap_err()
            } else {
                loop {
                    if let Err(error) = encode.write(&FRAME.repeat(10)) {
                        break error;
                    }
                }
            };
            let took = start.elapsed();
            std::fs::remove_dir_all(dir).unwrap();
            stalled(name, error);
            assert!((PATIENCE..PATIENCE * 4).contains(&took), "{name}: {took:?}");
        }
        // Killed with input left in its pipe, which its end empties.
        {
            let (dir, _, mut encode) = encode(
                "stalled-held",
                "exec sleep 60",
                1,
                Box::new(Kept::default()),
            );
            encode.write(&FRAME).unwrap();
            std::thread::sleep(PATIENCE / 2);
            encode.write(&FRAME).unwrap();
            let error = encode.finish().unwrap_err();
            std::fs::remove_dir_all(dir).unwrap();
            stalled("stalled-held", error);
        }
        // One block that waits is enough, without more input after it.
        let (dir, _, mut encode) = encode(
            "stalled-block",
            "exec sleep 60",
            1,
            Box::new(Kept::default()),
        );
        encode.write(&FRAME.repeat(100)).unwrap();
        std::thread::sleep(PATIENCE * 2);
        let error = encode.write(&FRAME).unwrap_err();
        std::fs::remove_dir_all(dir).unwrap();
        stalled("stalled-block", error);
    }
}
