//! What `ffprobe` reports of an attached picture (a cover image in
//! `Attachments`), read from the image's header: ITU-T T.81 (JPEG) frame
//! headers, the PNG `IHDR` chunk (ISO/IEC 15948 11.2.2). Bounded by the
//! input; `None` on anything else.

use coreav_isobmff::{Error, Source};

/// An attached picture's codec and layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    /// `ffprobe`'s codec name.
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
    /// The pixel format the decoder puts out.
    pub pix_fmt: Option<&'static str>,
    /// The JPEG process (`Baseline`, `Progressive`...).
    pub profile: Option<&'static str>,
    /// Sample precision, for JPEG.
    pub bits: Option<u32>,
    /// A PNG in the sRGB colour space.
    pub srgb: bool,
    /// The pixel aspect the image states: JFIF densities, PNG `pHYs`.
    pub aspect: Option<(u32, u32)>,
}

impl Picture {
    /// The colour the image states: sRGB's transfer and BT.709 primaries.
    pub fn color(&self) -> coreav_isobmff::Color {
        coreav_isobmff::Color {
            primaries: self.srgb.then_some(1),
            transfer: self.srgb.then_some(13),
            ..coreav_isobmff::Color::default()
        }
    }
}

/// Reads of a picture's headers in one file ([`header`]).
pub const HEADER_READS: u32 = 4_096;

/// Bytes of one of them.
const WINDOW: usize = 4_096;

/// Part of a picture of `size` bytes at `offset` of the source.
struct Window<'a, S> {
    source: &'a mut S,
    offset: u64,
    size: u64,
    at: u64,
    bytes: Vec<u8>,
    reads: &'a mut u32,
}

impl<S: Source> Window<'_, S> {
    /// `N` bytes of the picture, `None` past its end or the last read.
    fn get<const N: usize>(&mut self, at: u64) -> Result<Option<[u8; N]>, Error> {
        let held = |at: u64, window: &Self| {
            let from = usize::try_from(at.checked_sub(window.at)?).ok()?;
            window.bytes.get(from..)?.first_chunk().copied()
        };
        if let Some(bytes) = held(at, self) {
            return Ok(Some(bytes));
        }
        let left = self.size.saturating_sub(at);
        let Some(offset) = self.offset.checked_add(at).filter(|_| left >= N as u64) else {
            return Ok(None);
        };
        let Some(reads) = self.reads.checked_sub(1) else {
            return Ok(None);
        };
        *self.reads = reads;
        let len = usize::try_from(left).map_or(WINDOW, |left| left.min(WINDOW));
        self.bytes.resize(len, 0);
        self.at = at;
        self.source.read_exact_at(offset, &mut self.bytes)?;
        Ok(held(at, self))
    }
}

/// What [`jpeg`] and [`png`] read of the picture of `size` bytes at `offset`,
/// without the segments and chunks between: a JPEG up to its first frame header
/// (T.81 B.1.1.4), a PNG up to its image data (ISO/IEC 15948 5.3). It takes
/// from `reads`, and ends with what it has when none is left.
pub fn header<S: Source>(
    source: &mut S,
    offset: u64,
    size: u64,
    reads: &mut u32,
) -> Result<Vec<u8>, Error> {
    let mut picture = Window {
        source,
        offset,
        size,
        at: 0,
        bytes: Vec::new(),
        reads,
    };
    match picture.get::<4>(0)? {
        Some([0xFF, 0xD8, ..]) => jpeg_header(&mut picture),
        Some([0x89, b'P', b'N', b'G']) => png_header(&mut picture),
        _ => Ok(Vec::new()),
    }
}

fn jpeg_header<S: Source>(picture: &mut Window<'_, S>) -> Result<Vec<u8>, Error> {
    let mut out = vec![0xFF, 0xD8];
    let mut density = false;
    let mut at = 2u64;
    while let Some([0xFF, marker]) = picture.get(at)? {
        match marker {
            0xFF => {
                at += 1;
                continue;
            }
            0x01 | 0xD0..=0xD7 => {
                at += 2;
                continue;
            }
            0xD9 | 0xDA => break,
            _ => {}
        }
        let Some(len) = picture.get(at + 2)?.map(u16::from_be_bytes) else {
            break;
        };
        let end = at + 2 + u64::from(len);
        if len < 2 || end > picture.size {
            break;
        }
        let frame = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        let jfif = marker == 0xE0 && !density && picture.get(at + 4)? == Some(*b"JFIF\0");
        if frame || jfif {
            density |= jfif;
            // Three components take 15 bytes, the densities 12.
            let len = len.min(2 + 15);
            out.extend([0xFF, marker]);
            out.extend(len.to_be_bytes());
            for byte in 0..u64::from(len) - 2 {
                out.extend(picture.get::<1>(at + 4 + byte)?.into_iter().flatten());
            }
        }
        if frame {
            break;
        }
        at = end;
    }
    Ok(out)
}

fn png_header<S: Source>(picture: &mut Window<'_, S>) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    // The signature and `IHDR`.
    out.extend(picture.get::<33>(0)?.into_iter().flatten());
    let mut wanted = vec![*b"sRGB", *b"pHYs"];
    let mut at = 8u64;
    while !wanted.is_empty() {
        let Some([a, b, c, d, name @ ..]) = picture.get::<8>(at)? else {
            break;
        };
        let len = u32::from_be_bytes([a, b, c, d]);
        if name == *b"IDAT" || name == *b"IEND" {
            break;
        }
        let end = at + 12 + u64::from(len);
        if let Some(found) = wanted.iter().position(|kind| *kind == name) {
            wanted.remove(found);
            // `sRGB` has 1 byte, `pHYs` 9.
            if len <= 9 && end <= picture.size {
                for byte in at..end {
                    out.extend(picture.get::<1>(byte)?.into_iter().flatten());
                }
            }
        }
        at = end;
    }
    Ok(out)
}

/// Reads a JPEG's first frame header.
pub fn jpeg(data: &[u8]) -> Option<Picture> {
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2usize;
    loop {
        // Skip fill bytes before a marker.
        while data.get(at)? == &0xFF && data.get(at + 1)? == &0xFF {
            at += 1;
        }
        if data.get(at)? != &0xFF {
            return None;
        }
        let marker = *data.get(at + 1)?;
        at += 2;
        if matches!(marker, 0x01 | 0xD0..=0xD7) {
            continue;
        }
        let len = usize::from(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]));
        let segment = data.get(at + 2..at + len)?;
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let bits = u32::from(*segment.first()?);
            let height = u32::from(u16::from_be_bytes([*segment.get(1)?, *segment.get(2)?]));
            let width = u32::from(u16::from_be_bytes([*segment.get(3)?, *segment.get(4)?]));
            let components = *segment.get(5)?;
            let sampling = |c: usize| segment.get(6 + 3 * c + 1).copied();
            let pix_fmt = match (components, bits) {
                (1, 8) => Some("gray"),
                (3, 8) => {
                    // Luma sampling relative to the largest chroma sampling.
                    let (y, cb, cr) = (sampling(0)?, sampling(1)?, sampling(2)?);
                    let h = |b: u8| b >> 4;
                    let v = |b: u8| b & 0x0F;
                    let (hc, vc) = (h(cb).max(h(cr)), v(cb).max(v(cr)));
                    if hc == 0 || vc == 0 || h(y) % hc != 0 || v(y) % vc != 0 {
                        None
                    } else {
                        match (h(y) / hc, v(y) / vc) {
                            (2, 2) => Some("yuvj420p"),
                            (2, 1) => Some("yuvj422p"),
                            (1, 1) => Some("yuvj444p"),
                            (1, 2) => Some("yuvj440p"),
                            (4, 1) => Some("yuvj411p"),
                            _ => None,
                        }
                    }
                }
                _ => None,
            };
            let profile = match marker {
                0xC0 => Some("Baseline"),
                0xC1 => Some("Sequential"),
                0xC2 => Some("Progressive"),
                0xC3 => Some("Lossless"),
                _ => None,
            };
            return Some(Picture {
                codec: "mjpeg",
                width,
                height,
                pix_fmt,
                profile,
                bits: Some(bits),
                srgb: false,
                aspect: jfif_density(data),
            });
        }
        if marker == 0xDA {
            return None;
        }
        at += len;
    }
}

/// Reads a PNG's `IHDR`.
pub fn png(data: &[u8]) -> Option<Picture> {
    if data.get(..8)? != b"\x89PNG\r\n\x1a\n" || data.get(12..16)? != b"IHDR" {
        return None;
    }
    let field = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes([
            *data.get(at)?,
            *data.get(at + 1)?,
            *data.get(at + 2)?,
            *data.get(at + 3)?,
        ]))
    };
    let (width, height) = (field(16)?, field(20)?);
    let (depth, colour) = (*data.get(24)?, *data.get(25)?);
    let pix_fmt = match (colour, depth) {
        (0, 1) => Some("monob"),
        (0, 8) => Some("gray"),
        (0, 16) => Some("gray16be"),
        (2, 8) => Some("rgb24"),
        (2, 16) => Some("rgb48be"),
        (3, 1 | 2 | 4 | 8) => Some("pal8"),
        (4, 8) => Some("ya8"),
        (4, 16) => Some("ya16be"),
        (6, 8) => Some("rgba"),
        (6, 16) => Some("rgba64be"),
        _ => None,
    };
    Some(Picture {
        codec: "png",
        width,
        height,
        pix_fmt,
        profile: None,
        bits: None,
        srgb: png_chunk(data, b"sRGB").is_some(),
        aspect: png_chunk(data, b"pHYs").and_then(|p| {
            let x = u32::from_be_bytes(p.get(..4)?.try_into().ok()?);
            let y = u32::from_be_bytes(p.get(4..8)?.try_into().ok()?);
            let g = u32::try_from(crate::compat::gcd(u64::from(x), u64::from(y))).ok()?;
            (x > 0 && y > 0).then(|| (x / g, y / g))
        }),
    })
}

/// The pixel aspect a JFIF header (`APP0`, JFIF 1.02) states by its
/// densities, when both are set.
pub fn jfif_density(data: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2usize;
    while data.get(at) == Some(&0xFF) {
        let marker = *data.get(at + 1)?;
        if matches!(marker, 0xD9 | 0xDA) {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([*data.get(at + 2)?, *data.get(at + 3)?]));
        let segment = data.get(at + 4..at + 2 + len)?;
        if marker == 0xE0 && segment.starts_with(b"JFIF\0") {
            let x = u32::from(u16::from_be_bytes([*segment.get(8)?, *segment.get(9)?]));
            let y = u32::from(u16::from_be_bytes([*segment.get(10)?, *segment.get(11)?]));
            if x == 0 || y == 0 {
                return None;
            }
            let g = crate::compat::gcd(u64::from(x), u64::from(y));
            let g = u32::try_from(g).ok()?;
            return Some((x / g, y / g));
        }
        at += 2 + len;
    }
    None
}

/// The data of a PNG's first chunk of type `kind` before its image data
/// (ISO/IEC 15948 5.3: `sRGB` 11.3.3.5, `pHYs` 11.3.5.3).
fn png_chunk<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut at = 8usize;
    loop {
        let len =
            usize::try_from(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?)).ok()?;
        let name = data.get(at + 4..at + 8)?;
        if name == b"IDAT" || name == b"IEND" {
            return None;
        }
        if name == kind {
            return data.get(at + 8..at.checked_add(8 + len)?);
        }
        at = at.checked_add(12 + len)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jpeg_frame_header() {
        let data = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0
            0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x30, 0x00, 0x40, 0x03, // SOF0 48x64
            0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01,
        ];
        let p = jpeg(&data).unwrap();
        assert_eq!((p.width, p.height), (64, 48));
        assert_eq!(p.pix_fmt, Some("yuvj420p"));
        assert_eq!(p.profile, Some("Baseline"));
        assert_eq!(jpeg(&[0xFF, 0xD8, 0xFF]), None);
    }

    #[test]
    fn a_png_header() {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        data.extend_from_slice(&[0, 0, 0, 64, 0, 0, 0, 48, 8, 6, 0, 0, 0]);
        let p = png(&data).unwrap();
        assert_eq!((p.width, p.height, p.pix_fmt), (64, 48, Some("rgba")));
    }

    /// What lies between the headers is skipped, and the reads are bounded.
    #[test]
    fn headers_after_other_data() {
        use coreav_isobmff::SliceSource;
        let find = |data: &[u8], size: usize, mut reads: u32| {
            let file = [&[0; 7], data].concat();
            let mut source = SliceSource::new(&file);
            let head = header(&mut source, 7, size as u64, &mut reads).unwrap();
            assert!(head.len() < 100, "{}", head.len());
            (jpeg(&head).or_else(|| png(&head)), reads)
        };
        let jfif = b"\xFF\xE0\0\x10JFIF\0\x01\x02\0\0\x02\0\x01\0\0";
        let frame = b"\xFF\xFF\xC2\0\x11\x08\0\x30\0\x40\x03\x01\x21\0\x02\x11\x01\x03\x11\x01";
        let long = [&b"\xFF\xE2\xFF\xFF"[..], &[0xFF; 65_533]].concat();
        let picture = [b"\xFF\xD8", &jfif[..], &long.repeat(20), frame].concat();
        let whole = jpeg(&picture).unwrap();
        assert_eq!((whole.width, whole.height), (64, 48));
        assert_eq!(whole.aspect, Some((2, 1)));
        let (found, left) = find(&picture, picture.len(), 100);
        assert_eq!(found, Some(whole));
        assert!((70..90).contains(&left), "{left}");
        assert_eq!(find(&picture, picture.len() - 1, 100).0, None);
        assert_eq!(find(&picture, picture.len(), 5), (None, 0));
        let short = [b"\xFF\xD8", &b"\xFF\xE2\0\x02".repeat(5_000)[..], frame].concat();
        assert_eq!(find(&short, short.len(), 4), (None, 0));
        assert!(find(&short, short.len(), 6).0.is_some());

        let chunk = |name: &[u8; 4], data: &[u8]| {
            let len = u32::try_from(data.len()).unwrap().to_be_bytes();
            [&len, name, data, &[0; 4]].concat()
        };
        let picture = [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            chunk(b"IHDR", &[0, 0, 0, 64, 0, 0, 0, 48, 8, 6, 0, 0, 0]),
            chunk(b"tEXt", &[0; 2_000_000]),
            chunk(b"pHYs", &[0, 0, 0, 2, 0, 0, 0, 4, 1]),
            chunk(b"sRGB", &[0]).repeat(9),
            chunk(b"IDAT", &[0; 9]),
        ];
        let picture = picture.concat();
        let whole = png(&picture).unwrap();
        assert!(whole.srgb && whole.aspect == Some((1, 2)));
        assert_eq!(find(&picture, picture.len(), 2), (Some(whole), 0));
        let (found, _) = find(&picture, 1_000, 9);
        assert_eq!(found.map(|p| (p.width, p.srgb)), Some((64, false)));
        assert_eq!(find(b"BM\0\0\0\0", 6, 9).0, None);
        assert_eq!(find(b"\xFF\xD8", 2, 9).0, None);
    }
}
