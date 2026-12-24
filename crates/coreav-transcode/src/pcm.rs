//! One audio stream as signed 16-bit little-endian PCM, decoded by the
//! caller into a spool file and stored as it is beside the encoded video
//! (`docs/design/transcode.md`, "PCM in MP4").

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use crate::pipeline::{Error, Spool};

/// Frames in a run: FFmpeg stores and reads PCM in packets of this many.
pub(crate) const RUN_FRAMES: u32 = 1024;

/// The spool file a caller decodes one audio stream to.
pub struct PcmWriter {
    spool: Spool,
    file: BufWriter<File>,
    bytes: u64,
    max_bytes: u64,
}

impl PcmWriter {
    /// A new spool file next to `output`, of at most `max_bytes`, removed
    /// with the writer or the [`PcmAudio`] made from it.
    pub fn create(output: &Path, max_bytes: u64) -> Result<Self, Error> {
        let spool = Spool::create(output, "pcm")?;
        let file = BufWriter::with_capacity(1 << 16, spool.handle()?);
        Ok(Self {
            spool,
            file,
            bytes: 0,
            max_bytes,
        })
    }

    /// The stream `stream_index` of `codec`, whose interleaved samples of
    /// `channels` channels at `sample_rate` Hz were written.
    pub fn finish(
        mut self,
        stream_index: usize,
        codec: coreav_audio::Codec,
        sample_rate: u32,
        channels: u8,
    ) -> Result<PcmAudio, Error> {
        self.file.flush().map_err(|e| Error::Spool(e.kind()))?;
        let frame = 2 * u64::from(channels.max(1));
        if self.bytes % frame != 0 {
            return Err(Error::Unsupported("PCM that ends inside a frame".into()));
        }
        Ok(PcmAudio {
            stream_index,
            codec,
            sample_rate,
            channels,
            frames: self.bytes / frame,
            spool: Arc::new(self.spool),
        })
    }
}

impl Write for PcmWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.bytes = self
            .bytes
            .checked_add(u64::try_from(written).unwrap_or(u64::MAX))
            .filter(|bytes| *bytes <= self.max_bytes)
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// One source audio stream decoded to 16-bit PCM ([`crate::AudioMode::Pcm`]).
#[derive(Clone, Debug)]
pub struct PcmAudio {
    pub(crate) stream_index: usize,
    pub(crate) codec: coreav_audio::Codec,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u8,
    pub(crate) frames: u64,
    pub(crate) spool: Arc<Spool>,
}

impl PartialEq for PcmAudio {
    fn eq(&self, other: &Self) -> bool {
        self.stream_index == other.stream_index && Arc::ptr_eq(&self.spool, &other.spool)
    }
}
