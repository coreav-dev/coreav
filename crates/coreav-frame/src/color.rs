//! Colour description (ITU-T H.273 code points) and the Y'CbCr to R'G'B'
//! matrices.

/// Where chroma samples sit relative to luma samples (ITU-T H.273
/// `chroma_sample_loc_type`, the same numbering).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromaLocation {
    /// 0: horizontally with the left luma sample, vertically between rows
    /// (MPEG-2, H.264 and H.265's default for 4:2:0).
    Left,
    /// 1: centred between luma samples in both directions (JPEG).
    Center,
    /// 2: with the top-left luma sample.
    TopLeft,
    /// 3: horizontally centred, with the top row.
    Top,
    /// 4: with the bottom-left luma sample.
    BottomLeft,
    /// 5: horizontally centred, with the bottom row.
    Bottom,
}

impl ChromaLocation {
    /// The location for an H.273 `chroma_sample_loc_type`.
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Left,
            1 => Self::Center,
            2 => Self::TopLeft,
            3 => Self::Top,
            4 => Self::BottomLeft,
            5 => Self::Bottom,
            _ => return None,
        })
    }

    /// Position of chroma sample 0 in luma sample units, horizontally and
    /// vertically, for a subsampled direction.
    pub(crate) fn offsets(self) -> (f64, f64) {
        match self {
            Self::Left => (0.0, 0.5),
            Self::Center => (0.5, 0.5),
            Self::TopLeft => (0.0, 0.0),
            Self::Top => (0.5, 0.0),
            Self::BottomLeft => (0.0, 1.0),
            Self::Bottom => (0.5, 1.0),
        }
    }
}

/// A colour description: ITU-T H.273 code points as stored, `None` where
/// nothing signals them, plus the range and the chroma location.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorInfo {
    /// `colour_primaries`.
    pub primaries: Option<u8>,
    /// `transfer_characteristics`.
    pub transfer: Option<u8>,
    /// `matrix_coefficients`.
    pub matrix: Option<u8>,
    /// Full range (`true`) or limited range (`false`).
    pub full_range: Option<bool>,
    /// Chroma sample location.
    pub chroma_location: Option<ChromaLocation>,
}

impl ColorInfo {
    /// Each field of `self`, or `other`'s where `self` has none.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        Self {
            primaries: self.primaries.or(other.primaries),
            transfer: self.transfer.or(other.transfer),
            matrix: self.matrix.or(other.matrix),
            full_range: self.full_range.or(other.full_range),
            chroma_location: self.chroma_location.or(other.chroma_location),
        }
    }
}

/// How Y'CbCr samples convert to R'G'B' (`docs/design/thumbnails.md`,
/// "Colour conversion").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Matrix {
    /// R' = Y' + `cr_r`·Pr, G' = Y' − `cb_g`·Pb − `cr_g`·Pr, B' = Y' + `cb_b`·Pb.
    Kr {
        cr_r: f64,
        cb_g: f64,
        cr_g: f64,
        cb_b: f64,
    },
    /// YCgCo (H.273 matrix 8).
    YCgCo,
    /// The planes are G, B and R (H.273 matrix 0).
    Identity,
}

impl Matrix {
    /// The matrix for a `matrix_coefficients` code point. Unspecified (2),
    /// absent and code points without a fixed matrix are BT.601, as FFmpeg
    /// converts them; BT.2020 constant luminance (10) is converted as
    /// non-constant luminance.
    pub(crate) fn from_code(code: Option<u8>) -> Self {
        let (kr, kb) = match code {
            Some(0) => return Self::Identity,
            Some(8) => return Self::YCgCo,
            Some(1) => (0.2126, 0.0722),
            Some(4) => (0.30, 0.11),
            Some(7) => (0.212, 0.087),
            Some(9 | 10) => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        let kg = 1.0 - kr - kb;
        Self::Kr {
            cr_r: 2.0 * (1.0 - kr),
            cb_g: 2.0 * kb * (1.0 - kb) / kg,
            cr_g: 2.0 * kr * (1.0 - kr) / kg,
            cb_b: 2.0 * (1.0 - kb),
        }
    }
}

/// Scale and offset that map a sample of depth `depth` to the nominal
/// range: Y' in 0 to 1 and Pb, Pr in −0.5 to 0.5.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Levels {
    pub(crate) luma_offset: f64,
    pub(crate) luma_scale: f64,
    pub(crate) chroma_offset: f64,
    pub(crate) chroma_scale: f64,
}

impl Levels {
    pub(crate) fn new(depth: u8, full_range: bool) -> Self {
        let unit = f64::from(1u16 << (depth.clamp(8, 16) - 8));
        let max = 256.0 * unit - 1.0;
        if full_range {
            Self {
                luma_offset: 0.0,
                luma_scale: 1.0 / max,
                chroma_offset: 128.0 * unit,
                chroma_scale: 1.0 / max,
            }
        } else {
            Self {
                luma_offset: 16.0 * unit,
                luma_scale: 1.0 / (219.0 * unit),
                chroma_offset: 128.0 * unit,
                chroma_scale: 1.0 / (224.0 * unit),
            }
        }
    }
}

/// Converts one pixel (samples at the source depth) to 8-bit
/// R'G'B'.
#[inline]
pub(crate) fn to_rgb8(matrix: Matrix, levels: Levels, a: f64, b: f64, c: f64) -> [u8; 3] {
    let (r, g, bl) = match matrix {
        Matrix::Kr {
            cr_r,
            cb_g,
            cr_g,
            cb_b,
        } => {
            let y = (a - levels.luma_offset) * levels.luma_scale;
            let pb = (b - levels.chroma_offset) * levels.chroma_scale;
            let pr = (c - levels.chroma_offset) * levels.chroma_scale;
            (y + cr_r * pr, y - cb_g * pb - cr_g * pr, y + cb_b * pb)
        }
        Matrix::YCgCo => {
            let y = (a - levels.luma_offset) * levels.luma_scale;
            let cg = (b - levels.chroma_offset) * levels.chroma_scale;
            let co = (c - levels.chroma_offset) * levels.chroma_scale;
            let t = y - cg;
            (t + co, y + cg, t - co)
        }
        // Planes G, B, R, each scaled like luma.
        Matrix::Identity => (
            (c - levels.luma_offset) * levels.luma_scale,
            (a - levels.luma_offset) * levels.luma_scale,
            (b - levels.luma_offset) * levels.luma_scale,
        ),
    };
    [byte(r), byte(g), byte(bl)]
}

/// Converts one output row to 8-bit R'G'B' (`out`, three bytes a pixel):
/// `luma` has a sample per pixel, `cb` and `cr` one per `step` pixels (1 or
/// 2). The arithmetic of [`to_rgb8`], operation for operation, so the result
/// is the same, with the matrix chosen once per row rather than per pixel and
/// the chroma sample of a pair of pixels read once.
pub(crate) fn row_to_rgb8(
    matrix: Matrix,
    levels: Levels,
    rows: (&[f32], &[f64], &[f64]),
    step: usize,
    out: &mut [u8],
) {
    match matrix {
        Matrix::Kr {
            cr_r,
            cb_g,
            cr_g,
            cb_b,
        } => fill(rows, step, out, |a, b, c| {
            let y = (a - levels.luma_offset) * levels.luma_scale;
            let pb = (b - levels.chroma_offset) * levels.chroma_scale;
            let pr = (c - levels.chroma_offset) * levels.chroma_scale;
            [
                byte(y + cr_r * pr),
                byte(y - cb_g * pb - cr_g * pr),
                byte(y + cb_b * pb),
            ]
        }),
        Matrix::YCgCo | Matrix::Identity => {
            fill(rows, step, out, |a, b, c| to_rgb8(matrix, levels, a, b, c))
        }
    }
}

/// [`row_to_rgb8`] for 8-bit samples of a [`Matrix::Kr`] in whole numbers:
/// what each sample adds to red, green and blue is looked up, in units of
/// 2^-[`UNIT`] of a level. The result is the exact value rounded, halves up,
/// as [`byte`] rounds it.
pub(crate) struct Lookup {
    luma: [i64; 256],
    red: [i64; 256],
    green: [[i64; 256]; 2],
    blue: [i64; 256],
}

/// Every sum of three rounded addends is within 2 units of the exact value,
/// and no value that isn't a half is within [`NEAR`] units of one. 32 bits
/// hold too few units for that.
const UNIT: u32 = 40;
const NEAR: f64 = 4096.0;

/// The levels from -[`BELOW`] to 639, clamped to 0 to 255. An 8-bit pixel of
/// any matrix is within them.
static CLAMPED: [u8; 1024] = {
    let mut clamped = [0; 1024];
    let mut rest: &mut [u8] = &mut clamped;
    let mut level = 0usize;
    while let Some((first, more)) = rest.split_first_mut() {
        #[allow(clippy::cast_possible_truncation)]
        let value = if level < BELOW {
            0
        } else if level > BELOW + 255 {
            255
        } else {
            (level - BELOW) as u8
        };
        *first = value;
        rest = more;
        level += 1;
    }
    clamped
};
const BELOW: usize = 384;

impl Lookup {
    pub(crate) fn new(matrix: Matrix, levels: Levels) -> Option<Self> {
        let Matrix::Kr {
            cr_r,
            cb_g,
            cr_g,
            cb_b,
        } = matrix
        else {
            return None;
        };
        #[allow(clippy::cast_precision_loss)]
        let one = (1i64 << UNIT) as f64;
        // Below 2^50 in size: exact in both types.
        #[allow(clippy::cast_possible_truncation)]
        let table = |offset: f64, scale: f64, first: f64| {
            let mut sample = 0.0;
            [(); 256].map(|()| {
                let addend = ((sample - offset) * scale * 255.0 * one + first).round() as i64;
                sample += 1.0;
                addend
            })
        };
        #[allow(clippy::cast_precision_loss)]
        let half = (0.5 + BELOW as f64) * one + NEAR;
        let chroma = |factor| table(levels.chroma_offset, levels.chroma_scale * factor, 0.0);
        Some(Self {
            luma: table(levels.luma_offset, levels.luma_scale, half),
            red: chroma(cr_r),
            green: [chroma(-cb_g), chroma(-cr_g)],
            blue: chroma(cb_b),
        })
    }

    /// Converts one row: `luma` has a sample per pixel, `cb` and `cr` one per
    /// `step` pixels (1 or 2).
    pub(crate) fn row(&self, (luma, cb, cr): (&[u8], &[u8], &[u8]), step: usize, out: &mut [u8]) {
        let of = |table: &[i64; 256], sample: u8| -> i64 {
            table.get(usize::from(sample)).copied().unwrap_or(0)
        };
        for ((px, luma), (cb, cr)) in (out.chunks_mut(3 * step))
            .zip(luma.chunks(step))
            .zip(cb.iter().zip(cr))
        {
            let [green_cb, green_cr] = &self.green;
            let red = of(&self.red, *cr);
            let green = of(green_cb, *cb) + of(green_cr, *cr);
            let blue = of(&self.blue, *cb);
            for (px, luma) in px.chunks_exact_mut(3).zip(luma) {
                let luma = of(&self.luma, *luma);
                px.copy_from_slice(&[red, green, blue].map(|chroma| {
                    // Not negative, and masked to the table's size.
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let level = ((luma + chroma) >> UNIT) as usize & (CLAMPED.len() - 1);
                    CLAMPED.get(level).copied().unwrap_or(0)
                }));
            }
        }
    }
}

/// [`row_to_rgb8`] for one conversion `f`.
#[inline(always)]
fn fill(
    (luma, cb, cr): (&[f32], &[f64], &[f64]),
    step: usize,
    out: &mut [u8],
    f: impl Fn(f64, f64, f64) -> [u8; 3],
) {
    if step == 2 {
        // Two pixels share a chroma sample.
        let mut pairs = out.chunks_exact_mut(6);
        let mut luma_pairs = luma.chunks_exact(2);
        for ((px, l), (b, c)) in (&mut pairs).zip(&mut luma_pairs).zip(cb.iter().zip(cr)) {
            if let ([l0, l1], (first, second)) = (l, px.split_at_mut(3)) {
                first.copy_from_slice(&f(f64::from(*l0), *b, *c));
                second.copy_from_slice(&f(f64::from(*l1), *b, *c));
            }
        }
        let last = luma.len() / 2;
        if let (Some(l), Some(b), Some(c)) =
            (luma_pairs.remainder().first(), cb.get(last), cr.get(last))
        {
            if let Some(px) = pairs.into_remainder().get_mut(..3) {
                px.copy_from_slice(&f(f64::from(*l), *b, *c));
            }
        }
    } else {
        for ((px, l), (b, c)) in out.chunks_exact_mut(3).zip(luma).zip(cb.iter().zip(cr)) {
            px.copy_from_slice(&f(f64::from(*l), *b, *c));
        }
    }
}

/// A nominal value (0 to 1) as an 8-bit value, rounded to nearest, halves
/// up, and clamped.
#[inline]
fn byte(value: f64) -> u8 {
    // An exact half can come out below it by a few units of 2^-46. Every
    // other result from 8-bit samples is farther than this from a half.
    const HALF: f64 = 0.5 + 1e-12;
    let scaled = (value * 255.0 + HALF).clamp(0.0, 255.0);
    // In 0..=255 after the clamp; NaN becomes 0.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out = scaled as u8;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt601_red() {
        // Limited-range BT.601 red, as an untagged 8-bit stream: what FFmpeg
        // converts it to.
        let rgb = to_rgb8(
            Matrix::from_code(None),
            Levels::new(8, false),
            81.0,
            90.0,
            240.0,
        );
        assert_eq!(rgb, [254, 0, 0]);
        let rgb709 = to_rgb8(
            Matrix::from_code(Some(1)),
            Levels::new(8, false),
            81.0,
            90.0,
            240.0,
        );
        assert_eq!(rgb709, [255, 24, 0]);
    }

    /// H.273 matrix codes with Kr and Kb in ten-thousandths.
    const MATRICES: [(u8, i64, i64); 5] = [
        (1, 2126, 722),
        (4, 3000, 1100),
        (6, 2990, 1140),
        (7, 2120, 870),
        (9, 2627, 593),
    ];

    /// The equations of ITU-T H.273 for 8-bit samples in whole numbers.
    fn exact((kr, kb): (i64, i64), full: bool, [y, cb, cr]: [u8; 3]) -> [u8; 3] {
        let rounded = |n: i64, d: i64| (2 * n + d).div_euclid(2 * d).clamp(0, 255) as u8;
        let kg = 10_000 - kr - kb;
        let (offset, ys, cs) = if full { (0, 255, 255) } else { (16, 219, 224) };
        let unit = ys * cs * 10_000;
        let (pb, pr) = (i64::from(cb) - 128, i64::from(cr) - 128);
        let red = 2 * (10_000 - kr) * pr * ys;
        let blue = 2 * (10_000 - kb) * pb * ys;
        let grey = (i64::from(y) - offset) * cs * 10_000;
        [
            rounded(255 * (grey + red), unit),
            rounded(255 * (grey * kg - kb * blue - kr * red), unit * kg),
            rounded(255 * (grey + blue), unit),
        ]
    }

    #[test]
    fn every_8_bit_colour_is_the_exact_value_rounded() {
        let samples: Vec<u8> = (0..=255).collect();
        let luma: Vec<f32> = samples.iter().copied().map(f32::from).collect();
        for ((code, kr, kb), full) in MATRICES.into_iter().flat_map(|m| [(m, false), (m, true)]) {
            let (matrix, levels) = (Matrix::from_code(Some(code)), Levels::new(8, full));
            let lookup = Lookup::new(matrix, levels).unwrap();
            for (cb, cr) in (0..=255u8).flat_map(|cb| (0..=255u8).map(move |cr| (cb, cr))) {
                let mut row = [0u8; 768];
                let chroma = (&[f64::from(cb); 256], &[f64::from(cr); 256]);
                row_to_rgb8(matrix, levels, (&luma, chroma.0, chroma.1), 1, &mut row);
                let mut looked_up = [0u8; 768];
                lookup.row((&samples, &[cb; 256], &[cr; 256]), 1, &mut looked_up);
                assert!(looked_up == row, "matrix {code}, full {full}: {cb} {cr}");
                for (y, got) in (0..=255u8).zip(row.chunks_exact(3)) {
                    let want = exact((kr, kb), full, [y, cb, cr]);
                    assert_eq!(got, want, "matrix {code}, full {full}: {y} {cb} {cr}");
                }
            }
        }
    }

    /// One colour stays one colour at every size and subsampling, and is the
    /// exact value rounded, also where that is halfway between two levels.
    #[test]
    fn a_flat_picture_stays_flat() {
        use crate::{Chroma, ChromaUpsampling, Filter, Picture, PixelFormat, Plane};
        let sizes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 16, 17];
        for ((code, kr, kb), full) in MATRICES.into_iter().flat_map(|m| [(m, false), (m, true)]) {
            let info = ColorInfo {
                matrix: Some(code),
                full_range: Some(full),
                ..ColorInfo::default()
            };
            // The nearest colours to a half: a little less red, green or
            // blue gives another level.
            let (matrix, levels) = (Matrix::from_code(Some(code)), Levels::new(8, full));
            let halves = (0..1u32 << 18)
                .map(|n| [n >> 10, n >> 2, n * 37].map(|sample| (sample % 256) as u8))
                .filter(|&[y, cb, cr]| {
                    let [y, cb, cr] = [y, cb, cr].map(f64::from);
                    let less = |cb, cr| to_rgb8(matrix, levels, y, cb, cr);
                    less(cb, cr) != less(cb - 1e-6, cr - 1e-6)
                });
            for color in halves.take(6).chain([[235, 0, 16], [77, 200, 31]]) {
                let want = exact((kr, kb), full, color);
                for chroma in [Chroma::Cs420, Chroma::Cs422, Chroma::Cs444] {
                    let format = PixelFormat::Yuv { chroma, depth: 8 };
                    for (w, h) in sizes.into_iter().flat_map(|w| sizes.map(|h| (w, h))) {
                        let planes = (0..3).map(|plane| {
                            let (width, height) = format.plane_size(plane, w, h).unwrap();
                            let samples = vec![color[plane]; (width * height) as usize];
                            Plane::new(samples, width as usize)
                        });
                        let picture = Picture::new(w, h, format, planes.collect()).unwrap();
                        let upsampling = ChromaUpsampling::FfmpegCompatible;
                        let rgb = picture.resize_to_rgb(w, h, Filter::Bicubic, &info, upsampling);
                        let rgb = rgb.unwrap();
                        assert!(
                            (rgb.rows(0).flat_map(|row| row.chunks_exact(3))).all(|p| p == want),
                            "{color:?} {info:?} {format:?} {w}x{h}: {want:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ten_bit_white_and_black() {
        let levels = Levels::new(10, false);
        let m = Matrix::from_code(Some(1));
        assert_eq!(to_rgb8(m, levels, 940.0, 512.0, 512.0), [255, 255, 255]);
        assert_eq!(to_rgb8(m, levels, 64.0, 512.0, 512.0), [0, 0, 0]);
        let full = Levels::new(8, true);
        assert_eq!(to_rgb8(m, full, 255.0, 128.0, 128.0), [255, 255, 255]);
    }
}
