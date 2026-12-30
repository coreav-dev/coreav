//! Windows bitmaps with a 40-byte BITMAPINFOHEADER and 24-bit BI_RGB pixels.

use coreav_frame::{Picture, PixelFormat};

use crate::Error;

const HEADER: usize = 54;

/// The headers of a bitmap of this size, and the bytes of a row and of a row
/// with its padding.
fn header(picture: &Picture) -> Result<([u8; HEADER], usize, usize), Error> {
    if picture.format() != PixelFormat::Rgb24 {
        return Err(Error::Encode("BMP input must be RGB24".into()));
    }
    let bad = || Error::Encode("BMP dimensions or file size exceed the format".into());
    let width = i32::try_from(picture.width()).map_err(|_| bad())?;
    let height = i32::try_from(picture.height()).map_err(|_| bad())?;
    let row = picture.width().checked_mul(3).ok_or_else(bad)?;
    let stride = row.checked_add(3).ok_or_else(bad)? & !3;
    let pixels = stride.checked_mul(picture.height()).ok_or_else(bad)?;
    let size = pixels.checked_add(54).ok_or_else(bad)?;
    let fields = (b"BM".iter().copied())
        .chain(size.to_le_bytes())
        .chain([0; 4])
        .chain(54u32.to_le_bytes())
        .chain(40u32.to_le_bytes())
        .chain(width.to_le_bytes())
        .chain(height.to_le_bytes())
        .chain(1u16.to_le_bytes())
        .chain(24u16.to_le_bytes())
        .chain(0u32.to_le_bytes())
        .chain(pixels.to_le_bytes())
        .chain([0; 16]);
    let mut header = [0; HEADER];
    for (to, from) in header.iter_mut().zip(fields) {
        *to = from;
    }
    let whole = |bytes: u32| usize::try_from(bytes).map_err(|_| bad());
    Ok((header, whole(row)?, whole(stride)?))
}

/// The headers of the bitmap whose samples `picture` holds as they lie in the
/// file. `None` where the file's rows need padding.
pub fn headers(picture: &Picture) -> Result<Option<[u8; HEADER]>, Error> {
    let (header, row, stride) = header(picture)?;
    Ok((row == stride).then_some(header))
}

/// Encodes RGB samples as a bottom-up, DWORD-aligned Windows bitmap.
pub fn encode(picture: &Picture) -> Result<Vec<u8>, Error> {
    let (header, row, stride) = header(picture)?;
    let mut out = Vec::new();
    let height = picture.plane_rows(0).map_or(0, |(rows, _)| rows);
    out.try_reserve_exact(stride.saturating_mul(height).saturating_add(HEADER))
        .map_err(|_| Error::Encode("out of memory for BMP".into()))?;
    out.extend_from_slice(&header);
    for y in (0..height).rev() {
        let start = out.len();
        out.extend_from_slice(
            picture
                .row(0, y)
                .ok_or_else(|| Error::Encode("BMP row".into()))?,
        );
        blue_first(out.get_mut(start..).unwrap_or_default());
        out.extend((row..stride).map(|_| 0));
    }
    Ok(out)
}

/// Turns the samples of `picture` into those of its bitmap in place, and gives
/// the headers to write before them. `None`, with `picture` as it was, where
/// the bitmap's rows need padding or the picture's have some.
pub fn encode_in_place(picture: &mut Picture) -> Result<Option<[u8; HEADER]>, Error> {
    let (header, row, stride) = header(picture)?;
    if row != stride || picture.planes().iter().any(|p| p.stride() != row) {
        return Ok(None);
    }
    let height = picture.plane_rows(0).map_or(0, |(rows, _)| rows);
    let missing = || Error::Encode("BMP row".into());
    let mut above = vec![0; row];
    let mut below = vec![0; row];
    for y in 0..height.div_ceil(2) {
        let last = height - 1 - y;
        above.copy_from_slice(picture.row(0, y).ok_or_else(missing)?);
        below.copy_from_slice(picture.row(0, last).ok_or_else(missing)?);
        blue_first(&mut above);
        blue_first(&mut below);
        for (y, from) in [(y, &below), (last, &above)] {
            let to = picture.row_mut(0, y).ok_or_else(missing)?;
            to.copy_from_slice(from);
        }
    }
    Ok(Some(header))
}

fn blue_first(row: &mut [u8]) {
    for pixel in row.chunks_exact_mut(3) {
        pixel.reverse();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_up_bgr_rows_keep_pixels_and_align_to_dwords() {
        for width in 1..=5 {
            let mut picture = Picture::zeroed(width, 3, PixelFormat::Rgb24).unwrap();
            for y in 0..3 {
                for (x, byte) in picture.row_mut(0, y).unwrap().iter_mut().enumerate() {
                    *byte = (y * 51 + x * 3) as u8;
                }
            }
            let bmp = encode(&picture).unwrap();
            let number = |offset| u32::from_le_bytes(bmp[offset..offset + 4].try_into().unwrap());
            let stride = (width as usize * 3 + 3) & !3;
            assert_eq!(&bmp[..2], b"BM");
            assert_eq!(number(2) as usize, bmp.len());
            assert_eq!(number(10), 54);
            assert_eq!(number(14), 40);
            assert_eq!(number(18), width);
            assert_eq!(number(22), 3);
            assert_eq!(&bmp[26..30], &[1, 0, 24, 0]);
            assert_eq!(number(30), 0);
            assert_eq!(number(34) as usize, stride * 3);
            for (y, row) in bmp[54..].chunks_exact(stride).rev().enumerate() {
                let actual: Vec<_> = row[..width as usize * 3]
                    .chunks_exact(3)
                    .flat_map(|p| p.iter().rev().copied())
                    .collect();
                assert_eq!(actual, picture.row(0, y).unwrap());
                assert!(row[width as usize * 3..].iter().all(|v| *v == 0));
            }
            let before = picture.clone();
            match encode_in_place(&mut picture).unwrap() {
                Some(header) => {
                    assert_eq!(width, 4);
                    let mut whole = header.to_vec();
                    picture.write_packed(&mut whole).unwrap();
                    assert_eq!(whole, bmp);
                }
                None => assert_eq!(picture, before),
            }
        }
        assert!(encode(&Picture::zeroed(1, 1, PixelFormat::Rgba).unwrap()).is_err());
    }
}
