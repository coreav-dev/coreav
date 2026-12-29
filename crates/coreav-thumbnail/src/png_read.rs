//! A PNG reader (ISO/IEC 15948) for the 8-bit RGB and RGBA files that
//! programs write as the frames of a video. It takes only files whose picture
//! is the samples and, at most, a pixel shape: a file that states colours, an
//! orientation or anything else a video would have to carry is refused, and
//! so is a damaged one.

use std::sync::Arc;

use coreav_frame::{Picture, PixelFormat, Plane};

use crate::MAX_SIDE;
use crate::png::SIGNATURE;

/// The samples of a PNG file.
#[derive(Clone, Debug)]
pub struct PngImage {
    /// The samples as `Rgb24` or `Rgba`.
    pub picture: Picture,
    /// Whether the file states square pixels, rather than nothing.
    pub square: bool,
}

struct Header {
    width: u32,
    height: u32,
    /// Bytes of a pixel: 3, or 4 with alpha.
    step: usize,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at.checked_add(4)?)?;
    four.try_into().ok().map(u32::from_be_bytes)
}

fn header(data: &[u8]) -> Result<Header, &'static str> {
    let cut = "a PNG file with a header of another length";
    let [depth, colour, 0, 0, interlace] = *data.get(8..).ok_or(cut)? else {
        return Err(cut);
    };
    let (width, height) = word(data, 0).zip(word(data, 4)).ok_or(cut)?;
    let step = match (depth, colour, interlace) {
        (8, 2, 0) => 3,
        (8, 6, 0) => 4,
        _ => return Err("a PNG file other than 8-bit RGB or RGBA without interlacing"),
    };
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err("a PNG file of this size");
    }
    Ok(Header {
        width,
        height,
        step,
    })
}

/// Whether the pixels are stated to be square. FFmpeg takes other shapes
/// (11.3.5.3) for their inverse, so they are left to it.
fn square(data: &[u8]) -> Result<bool, &'static str> {
    let (x, y) = word(data, 0)
        .zip(word(data, 4))
        .filter(|_| data.len() == 9)
        .ok_or("a PNG file with a damaged pHYs chunk")?;
    if x == 0 || y == 0 {
        return Ok(false);
    }
    if x != y || i32::try_from(x).is_err() {
        return Err("a PNG file whose pixels are not square");
    }
    Ok(true)
}

/// Reads PNG files one after the other. The memory of a picture is used again
/// once the picture is dropped.
#[derive(Debug, Default)]
pub struct PngReader {
    /// The rows of the last file, each led by its filter type.
    rows: Arc<Vec<u8>>,
    compressed: Vec<u8>,
}

impl PngReader {
    /// Reads a whole PNG file whose samples take at most `max_bytes`, or says
    /// why it is not taken. Checksums of chunks are not compared.
    pub fn read(&mut self, bytes: &[u8], max_bytes: u64) -> Result<PngImage, &'static str> {
        self.compressed.clear();
        let (header, square) = chunks(bytes, max_bytes, &mut self.compressed)?;
        let picture = self.samples(&header).ok_or("a damaged PNG file")?;
        Ok(PngImage { picture, square })
    }

    fn samples(&mut self, header: &Header) -> Option<Picture> {
        let width = usize::try_from(header.width).ok()?;
        let height = usize::try_from(header.height).ok()?;
        let row = width.checked_mul(header.step)?;
        let line = row.checked_add(1)?;
        let size = line.checked_mul(height)?;
        if Arc::get_mut(&mut self.rows).is_none() {
            self.rows = Arc::default();
        }
        let rows = Arc::get_mut(&mut self.rows)?;
        rows.resize(size, 0);
        let stream = std::iter::once(self.compressed.as_slice());
        let read = miniz_oxide::inflate::decompress_slice_iter_to_slice(rows, stream, true, false);
        if read != Ok(size) {
            return None;
        }
        let first = vec![0; row];
        let mut previous: &[u8] = &first;
        for line in rows.chunks_exact_mut(line) {
            let (filter, line) = line.split_first_mut()?;
            restore(*filter, line, previous, header.step)?;
            previous = line;
        }
        let format = if header.step == 3 {
            PixelFormat::Rgb24
        } else {
            PixelFormat::Rgba
        };
        let planes = vec![Plane::shared(self.rows.clone(), 1..size, line)];
        Picture::new(header.width, header.height, format, planes).ok()
    }
}

/// Reads all chunks, puts the compressed samples into `compressed`, and
/// returns the header and whether the file states square pixels.
fn chunks(
    bytes: &[u8],
    max_bytes: u64,
    compressed: &mut Vec<u8>,
) -> Result<(Header, bool), &'static str> {
    let cut = "a damaged PNG file";
    let mut rest = bytes
        .strip_prefix(&SIGNATURE)
        .ok_or("a file that is not PNG")?;
    let mut found: Option<Header> = None;
    let mut stated = None;
    let header = loop {
        let length = word(rest, 0)
            .and_then(|length| usize::try_from(length).ok())
            .ok_or(cut)?;
        let kind = rest.get(4..8).ok_or(cut)?;
        let end = length.checked_add(8).ok_or(cut)?;
        let data = rest.get(8..end).ok_or(cut)?;
        rest = rest.get(end..).and_then(|r| r.get(4..)).ok_or(cut)?;
        match (kind, &found) {
            (b"IHDR", None) => found = Some(header(data)?),
            (b"IHDR", Some(_)) | (_, None) => return Err(cut),
            (b"IDAT", _) => compressed.extend_from_slice(data),
            (b"pHYs", _) if compressed.is_empty() && stated.is_none() => {
                stated = Some(square(data)?);
            }
            // FFmpeg reads an orientation from such text.
            (b"tEXt" | b"zTXt" | b"iTXt", _) if data.starts_with(b"Raw profile type ") => {
                return Err("a PNG file with a profile stored as text");
            }
            (
                b"PLTE" | b"bKGD" | b"hIST" | b"iTXt" | b"sBIT" | b"sPLT" | b"tEXt" | b"tIME"
                | b"tRNS" | b"zTXt",
                _,
            ) => {}
            (b"IEND", _) => break found.ok_or(cut)?,
            _ => return Err("a PNG file with colour, orientation or other extra data"),
        }
    };
    let step = u64::try_from(header.step).unwrap_or(u64::MAX);
    if u64::from(header.width) * u64::from(header.height) > max_bytes / step {
        return Err("a PNG file of this size");
    }
    if !rest.is_empty() {
        return Err("a PNG file with data after its end");
    }
    Ok((header, stated.unwrap_or(false)))
}

/// Reverses filter type `filter` (9.2) in place.
fn restore(filter: u8, line: &mut [u8], previous: &[u8], step: usize) -> Option<()> {
    match filter {
        0 => {}
        2 => {
            for (x, above) in line.iter_mut().zip(previous) {
                *x = x.wrapping_add(*above);
            }
        }
        4 if step == 3 => unpaeth::<3>(line, previous),
        4 => unpaeth::<4>(line, previous),
        1 | 3 => {
            let mut left = [0u8; 4];
            for (pixel, above) in line.chunks_exact_mut(step).zip(previous.chunks_exact(step)) {
                for ((x, b), a) in pixel.iter_mut().zip(above).zip(&mut left) {
                    let predictor = if filter == 1 { *a } else { a.midpoint(*b) };
                    *x = x.wrapping_add(predictor);
                    *a = *x;
                }
            }
        }
        _ => return None,
    }
    Some(())
}

/// The Paeth predictor (9.4) of the bytes left, above, and above and left.
/// The distances that 9.4 compares put `3c - a - b` below, between or above
/// `a` and `b`, so two comparisons without a branch are enough.
fn predicted(a: i16, b: i16, c: i16) -> i16 {
    let limit = 3 * c - a - b;
    let (least, most) = (a.min(b), a.max(b));
    let other = if most <= limit { least } else { c };
    if limit <= least { most } else { other }
}

/// Reverses filter type 4 for pixels of `N` bytes.
fn unpaeth<const N: usize>(line: &mut [u8], previous: &[u8]) {
    let (mut left, mut corner) = ([0i16; N], [0i16; N]);
    for (pixel, above) in line.chunks_exact_mut(N).zip(previous.chunks_exact(N)) {
        let terms = left.iter_mut().zip(&mut corner);
        for ((x, b), (a, c)) in pixel.iter_mut().zip(above).zip(terms) {
            let b = i16::from(*b);
            *x = x.wrapping_add(predicted(*a, b, *c) as u8);
            (*a, *c) = (i16::from(*x), b);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use crate::png::chunk;

    const LIMIT: u64 = 1 << 20;

    fn decode(bytes: &[u8], max_bytes: u64) -> Result<PngImage, &'static str> {
        PngReader::default().read(bytes, max_bytes)
    }

    /// A PNG file of `rows`, each led by its filter type, with `extra` chunks
    /// before and after the samples.
    fn file(
        size: (u32, u32),
        kind: [u8; 5],
        before: &[(&[u8; 4], &[u8])],
        rows: &[u8],
        after: &[(&[u8; 4], &[u8])],
    ) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        let sides = [size.0.to_be_bytes(), size.1.to_be_bytes()].concat();
        chunk(&mut out, b"IHDR", &[&sides, &kind[..]].concat());
        before
            .iter()
            .for_each(|(kind, data)| chunk(&mut out, kind, data));
        let data = miniz_oxide::deflate::compress_to_vec_zlib(rows, 6);
        data.chunks(9)
            .for_each(|part| chunk(&mut out, b"IDAT", part));
        after
            .iter()
            .for_each(|(kind, data)| chunk(&mut out, kind, data));
        chunk(&mut out, b"IEND", &[]);
        out
    }

    const RGB: [u8; 5] = [8, 2, 0, 0, 0];
    const RGBA: [u8; 5] = [8, 6, 0, 0, 0];

    fn small(
        before: &[(&[u8; 4], &[u8])],
        after: &[(&[u8; 4], &[u8])],
    ) -> Result<bool, &'static str> {
        let bytes = file((2, 1), RGB, before, &[0, 1, 2, 3, 4, 5, 6], after);
        let image = decode(&bytes, LIMIT)?;
        assert_eq!(image.picture.row(0, 0).unwrap(), [1, 2, 3, 4, 5, 6]);
        Ok(image.square)
    }

    #[test]
    fn every_filter_type_restores_its_row() {
        // The rows after filter 0 to 4 of 9.2, worked out by hand.
        let rows = [
            [0, 10, 20, 30, 40, 50, 60],
            [1, 10, 20, 30, 30, 30, 30],
            [2, 1, 1, 1, 1, 1, 1],
            [3, 1, 1, 1, 1, 1, 1],
            [4, 1, 1, 1, 1, 1, 1],
        ];
        let bytes = file((2, 5), RGB, &[], &rows.concat(), &[]);
        let picture = decode(&bytes, LIMIT).unwrap().picture;
        let expected: [[u8; 6]; 5] = [
            [10, 20, 30, 40, 50, 60],
            [10, 20, 30, 40, 50, 60],
            [11, 21, 31, 41, 51, 61],
            [6, 11, 16, 24, 32, 39],
            [7, 12, 17, 25, 33, 40],
        ];
        for (y, row) in expected.iter().enumerate() {
            assert_eq!(picture.row(0, y).unwrap(), row, "{y}");
        }
    }

    #[test]
    fn the_predictor_is_that_of_the_specification() {
        for a in 0..=255 {
            for b in 0..=255 {
                for c in 0..=255 {
                    let distance = |value: &i16| (a + b - c - value).abs();
                    let nearest = [a, b, c].into_iter().min_by_key(distance);
                    assert_eq!(Some(predicted(a, b, c)), nearest, "{a} {b} {c}");
                }
            }
        }
    }

    #[test]
    fn what_the_writer_writes_is_read_back() {
        let mut state = 1_u32;
        let mut noise = std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_be_bytes()[0] >> (state % 7)
        });
        for (format, step) in [(PixelFormat::Rgb24, 3), (PixelFormat::Rgba, 4)] {
            let samples: Vec<u8> = noise.by_ref().take(37 * 23 * step).collect();
            let planes = vec![Plane::new(samples.clone(), 37 * step)];
            let picture = Picture::new(37, 23, format, planes).unwrap();
            let bytes = crate::encode_png_with_aspect(&picture, Some((1, 1))).unwrap();
            let read = decode(&bytes, LIMIT).unwrap();
            assert!(read.square);
            let mut packed = Vec::new();
            read.picture.write_packed(&mut packed).unwrap();
            assert_eq!(packed, samples);
        }
    }

    /// Also after a larger file, and while an earlier picture is still kept.
    #[test]
    fn one_reader_reads_files_of_any_size() {
        let mut reader = PngReader::default();
        let mut kept = Vec::new();
        for (size, fill) in [((9, 7), 1), ((2, 1), 2), ((2, 1), 3), ((5, 9), 4)] {
            let line = [&[0][..], &vec![fill; size.0 as usize * 3]].concat();
            let rows = line.repeat(size.1 as usize);
            let bytes = file(size, RGB, &[], &rows, &[]);
            let picture = reader.read(&bytes, LIMIT).unwrap().picture;
            assert_eq!((picture.width(), picture.height()), size);
            if fill != 2 {
                kept.push((picture, fill));
            }
            assert!(reader.read(&bytes[..bytes.len() - 13], LIMIT).is_err());
        }
        for (picture, fill) in kept {
            assert!(picture.rows(0).flatten().all(|sample| *sample == fill));
        }
    }

    #[test]
    fn chunks_that_change_a_video_are_refused() {
        let shape = |x: u32, y: u32| [&x.to_be_bytes()[..], &y.to_be_bytes(), &[0]].concat();
        assert_eq!(small(&[], &[]), Ok(false));
        assert_eq!(
            small(&[(b"tEXt", b"Software\0x"), (b"tIME", &[0; 7])], &[]),
            Ok(false)
        );
        assert_eq!(
            small(&[(b"tRNS", &[0; 6]), (b"pHYs", &shape(9, 9))], &[]),
            Ok(true)
        );
        assert_eq!(small(&[(b"pHYs", &shape(0, 9))], &[]), Ok(false));
        assert!(small(&[(b"pHYs", &shape(4, 3))], &[]).is_err());
        assert!(small(&[(b"pHYs", &shape(1 << 31, 1 << 31))], &[]).is_err());
        assert!(small(&[(b"pHYs", &shape(1, 1)[..8])], &[]).is_err());
        assert!(small(&[], &[(b"pHYs", &shape(1, 1))]).is_err());
        for kind in [
            b"gAMA", b"cHRM", b"sRGB", b"cICP", b"iCCP", b"eXIf", b"cLLI", b"mDCV", b"ABCD",
        ] {
            assert!(small(&[(kind, &[0; 4])], &[]).is_err());
            assert!(small(&[], &[(kind, &[0; 4])]).is_err());
        }
        assert!(small(&[], &[(b"zTXt", b"Raw profile type exif\0\0")]).is_err());
    }

    #[test]
    fn other_kinds_sizes_and_damage_are_refused() {
        let rows = [0; 7];
        for kind in [
            [8, 0, 0, 0, 0],
            [8, 3, 0, 0, 0],
            [16, 2, 0, 0, 0],
            [8, 2, 0, 0, 1],
            [8, 2, 1, 0, 0],
        ] {
            assert!(decode(&file((2, 1), kind, &[], &rows, &[]), LIMIT).is_err());
        }
        assert!(decode(&file((2, 1), RGB, &[], &rows, &[]), 5).is_err());
        assert!(decode(&file((2, 1), RGB, &[], &rows, &[]), 6).is_ok());
        for size in [
            (0, 1),
            (2, 0),
            (2, 2),
            (1, 1),
            (MAX_SIDE + 1, 1),
            (u32::MAX, u32::MAX),
        ] {
            assert!(
                decode(&file(size, RGB, &[], &rows, &[]), u64::MAX).is_err(),
                "{size:?}"
            );
        }
        assert!(decode(&file((2, 1), RGB, &[], &[5, 0, 0, 0, 0, 0, 0], &[]), LIMIT).is_err());
        let whole = file((2, 1), RGBA, &[], &[1; 9], &[]);
        assert!(decode(&whole, LIMIT).is_ok());
        let deep = [16, 6, 0, 0, 0];
        assert!(decode(&file((2, 1), deep, &[], &[1; 9], &[]), LIMIT).is_err());
        for end in 0..whole.len() {
            assert!(decode(&whole[..end], LIMIT).is_err(), "{end}");
        }
        assert!(decode(&[&whole[..], b"\0"].concat(), LIMIT).is_err());
        // The compressed data ends with the checksum of the rows. A chunk's
        // checksum and the last chunk's 12 bytes follow it.
        let mut wrong = whole.clone();
        wrong[whole.len() - 17] ^= 1;
        assert!(decode(&wrong, LIMIT).is_err());
        for at in 0..whole.len() {
            for flipped in 0..8 {
                let mut bytes = whole.clone();
                bytes[at] ^= 1 << flipped;
                let _ = decode(&bytes, LIMIT);
            }
        }
    }
}
