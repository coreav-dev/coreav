//! The Opus encoder: CELT-only packets of one 20 ms frame at a constant or
//! variable bit rate (`docs/design/opus-encoder.md`).

use crate::Error;
use crate::celt::encoder::{self as celt, DELAY, FRAME};

/// The configuration of a full-band CELT-only frame of 20 ms (RFC 6716 3.1,
/// Table 2).
const CONFIGURATION: u8 = 31;

/// How far a frame's size follows its demand: the share of the nominal size,
/// at the least rate, for a demand one bit a coefficient from [`TYPICAL`].
/// The share falls with the root of the rate.
const SLOPE: f32 = 0.4;

/// The demand of a frame that takes the nominal size.
const TYPICAL: f32 = 0.7;

/// A silent packet of the variable rates: its first byte, and the 15 bits of
/// the silence flag.
const SILENT_BYTES: usize = 3;

/// How far the packets of a constrained rate may run ahead of the nominal
/// rate, in bytes: as far as libopus's do at the least rate.
const RESERVOIR: usize = 640;

/// How the sizes of packets vary (RFC 6716 2.1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    /// Every packet has the nominal size.
    Constant,
    /// A packet's size follows its content, around the nominal size.
    Variable,
    /// Variable, and never more than a small reservoir ahead of the nominal
    /// rate.
    Constrained,
}

/// An encoder of one stream, mono or stereo, at 48 kHz.
///
/// ```
/// use coreav_opus::{Decoder, Encoder, Rate};
///
/// // 64 kbit/s: 160 bytes for each 20 ms.
/// let mut encoder = Encoder::new(1, 160, Rate::Constant).unwrap();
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
    rate: Rate,
    /// How many bytes the packets are ahead of the nominal rate, for
    /// [`Rate::Constrained`].
    ahead: usize,
    celt: celt::Encoder,
    range: u32,
}

impl Encoder {
    /// Samples a channel of each packet.
    pub const FRAME_SAMPLES: usize = FRAME;

    /// The samples of delay at the start of the decoded stream, which a
    /// player skips (the pre-skip of RFC 7845).
    pub const PRE_SKIP: u16 = DELAY as u16;

    /// The least nominal size of a packet: 64 kbit/s.
    pub const MIN_PACKET_BYTES: usize = 160;

    /// The largest: a frame of 1,275 bytes (RFC 6716 3.4, R2) and the byte
    /// before it.
    pub const MAX_PACKET_BYTES: usize = 1_276;

    /// An encoder of `channels`, 1 or 2, into packets of nominally
    /// `packet_bytes`.
    pub fn new(channels: u8, packet_bytes: usize, rate: Rate) -> Result<Self, Error> {
        if !matches!(channels, 1 | 2) {
            return Err(Error::Unsupported("encoding other than mono and stereo"));
        }
        if !(Self::MIN_PACKET_BYTES..=Self::MAX_PACKET_BYTES).contains(&packet_bytes) {
            return Err(Error::Unsupported("packets outside 160 to 1276 bytes"));
        }
        Ok(Self {
            channels,
            packet_bytes,
            rate,
            ahead: 0,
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
        let (nominal, rate, ahead) = (self.packet_bytes, self.rate, self.ahead);
        let mut bytes = nominal;
        let coder = self.celt.encode(channels, pcm, nominal - 1, |demand| {
            bytes = packet_bytes(nominal, rate, ahead, demand);
            bytes - 1
        });
        self.ahead = (ahead + bytes).saturating_sub(nominal);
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

/// The size of a packet with `demand`, or of a silent one for `None`, after
/// packets that are `ahead` bytes ahead of the nominal rate.
fn packet_bytes(nominal: usize, rate: Rate, ahead: usize, demand: Option<f32>) -> usize {
    if rate == Rate::Constant {
        return nominal;
    }
    let Some(demand) = demand else {
        return SILENT_BYTES;
    };
    let size = nominal as f32;
    let least = Encoder::MIN_PACKET_BYTES as f32;
    let share = SLOPE * (demand - TYPICAL) * (least / size).sqrt();
    let wanted = (size * (1.0 + share.clamp(-0.5, 1.0))).round() as usize;
    let most = match rate {
        Rate::Constrained => (nominal + RESERVOIR).saturating_sub(ahead).max(nominal),
        _ => Encoder::MAX_PACKET_BYTES,
    };
    wanted.min(most).min(Encoder::MAX_PACKET_BYTES)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::Decoder;

    /// Clicks, chords, noise and silence, in turn.
    fn frame(i: usize, channels: usize, state: &mut u32) -> Vec<f32> {
        (0..FRAME * channels)
            .map(|j| {
                *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = (i * FRAME + j / channels) as f32;
                match i / 25 % 4 {
                    0 if j / channels == 300 => 0.9,
                    1 => 0.2 * ((n * 0.03).sin() + (n * 0.0412).sin() + (n * 0.17).sin()),
                    2 => (*state >> 16) as f32 / 131_072.0 - 0.25,
                    _ => 0.0,
                }
            })
            .collect()
    }

    #[test]
    fn packets_of_every_rate_keep_their_limits_and_the_decoder_s_range() {
        for channels in [1u8, 2] {
            for nominal in [160, 240, 480, 1276] {
                for rate in [Rate::Constant, Rate::Variable, Rate::Constrained] {
                    let mut encoder = Encoder::new(channels, nominal, rate).unwrap();
                    let mut decoder = Decoder::new(channels).unwrap();
                    let (mut state, mut sizes) = (1, Vec::new());
                    let mut ahead = 0;
                    for i in 0..200 {
                        let pcm = frame(i, usize::from(channels), &mut state);
                        let (mut packet, mut out) = (Vec::new(), Vec::new());
                        encoder.encode(&pcm, &mut packet).unwrap();
                        decoder.decode(&packet, &mut out).unwrap();
                        assert_eq!(decoder.final_range(), encoder.final_range());
                        ahead = (ahead + packet.len()).saturating_sub(nominal);
                        assert!(rate != Rate::Constrained || ahead <= RESERVOIR);
                        sizes.push(packet.len());
                    }
                    let (least, most) = (sizes.iter().min().unwrap(), sizes.iter().max().unwrap());
                    if rate == Rate::Constant {
                        assert_eq!((*least, *most), (nominal, nominal));
                    } else {
                        assert_eq!(*least, SILENT_BYTES);
                        assert!(*most > nominal || nominal == 1276);
                        assert!(*most <= (2 * nominal).min(1276));
                    }
                }
            }
        }
    }
}
