//! A PNG writer (ISO/IEC 15948): RGB, RGBA and 8/16-bit monochrome, one IDAT of a zlib stream
//! (RFC 1950) compressed with `miniz_oxide`, each row with the filter of
//! the smallest sum of absolute differences (the heuristic the PNG
//! specification suggests, 12.8). Its input is CoreAV's own pixels.

use coreav_frame::{Chroma, Picture, PixelFormat};
#[cfg(any(feature = "native-h264", test))]
use std::io::Write;

use crate::Error;
#[cfg(any(feature = "native-h264", test))]
use crate::image::{BoundedOutput, output_limit};

pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// The deflate level (`docs/design/thumbnails.md`, "Formats"): about as
/// fast as level 1, with files a few percent larger than level 6's.
const LEVEL: u8 = 3;

/// Encodes RGB, RGBA or 8/16-bit monochrome samples as PNG, without loss.
pub fn encode(picture: &Picture) -> Result<Vec<u8>, Error> {
    encode_with_aspect(picture, None)
}

/// Encodes the same samples with an optional pixel width-to-height ratio.
pub fn encode_with_aspect(picture: &Picture, aspect: Option<(u64, u64)>) -> Result<Vec<u8>, Error> {
    let (depth, color, step) = match picture.format() {
        PixelFormat::Rgb24 => (8, 2, 3),
        PixelFormat::Rgba => (8, 6, 4),
        PixelFormat::Yuv {
            chroma: Chroma::Mono,
            depth: 8,
        } => (8, 0, 1),
        PixelFormat::Yuv {
            chroma: Chroma::Mono,
            depth: 16,
        } => (16, 0, 2),
        _ => {
            return Err(Error::Encode(
                "PNG input must be RGB, RGBA or 8/16-bit monochrome".into(),
            ));
        }
    };
    let mut packed = Vec::new();
    if depth == 16 {
        picture.write_packed(&mut packed)?;
        for sample in packed.chunks_exact_mut(2) {
            sample.reverse();
        }
    }
    let (w, h) = (picture.width(), picture.height());
    let filtered = filtered(picture, step, (depth == 16).then_some(packed.as_slice()))?;
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&filtered, LEVEL);
    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[depth, color, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    if let Some((width, height)) = aspect {
        let ratio = coreav_isobmff::Rational::new(i128::from(width), height)
            .filter(|r| r.num > 0)
            .ok_or_else(|| Error::Encode("PNG pixel aspect ratio".into()))?;
        let x =
            u32::try_from(ratio.den).map_err(|_| Error::Encode("PNG pixel aspect ratio".into()))?;
        let y =
            u32::try_from(ratio.num).map_err(|_| Error::Encode("PNG pixel aspect ratio".into()))?;
        let mut phys = Vec::with_capacity(9);
        phys.extend_from_slice(&x.to_be_bytes());
        phys.extend_from_slice(&y.to_be_bytes());
        phys.push(0);
        chunk(&mut out, b"pHYs", &phys);
    }
    chunk(&mut out, b"IDAT", &compressed);
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn filtered(picture: &Picture, step: usize, packed: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let h = picture.height();
    let row_bytes = picture.plane_rows(0).map_or(0, |(_, b)| b);
    let mut filtered = Vec::new();
    filtered
        .try_reserve_exact(
            picture
                .packed_len()
                .saturating_add(picture.plane_rows(0).map_or(0, |r| r.0)),
        )
        .map_err(|_| Error::Encode("out of memory".into()))?;
    let zero = vec![0u8; row_bytes];
    let mut previous: &[u8] = &zero;
    let mut candidate = vec![0u8; row_bytes];
    let mut best = vec![0u8; row_bytes];
    for y in 0..usize::try_from(h).map_err(|_| Error::Encode("PNG height".into()))? {
        let row = if let Some(packed) = packed {
            packed.get(y.saturating_mul(row_bytes)..y.saturating_add(1).saturating_mul(row_bytes))
        } else {
            picture.row(0, y)
        }
        .ok_or_else(|| Error::Encode("PNG row".into()))?;
        let mut best_type = 0u8;
        let mut best_cost = u64::MAX;
        for filter in 0..5u8 {
            let cost = apply(filter, row, previous, &mut candidate, step);
            if cost < best_cost {
                best_cost = cost;
                best_type = filter;
                std::mem::swap(&mut best, &mut candidate);
            }
        }
        filtered.push(best_type);
        filtered.extend_from_slice(&best);
        previous = row;
    }
    Ok(filtered)
}

#[cfg(any(feature = "native-h264", test))]
pub(crate) fn encode_bounded(picture: &Picture, out: &mut BoundedOutput) -> Result<(), Error> {
    use miniz_oxide::deflate::core::{
        CompressorOxide, TDEFLFlush, TDEFLStatus, compress, create_comp_flags_from_zip_params,
    };

    let capacity = out.remaining().checked_sub(57).ok_or_else(output_limit)?;
    if picture.format() != PixelFormat::Rgb24 {
        return Err(Error::Encode("PNG input must be RGB".into()));
    }
    let filtered = filtered(picture, 3, None)?;
    let mut compressed = Vec::new();
    compressed
        .try_reserve_exact(capacity)
        .map_err(|_| output_limit())?;
    compressed.resize(capacity, 0);
    let mut compressor =
        CompressorOxide::new(create_comp_flags_from_zip_params(i32::from(LEVEL), 1, 0));
    let (status, consumed, written) = compress(
        &mut compressor,
        &filtered,
        &mut compressed,
        TDEFLFlush::Finish,
    );
    if status != TDEFLStatus::Done || consumed != filtered.len() {
        return Err(output_limit());
    }
    compressed.truncate(written);
    drop(compressor);
    drop(filtered);
    let mut ihdr = [0u8; 13];
    for (slot, byte) in ihdr.iter_mut().zip(
        picture
            .width()
            .to_be_bytes()
            .into_iter()
            .chain(picture.height().to_be_bytes())
            .chain([8, 2, 0, 0, 0]),
    ) {
        *slot = byte;
    }
    let io = |e: std::io::Error| Error::Encode(format!("PNG: {e}"));
    out.write_all(&SIGNATURE).map_err(io)?;
    write_chunk(out, b"IHDR", &ihdr).map_err(io)?;
    write_chunk(out, b"IDAT", &compressed).map_err(io)?;
    write_chunk(out, b"IEND", &[]).map_err(io)?;
    Ok(())
}

#[cfg(any(feature = "native-h264", test))]
fn write_chunk(out: &mut impl Write, kind: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    let len =
        u32::try_from(data.len()).map_err(|_| std::io::Error::other("PNG chunk is too large"))?;
    out.write_all(&len.to_be_bytes())?;
    out.write_all(kind)?;
    out.write_all(data)?;
    let crc = !crc_bytes(crc_bytes(u32::MAX, kind), data);
    out.write_all(&crc.to_be_bytes())
}

trait AbsI8 {
    fn unsigned_abs_i8(self) -> u8;
}

impl AbsI8 for u8 {
    /// The byte read as a signed difference, made positive.
    fn unsigned_abs_i8(self) -> u8 {
        i8::from_ne_bytes([self]).unsigned_abs()
    }
}

/// Filters `row` with filter type `filter` (12.2, 9.2) into `out`, and sums
/// the absolute differences.
fn apply(filter: u8, row: &[u8], previous: &[u8], out: &mut [u8], step: usize) -> u64 {
    let rows = (row, previous);
    match filter {
        1 => filter_row(rows, out, step, |a, _, _| a),
        2 => filter_row(rows, out, step, |_, b, _| b),
        3 => filter_row(rows, out, step, |a, b, _| (a & b) + ((a ^ b) >> 1)),
        4 => filter_row(rows, out, step, paeth),
        _ => filter_row(rows, out, step, |_, _, _| 0),
    }
}

/// [`apply`] for one `predictor` of a byte from those left of it, above it,
/// and above and left. The loop has no branches, so that the compiler works
/// on many bytes at once.
#[inline(always)]
fn filter_row(
    (row, previous): (&[u8], &[u8]),
    out: &mut [u8],
    step: usize,
    predictor: impl Fn(u8, u8, u8) -> u8,
) -> u64 {
    // A sum of this many differences fits a `u32`.
    const BLOCK: usize = 1 << 12;
    let left = [0; 8];
    let left = left.get(..step).unwrap_or(&left);
    let (first, rest) = out.split_at_mut(step.min(out.len()));
    let (above, row_rest) = (previous.get(step..), row.get(step..));
    let mut cost = 0u64;
    let mut run = |out: &mut [u8], x: &[u8], a: &[u8], b: &[u8], c: &[u8]| {
        let mut sum = 0u32;
        for ((((o, x), a), b), c) in out.iter_mut().zip(x).zip(a).zip(b).zip(c) {
            *o = x.wrapping_sub(predictor(*a, *b, *c));
            sum += u32::from(o.unsigned_abs_i8());
        }
        cost += u64::from(sum);
    };
    run(first, row, left, previous, left);
    let blocks = (rest.chunks_mut(BLOCK))
        .zip(row_rest.unwrap_or(&[]).chunks(BLOCK))
        .zip(row.chunks(BLOCK))
        .zip(above.unwrap_or(&[]).chunks(BLOCK))
        .zip(previous.chunks(BLOCK));
    for ((((out, x), a), b), c) in blocks {
        run(out, x, a, b, c);
    }
    cost
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (x, y, z) = (i16::from(a), i16::from(b), i16::from(c));
    let (pa, pb, pc) = ((y - z).abs(), (x - z).abs(), (x + y - 2 * z).abs());
    let above = if pb <= pc { b } else { c };
    if (pa <= pb) & (pa <= pc) { a } else { above }
}

pub(crate) fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(out.get(start..).unwrap_or(&[]));
    out.extend_from_slice(&crc.to_be_bytes());
}

/// CRC-32 of ISO 3309 as PNG uses it (annex D).
fn crc32(data: &[u8]) -> u32 {
    !crc_bytes(u32::MAX, data)
}

/// What each value of a byte adds to a CRC, by how many bytes follow it in a
/// block of eight.
#[cfg(not(target_family = "wasm"))]
static CRC_TABLES: [[u32; 256]; 8] = crc_tables();
/// Made at the first use: the tables do not compress, and a WebAssembly module
/// is downloaded.
#[cfg(target_family = "wasm")]
static CRC_TABLES: std::sync::LazyLock<[[u32; 256]; 8]> = std::sync::LazyLock::new(crc_tables);

const fn crc_tables() -> [[u32; 256]; 8] {
    let mut table = [0; 256];
    let mut entries: &mut [u32] = &mut table;
    let mut value = 0;
    while let Some((entry, next)) = entries.split_first_mut() {
        *entry = value;
        entries = next;
        value += 1;
    }
    let mut tables = [[0; 256]; 8];
    let mut rest: &mut [[u32; 256]] = &mut tables;
    while let Some((first, more)) = rest.split_first_mut() {
        let mut entries: &mut [u32] = &mut table;
        while let Some((entry, next)) = entries.split_first_mut() {
            let mut bit = 0;
            while bit < 8 {
                *entry = if *entry & 1 != 0 {
                    (*entry >> 1) ^ 0xEDB8_8320
                } else {
                    *entry >> 1
                };
                bit += 1;
            }
            entries = next;
        }
        *first = table;
        rest = more;
    }
    tables
}

fn crc_bytes(mut crc: u32, data: &[u8]) -> u32 {
    let entry = |table: &[u32; 256], byte: u8| table.get(usize::from(byte)).copied().unwrap_or(0);
    let tables: &[[u32; 256]; 8] = &CRC_TABLES;
    let [one, ..] = tables;
    let blocks = data.chunks_exact(8);
    let rest = blocks.remainder();
    for block in blocks {
        let start = crc.to_le_bytes();
        let bytes = block.iter().zip(start.iter().chain(&[0; 4]));
        crc = (bytes.zip(tables.iter().rev())).fold(0, |crc, ((byte, start), table)| {
            crc ^ entry(table, byte ^ start)
        });
    }
    for byte in rest {
        let [low, ..] = crc.to_le_bytes();
        crc = (crc >> 8) ^ entry(one, low ^ byte);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_of_iend() {
        // The CRC every PNG ends with.
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
    }

    /// The CRC of annex D, a bit at a time, for data of every length up to
    /// four blocks.
    #[test]
    fn crc_of_blocks_is_the_crc_of_their_bits() {
        let data: Vec<u8> = (0..32u8).map(|n| n.wrapping_mul(151) ^ 0x5A).collect();
        for end in 0..=data.len() {
            let mut crc = u32::MAX;
            for byte in &data[..end] {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 * (crc & 1));
                }
            }
            assert_eq!(crc32(&data[..end]), !crc, "{end} bytes");
        }
    }

    /// Filters of a byte (9.2), as the specification states them.
    #[test]
    fn filters_are_those_of_the_specification() {
        let specified = |filter: u8, a: u8, b: u8, c: u8| {
            let (x, y, z) = (i32::from(a), i32::from(b), i32::from(c));
            let distance = |value: i32| (x + y - z - value).abs();
            let nearest = [a, b, c]
                .into_iter()
                .min_by_key(|v| distance(i32::from(*v)))
                .unwrap();
            [0, a, b, ((x + y) / 2) as u8, nearest][usize::from(filter)]
        };
        let sample = |n: usize| (n * n * 29 + n * 7) as u8 ^ (n >> 3) as u8;
        for step in [1, 2, 3, 4] {
            for pixels in [1, 2, 7, 33, 3000] {
                let len = step * pixels;
                let row: Vec<u8> = (0..len).map(sample).collect();
                let previous: Vec<u8> = (0..len).map(|n| sample(n + 5) / 3).collect();
                for filter in 0..5 {
                    let mut got = vec![0; len];
                    let cost = apply(filter, &row, &previous, &mut got, step);
                    let left = |row: &[u8], i: usize| i.checked_sub(step).map_or(0, |i| row[i]);
                    let want: Vec<u8> = (0..len)
                        .map(|i| {
                            let around = (left(&row, i), previous[i], left(&previous, i));
                            row[i].wrapping_sub(specified(filter, around.0, around.1, around.2))
                        })
                        .collect();
                    assert!(
                        got == want,
                        "filter {filter}, {step} bytes, {pixels} pixels"
                    );
                    let sum: u64 = want
                        .iter()
                        .map(|b| u64::from((*b as i8).unsigned_abs()))
                        .sum();
                    assert_eq!(cost, sum);
                }
            }
        }
    }

    #[test]
    fn bounded_png_keeps_its_rgb_only_profile() {
        for format in [
            PixelFormat::Rgba,
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 8,
            },
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 16,
            },
        ] {
            let picture = Picture::zeroed(5, 3, format).expect("picture");
            let encoder = crate::BuiltinEncoder {
                format: crate::ImageFormat::Png,
                quality: 91,
            };
            assert!(encoder.encode_bounded(&picture, 4 << 20).is_err());
            assert!(encode(&picture).is_ok());
        }
    }

    #[test]
    fn round_trips_through_inflate() {
        let mut p = Picture::zeroed(5, 3, PixelFormat::Rgb24).expect("picture");
        for y in 0..3 {
            for (x, b) in p.row_mut(0, y).expect("row").iter_mut().enumerate() {
                *b = (x * 17 + y * 31) as u8;
            }
        }
        let png = encode(&p).expect("png");
        assert!(png.starts_with(&SIGNATURE));
        // IDAT payload starts after signature (8), IHDR (25), length and type (8).
        let len = u32::from_be_bytes(png[33..37].try_into().expect("len")) as usize;
        let data = &png[41..41 + len];
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(data).expect("inflate");
        assert_eq!(raw.len(), 3 * (1 + 15));
        // Undo the filters and compare.
        let mut prev = vec![0u8; 15];
        for (y, line) in raw.chunks(16).enumerate() {
            let mut out = vec![0u8; 15];
            for i in 0..15 {
                let a = if i >= 3 { out[i - 3] } else { 0 };
                let b = prev[i];
                let c = if i >= 3 { prev[i - 3] } else { 0 };
                let pred = match line[0] {
                    1 => a,
                    2 => b,
                    3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                    4 => paeth(a, b, c),
                    _ => 0,
                };
                out[i] = line[1 + i].wrapping_add(pred);
            }
            assert_eq!(Some(out.as_slice()), p.row(0, y));
            prev = out;
        }
    }

    #[test]
    fn every_supported_layout_keeps_its_samples() {
        for (format, depth, color, step) in [
            (PixelFormat::Rgb24, 8, 2, 3),
            (PixelFormat::Rgba, 8, 6, 4),
            (
                PixelFormat::Yuv {
                    chroma: Chroma::Mono,
                    depth: 8,
                },
                8,
                0,
                1,
            ),
            (
                PixelFormat::Yuv {
                    chroma: Chroma::Mono,
                    depth: 16,
                },
                16,
                0,
                2,
            ),
        ] {
            let mut picture = Picture::zeroed(5, 3, format).unwrap();
            for y in 0..3 {
                for (x, byte) in picture.row_mut(0, y).unwrap().iter_mut().enumerate() {
                    *byte = (x * 39 + y * 71) as u8;
                }
            }
            let png = encode_with_aspect(&picture, Some((4, 3))).unwrap();
            assert_eq!(&png[24..26], &[depth, color]);
            let mut offset = 8;
            let mut raw = Vec::new();
            let mut phys = None;
            while offset < png.len() {
                let len = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
                let kind = &png[offset + 4..offset + 8];
                let data = &png[offset + 8..offset + 8 + len];
                let crc = u32::from_be_bytes(
                    png[offset + 8 + len..offset + 12 + len].try_into().unwrap(),
                );
                assert_eq!(crc32(&png[offset + 4..offset + 8 + len]), crc);
                if kind == b"IDAT" {
                    raw = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
                }
                if kind == b"pHYs" {
                    phys = Some(data.to_vec());
                }
                offset += len + 12;
            }
            assert_eq!(phys.unwrap(), [0, 0, 0, 3, 0, 0, 0, 4, 0]);
            let bytes = picture.plane_rows(0).unwrap().1;
            let mut previous = vec![0u8; bytes];
            let mut actual = Vec::new();
            for line in raw.chunks_exact(bytes + 1) {
                let mut row = vec![0u8; bytes];
                for i in 0..bytes {
                    let a = if i >= step { row[i - step] } else { 0 };
                    let b = previous[i];
                    let c = if i >= step { previous[i - step] } else { 0 };
                    let predictor = match line[0] {
                        0 => 0,
                        1 => a,
                        2 => b,
                        3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                        4 => paeth(a, b, c),
                        _ => panic!("filter"),
                    };
                    row[i] = line[i + 1].wrapping_add(predictor);
                }
                actual.extend_from_slice(&row);
                previous = row;
            }
            if depth == 16 {
                for sample in actual.chunks_exact_mut(2) {
                    sample.reverse();
                }
            }
            let mut expected = Vec::new();
            picture.write_packed(&mut expected).unwrap();
            assert_eq!(actual, expected, "{format:?}");
        }
    }
}
