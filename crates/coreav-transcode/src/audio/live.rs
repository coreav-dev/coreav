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
use crate::encoder::{EncoderLimits, Process, Sink, command};
use crate::mp3;
use crate::pipeline::Error;

/// How long the encode may take: whoever writes the input or reads the output
/// sets the pace, and a live stream may never end.
const NO_LIMIT: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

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
    /// is any input.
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
        let deadline = Instant::now() + NO_LIMIT;
        let sent = Arc::new(AtomicU64::new(0));
        let unwritten = Arc::new(OnceLock::new());
        let process = Process::spawn(
            "the MP3 encoder",
            "sample blocks",
            command(
                program,
                &mp3::encode_args(rate, channels, mode),
                HugePages::Kept,
                launcher,
                &EncoderLimits::new(AAC_ENCODER_MEMORY),
                deadline,
            ),
            program,
            deadline,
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
    fn write(&mut self, bytes: &[u8]) -> Result<(), coreav_decode::Error> {
        let whole = self
            .reader
            .push(bytes, self.sent.load(Ordering::SeqCst))
            .map_err(|error| coreav_decode::Error::new(ErrorKind::Backend, error.to_string()))?;
        if whole.is_empty() {
            return Ok(());
        }
        self.out
            .write_all(&whole)
            .and_then(|()| self.out.flush())
            .map_err(|error| {
                let _ = self.unwritten.set(error.kind());
                coreav_decode::Error::new(ErrorKind::Io, format!("the output: {error}"))
            })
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

    #[test]
    fn the_input_may_take_longer_than_the_start() {
        let (dir, script) = super::super::tests::ffmpeg_stand_in(
            "slow-input",
            "cat >/dev/null; cat \"$(dirname \"$0\")/out.mp3\"",
        );
        let mut frame = vec![0xff, 0xfb, 0x54, 0xc4];
        frame.resize(192, 0);
        let mp3 = mp3::tests::fixture(&[frame.clone(), frame]);
        std::fs::write(dir.join("out.mp3"), &mp3).unwrap();
        let patience = Duration::from_secs(1);
        let out = Kept::default();
        let mut encode = LiveMp3::start(
            RawS16Format::new(48_000, 1).unwrap(),
            mp3::Mode::Constant(None),
            &script,
            None,
            patience,
            Box::new(out.clone()),
        )
        .unwrap();
        std::thread::sleep(patience + Duration::from_millis(200));
        encode.write(&[0; 2 * 1152]).unwrap();
        encode.finish().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(*out.0.lock().unwrap(), mp3);
    }
}
