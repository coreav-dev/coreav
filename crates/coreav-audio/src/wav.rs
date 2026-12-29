//! WAV output: the RIFF `WAVE` header (`fmt ` and `data` chunks, and `fact`
//! for floats) for interleaved little-endian PCM.
//!
//! The header carries `WAVE_FORMAT_EXTENSIBLE` with the channel mask when
//! there are more than two channels, integers of more than 16 bits or a rate
//! above 48 kHz. The high-rate choice preserves the pinned oracle's explicit
//! speaker layout. Otherwise it uses the plain `WAVE_FORMAT_PCM` (1)
//! or `WAVE_FORMAT_IEEE_FLOAT` (3). Every format but `WAVE_FORMAT_PCM` states
//! the size of its extension, and floats their number of samples in a `fact`
//! chunk, 0 while it is unknown. The sizes are written as
//! `0xFFFFFFFF` while the length is unknown (a pipe), the convention
//! streaming writers use, and patched once it is known; a length past the
//! 32-bit fields keeps `0xFFFFFFFF` ([`crate::Warning::WavTooLarge`]).

use crate::decode::{OutputFormat, Sink};
use crate::{Error, SampleFormat};
use std::io::Write;

/// The header for `channels` channels of `format` at `sample_rate` with
/// the speaker positions `mask` (`dwChannelMask`), for `data_bytes` bytes
/// of samples, or an unknown length: 44 bytes for plain integers, 58 for
/// plain floats, and 68 and 80 for the extensible format. Its length depends
/// only on the format and the channel count and rate, so it can be rewritten
/// in place once the length is known.
pub fn header(
    format: SampleFormat,
    channels: u16,
    sample_rate: u32,
    mask: u32,
    data_bytes: Option<u64>,
) -> Vec<u8> {
    let bits = format.bits();
    let block_align = channels.saturating_mul(bits / 8);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));
    let float = format == SampleFormat::F32;
    let extensible = channels > 2 || (bits > 16 && !float) || sample_rate > 48_000;
    let (tag, format_bytes): (u16, u32) = match (extensible, float) {
        (true, _) => (0xFFFE, 40),
        (false, true) => (3, 18),
        (false, false) => (1, 16),
    };
    let header_bytes = u64::from(format_bytes) + if float { 40 } else { 28 };
    let riff_size = data_bytes
        .and_then(|d| d.checked_add(header_bytes - 8))
        .and_then(|d| u32::try_from(d).ok())
        .unwrap_or(u32::MAX);
    let data_size = data_bytes
        .and_then(|d| u32::try_from(d).ok())
        .filter(|&d| d != u32::MAX)
        .unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(80);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&format_bytes.to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    if extensible {
        out.extend_from_slice(&22u16.to_le_bytes());
        // wValidBitsPerSample, dwChannelMask, then the subformat GUID:
        // KSDATAFORMAT_SUBTYPE_PCM or _IEEE_FLOAT.
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(&mask.to_le_bytes());
        let code: u16 = if float { 3 } else { 1 };
        out.extend_from_slice(&code.to_le_bytes());
        out.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
        ]);
    } else if float {
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    if float {
        let samples = data_bytes
            .and_then(|d| d.checked_div(u64::from(block_align)))
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        out.extend_from_slice(b"fact");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&samples.to_le_bytes());
    }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out
}

/// Whether `data_bytes` fits the header's 32-bit sizes.
pub fn fits(data_bytes: u64) -> bool {
    data_bytes < u64::from(u32::MAX) - 72
}

/// A [`Sink`] that writes a WAV file ([`crate::wav`]) to `out`.
///
/// The header's sizes are `0xFFFFFFFF` until the length is known;
/// [`WavSink::header`] gives the final header, for a caller that can seek
/// back and write it at the start of the output.
pub struct WavSink<W: Write> {
    out: W,
    format: Option<OutputFormat>,
    data_bytes: u64,
}

impl<W: Write> WavSink<W> {
    /// A sink writing to `out`.
    pub fn new(out: W) -> Self {
        Self {
            out,
            format: None,
            data_bytes: 0,
        }
    }

    /// Bytes of samples written.
    pub fn data_bytes(&self) -> u64 {
        self.data_bytes
    }

    /// The header with the sizes of what was written, and whether they fit
    /// its 32-bit fields; `None` before [`Sink::start`].
    pub fn header(&self) -> Option<(Vec<u8>, bool)> {
        let format = self.format?;
        let fits = fits(self.data_bytes);
        let header = header(
            format.format,
            format.channels,
            format.sample_rate,
            format.channel_mask,
            fits.then_some(self.data_bytes),
        );
        Some((header, fits))
    }

    /// The writer.
    pub fn into_inner(self) -> W {
        self.out
    }
}

impl<W: Write> Sink for WavSink<W> {
    fn start(&mut self, format: &OutputFormat) -> Result<(), Error> {
        self.format = Some(*format);
        let header = header(
            format.format,
            format.channels,
            format.sample_rate,
            format.channel_mask,
            None,
        );
        self.out.write_all(&header).map_err(Error::Output)
    }

    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.data_bytes = self.data_bytes.saturating_add(samples.len() as u64);
        self.out.write_all(samples).map_err(Error::Output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_extensible_headers() {
        let plain = header(SampleFormat::S16, 2, 44_100, 3, Some(4));
        assert_eq!(plain.len(), 44);
        assert_eq!(&plain[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(plain[4..8].try_into().unwrap()), 40);
        assert_eq!(u16::from_le_bytes([plain[20], plain[21]]), 1);
        assert_eq!(&plain[36..40], b"data");
        assert_eq!(u32::from_le_bytes(plain[40..44].try_into().unwrap()), 4);
        let wide = header(SampleFormat::S24, 6, 48_000, 0x3F, None);
        assert_eq!(wide.len(), 68);
        assert_eq!(u16::from_le_bytes([wide[20], wide[21]]), 0xFFFE);
        assert_eq!(u32::from_le_bytes(wide[4..8].try_into().unwrap()), u32::MAX);
        assert_eq!(
            u32::from_le_bytes(wide[64..68].try_into().unwrap()),
            u32::MAX
        );
    }

    #[test]
    fn float_headers_state_their_samples() {
        for (channels, rate, tag, length) in [
            (1, 48_000, 3, 58),
            (2, 44_100, 3, 58),
            (2, 96_000, 0xFFFE, 80),
            (6, 48_000, 0xFFFE, 80),
        ] {
            let bytes = u32::from(channels) * 4 * 480;
            let known = header(SampleFormat::F32, channels, rate, 3, Some(bytes.into()));
            let unknown = header(SampleFormat::F32, channels, rate, 3, None);
            let field = |header: &[u8], at: usize| {
                u32::from_le_bytes(header[at..at + 4].try_into().unwrap())
            };
            assert_eq!((known.len(), unknown.len()), (length, length));
            assert_eq!(u16::from_le_bytes([known[20], known[21]]), tag);
            assert_eq!(field(&known, 16) as usize, length - 40);
            assert_eq!(field(&known, 4), bytes + length as u32 - 8);
            assert_eq!(&known[length - 20..length - 16], b"fact");
            assert_eq!(field(&known, length - 16), 4);
            assert_eq!(field(&known, length - 12), 480);
            assert_eq!(field(&unknown, length - 12), 0);
            assert_eq!(&known[length - 8..length - 4], b"data");
            assert_eq!(field(&known, length - 4), bytes);
            let most = u64::from(u32::MAX) - 73;
            assert!(fits(most) && !fits(most + 1));
            let longest = header(SampleFormat::F32, channels, rate, 3, Some(most));
            assert!(field(&longest, 4) < u32::MAX);
        }
    }

    #[test]
    fn high_rate_integer_headers_store_the_known_speaker_layout() {
        for rate in [48_000, 48_001, 64_000, 65_535, 65_536, 96_000] {
            for (channels, mask) in [(1, 4), (2, 3)] {
                let header = header(SampleFormat::S16, channels, rate, mask, Some(12));
                let tag = u16::from_le_bytes(header[20..22].try_into().unwrap());
                if rate == 48_000 {
                    assert_eq!(tag, 1);
                    assert_eq!(header.len(), 44);
                } else {
                    assert_eq!(tag, 0xFFFE);
                    assert_eq!(header.len(), 68);
                    assert_eq!(u16::from_le_bytes(header[38..40].try_into().unwrap()), 16);
                    assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), mask);
                    assert_eq!(u16::from_le_bytes(header[44..46].try_into().unwrap()), 1);
                    assert_eq!(&header[60..64], b"data");
                    assert_eq!(u32::from_le_bytes(header[64..68].try_into().unwrap()), 12);
                }
                assert_eq!(
                    u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize,
                    header.len() + 4
                );
                assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), rate);
            }
        }
    }
}
