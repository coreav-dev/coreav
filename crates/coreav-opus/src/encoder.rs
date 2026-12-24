//! The Opus encoder: CELT-only packets of one 20 ms frame at a constant bit
//! rate (`docs/design/opus-encoder.md`).

use crate::Error;
use crate::celt::encoder::{self as celt, DELAY, FRAME};
use crate::range_encoder::RangeEncoder;

/// The configuration of a full-band CELT-only frame of 20 ms (RFC 6716 3.1,
/// Table 2).
const CONFIGURATION: u8 = 31;

/// An encoder of one stream, mono or stereo, at 48 kHz.
///
/// ```
/// use coreav_opus::{Decoder, Encoder};
///
/// // 64 kbit/s: 160 bytes for each 20 ms.
/// let mut encoder = Encoder::new(1, 160).unwrap();
/// let mut packet = Vec::new();
/// encoder.encode(&[0.25; 960], &mut packet).unwrap();
/// assert_eq!(packet.len(), 160);
///
/// let mut decoder = Decoder::new(1).unwrap();
/// let mut pcm = Vec::new();
/// decoder.decode(&packet, &mut pcm).unwrap();
/// assert_eq!(pcm.len(), 960);
/// assert_eq!(decoder.final_range(), encoder.final_range());
/// ```
#[derive(Clone, Debug)]
pub struct Encoder {
    channels: u8,
    packet_bytes: usize,
    celt: celt::Encoder,
    range: u32,
}

impl Encoder {
    /// Samples a channel of each packet.
    pub const FRAME_SAMPLES: usize = FRAME;

    /// The samples of delay at the start of the decoded stream, which a
    /// player skips (the pre-skip of RFC 7845).
    pub const PRE_SKIP: u16 = DELAY as u16;

    /// The least size of a packet: 64 kbit/s.
    pub const MIN_PACKET_BYTES: usize = 160;

    /// The largest: a frame of 1,275 bytes (RFC 6716 3.4, R2) and the byte
    /// before it.
    pub const MAX_PACKET_BYTES: usize = 1_276;

    /// An encoder of `channels`, 1 or 2, into packets of `packet_bytes`.
    pub fn new(channels: u8, packet_bytes: usize) -> Result<Self, Error> {
        if !matches!(channels, 1 | 2) {
            return Err(Error::Unsupported("encoding other than mono and stereo"));
        }
        if !(Self::MIN_PACKET_BYTES..=Self::MAX_PACKET_BYTES).contains(&packet_bytes) {
            return Err(Error::Unsupported("packets outside 160 to 1276 bytes"));
        }
        Ok(Self {
            channels,
            packet_bytes,
            celt: celt::Encoder::default(),
            range: 0,
        })
    }

    /// Encodes one frame, [`Self::FRAME_SAMPLES`] interleaved samples of each
    /// channel at full scale ±1.0, and appends its packet to `out`. A sample
    /// that is not finite is coded as 0.
    pub fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), Error> {
        let channels = usize::from(self.channels);
        if pcm.len() != FRAME * channels {
            return Err(Error::Unsupported("a frame of other than 20 ms"));
        }
        let mut coder = RangeEncoder::new(self.packet_bytes - 1);
        self.celt.encode(&mut coder, channels, pcm);
        self.range = coder.range();
        let start = out.len();
        out.push(CONFIGURATION << 3 | (self.channels - 1) << 2);
        coder.finish(out).map_err(|_| {
            out.truncate(start);
            Error::Unsupported("a frame whose symbols do not fit its packet")
        })
    }

    /// The range coder's state at the end of the last packet, which a
    /// decoder of the packet ends in too (RFC 6716 5.1).
    pub fn final_range(&self) -> u32 {
        self.range
    }
}
