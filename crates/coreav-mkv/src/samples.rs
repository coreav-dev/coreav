//! The number of samples that an audio packet decodes to, from its first
//! bytes, where a block need not state how long it lasts: RFC 6716 3.1 for
//! Opus, the Vorbis I specification 4.3.1 for Vorbis, the FLAC format 9.1.1.
//! Every reader is bounded by its input.

/// Samples at 48 kHz in an Opus packet, from its TOC byte and, for code 3,
/// the frame count byte (RFC 6716 3.1 and 3.2).
pub fn opus_samples(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let per_frame: u32 = match config {
        0..=11 => match config & 3 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        },
        12..=15 => 480 << (config & 1),
        _ => 120 << (config & 3),
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*packet.get(1)? & 0x3F),
    };
    per_frame.checked_mul(frames)
}

/// Reads bits least significant first, as Vorbis packs them.
struct LsbBits<'a> {
    data: &'a [u8],
    at: usize,
}

impl LsbBits<'_> {
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for i in 0..n {
            let byte = self.data.get(self.at / 8)?;
            let bit = (byte >> (self.at % 8)) & 1;
            value |= u32::from(bit) << i;
            self.at += 1;
        }
        Some(value)
    }
}

/// The bit at position `at` of `data`, least significant first.
fn bit_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from((data.get(at / 8)? >> (at % 8)) & 1))
}

/// `n` bits from position `at`, least significant first.
fn bits_at(data: &[u8], at: usize, n: u32) -> Option<u32> {
    LsbBits { data, at }.bits(n)
}

/// What a Vorbis stream's headers say about its packets' lengths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vorbis {
    /// The short and long block sizes.
    pub blocksizes: [u32; 2],
    /// Each mode's block flag.
    pub modes: Vec<bool>,
}

impl Vorbis {
    /// The block size of an audio packet.
    pub fn blocksize(&self, packet: &[u8]) -> Option<u32> {
        let first = *packet.first()?;
        if first & 1 != 0 {
            return None;
        }
        let count = u32::try_from(self.modes.len()).ok()?;
        let width = u32::BITS - count.saturating_sub(1).leading_zeros();
        let mode = bits_at(packet, 1, width)?;
        let long = *self.modes.get(usize::try_from(mode).ok()?)?;
        self.blocksizes.get(usize::from(long)).copied()
    }
}

/// The three headers of a Matroska `A_VORBIS` `CodecPrivate`: Xiph lacing
/// (the Matroska codec mappings).
pub fn xiph_headers(private: &[u8]) -> Option<Vec<&[u8]>> {
    let count = usize::from(*private.first()?) + 1;
    let mut sizes = Vec::with_capacity(count);
    let mut at = 1usize;
    for _ in 1..count {
        let mut size = 0usize;
        loop {
            let b = *private.get(at)?;
            at += 1;
            size = size.checked_add(usize::from(b))?;
            if b != 255 {
                break;
            }
        }
        sizes.push(size);
    }
    let mut out = Vec::with_capacity(count);
    for size in sizes {
        out.push(private.get(at..at.checked_add(size)?)?);
        at += size;
    }
    out.push(private.get(at..)?);
    Some(out)
}

/// Reads the block sizes from the identification header and the modes
/// from the end of the setup header, where they are the last field before
/// the framing bit (Vorbis I 4.2.4): each mode is a block flag, two 16-bit
/// zero fields and a mapping number, and a 6-bit count precedes them.
pub fn vorbis(private: &[u8]) -> Option<Vorbis> {
    let headers = xiph_headers(private)?;
    let id = headers.first()?;
    if id.get(..7)? != b"\x01vorbis" {
        return None;
    }
    let sizes = *id.get(28)?;
    let blocksizes = [1u32 << (sizes & 0x0F), 1u32 << (sizes >> 4)];
    let setup = headers.get(2)?;
    if setup.get(..7)? != b"\x05vorbis" {
        return None;
    }
    // The framing bit: the last bit set.
    let mut end = setup.len().checked_mul(8)?;
    loop {
        end = end.checked_sub(1)?;
        if bit_at(setup, end)? == 1 {
            break;
        }
    }
    let mut best = None;
    let mut modes = Vec::new();
    let mut at = end;
    while modes.len() < 64 {
        let Some(start) = at.checked_sub(41) else {
            break;
        };
        if bits_at(setup, start + 1, 16)? != 0 || bits_at(setup, start + 17, 16)? != 0 {
            break;
        }
        modes.push(bit_at(setup, start)? == 1);
        at = start;
        let Some(count_at) = at.checked_sub(6) else {
            break;
        };
        if usize::try_from(bits_at(setup, count_at, 6)?).ok()? + 1 == modes.len() {
            best = Some(modes.len());
        }
    }
    let n = best?;
    let mut modes: Vec<bool> = modes.into_iter().take(n).collect();
    modes.reverse();
    Some(Vorbis { blocksizes, modes })
}

/// The block size of a FLAC frame, from its header.
pub fn flac_samples(frame: &[u8]) -> Option<u32> {
    if frame.first()? != &0xFF || frame.get(1)? & 0xFE != 0xF8 {
        return None;
    }
    let code = frame.get(2)? >> 4;
    match code {
        1 => return Some(192),
        2..=5 => return Some(576 << (code - 2)),
        8..=15 => return Some(256 << (code - 8)),
        6 | 7 => {}
        _ => return None,
    }
    // The coded frame or sample number (UTF-8-like) follows byte 3.
    let lead = *frame.get(4)?;
    let len = match lead.leading_ones() {
        0 => 1,
        n @ 2..=7 => usize::try_from(n).ok()?,
        _ => return None,
    };
    let at = 4 + len;
    if code == 6 {
        Some(u32::from(*frame.get(at)?) + 1)
    } else {
        Some(u32::from(u16::from_be_bytes([*frame.get(at)?, *frame.get(at + 1)?])) + 1)
    }
}
