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
        let Some((kr, kb)) = Self::weights(code) else {
            return if code == Some(8) {
                Self::YCgCo
            } else {
                Self::Identity
            };
        };
        let kg = 1.0 - kr - kb;
        Self::Kr {
            cr_r: 2.0 * (1.0 - kr),
            cb_g: 2.0 * kb * (1.0 - kb) / kg,
            cr_g: 2.0 * kr * (1.0 - kr) / kg,
            cb_b: 2.0 * (1.0 - kb),
        }
    }

    /// The weights of red and blue in luma, for the matrices that have them.
    pub(crate) fn weights(code: Option<u8>) -> Option<(f64, f64)> {
        Some(match code {
            Some(0 | 8) => return None,
            Some(1) => (0.2126, 0.0722),
            Some(4) => (0.30, 0.11),
            Some(7) => (0.212, 0.087),
            Some(9 | 10) => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        })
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

/// How the samples of an RGB picture lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgbLayout {
    /// Red first, the top row first.
    Rgb,
    /// Blue first, the top row first.
    Bgr,
    /// Blue first, the bottom row first, as in a bitmap file.
    Bitmap,
}

/// [`row_to_rgb8`] for 8-bit samples of a [`Matrix::Kr`] in 16-bit numbers,
/// which the compiler turns into vector instructions. The result is the exact
/// value rounded, halves up, as [`byte`] rounds it
/// (`docs/design/frame-output.md`, "Threads").
pub(crate) struct Lookup {
    luma: u16,
    red: [u16; 256],
    green: [[i64; 256]; 2],
    blue: [u16; 256],
    /// What a span's chroma samples add to red, green and blue.
    samples: [[u16; SPAN / 2]; 3],
    /// The same, a value per pixel.
    pixels: [[u16; SPAN]; 3],
}

/// Limited-range luma steps by 255/219 = 85/73 of a level and full-range luma
/// by one, so luma is whole in units of 1/73 of a level. What chroma adds,
/// with the half for rounding, can then be rounded down to such a unit: that
/// changes no result.
const PARTS: u16 = 73;
/// Levels added before the division, so that nothing is negative.
const ABOVE: i16 = 293;
/// `n * RECIPROCAL >> 16 >> 6` is `n / PARTS` for every 16-bit `n`.
const RECIPROCAL: u32 = 57_457;
/// The addends of green are in 2^-[`UNIT`] of a part until they are summed.
/// Their sum is within 2 units of the exact value, and no value that isn't
/// whole is within 2 * [`NEAR`] units of a whole part.
const UNIT: u32 = 32;
const NEAR: f64 = 1024.0;
/// Pixels converted at a time.
const BLOCK: usize = 128;
/// The most pixels of a row that [`Lookup`] takes at once, so that what it
/// holds doesn't grow with the picture.
pub(crate) const SPAN: usize = 8 * BLOCK;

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
        let parts = 255.0 * f64::from(PARTS);
        let one = f64::from(1u32 << 16) * f64::from(1u32 << (UNIT - 16));
        let luma = (levels.luma_scale * parts).round();
        let first = f64::from(ABOVE) * f64::from(PARTS) + 0.5 * f64::from(PARTS)
            - luma * levels.luma_offset;
        // Below 2^50 in size: exact in both types.
        #[allow(clippy::cast_possible_truncation)]
        let table = |factor: f64, first: f64| {
            let mut sample = 0.0;
            [(); 256].map(|()| {
                let chroma = (sample - levels.chroma_offset) * levels.chroma_scale * factor;
                sample += 1.0;
                ((chroma * parts + first) * one).round() as i64
            })
        };
        let first = first + NEAR / one;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(Self {
            luma: luma as u16,
            red: table(cr_r, first).map(whole_parts),
            green: [table(-cb_g, first), table(-cr_g, 0.0)],
            blue: table(cb_b, first).map(whole_parts),
            samples: [[0; SPAN / 2]; 3],
            pixels: [[0; SPAN]; 3],
        })
    }

    /// Takes the chroma of the spans that follow, a sample per `step` pixels
    /// (1 or 2).
    pub(crate) fn chroma(&mut self, cb: &[u8], cr: &[u8], step: usize) {
        fn of<T: Copy + Default>(table: &[T; 256], sample: u8) -> T {
            table.get(usize::from(sample)).copied().unwrap_or_default()
        }
        let [red, green, blue] = if step == 2 {
            self.samples.each_mut().map(<[u16; SPAN / 2]>::as_mut_slice)
        } else {
            self.pixels.each_mut().map(<[u16; SPAN]>::as_mut_slice)
        };
        let [green_cb, green_cr] = &self.green;
        let samples = (red.iter_mut().zip(green).zip(blue)).zip(cb.iter().zip(cr));
        for (((red, green), blue), (cb, cr)) in samples {
            *red = of(&self.red, *cr);
            *green = whole_parts(of(green_cb, *cb) + of(green_cr, *cr));
            *blue = of(&self.blue, *cb);
        }
        if step == 2 {
            for (pixels, samples) in self.pixels.iter_mut().zip(&self.samples) {
                let samples = samples.iter().take(cb.len());
                for (pair, sample) in pixels.chunks_exact_mut(2).zip(samples) {
                    pair.fill(*sample);
                }
            }
        }
    }

    /// Converts a span of luma, with the chroma taken last.
    pub(crate) fn row(&self, luma: &[u8], blue_first: bool, out: &mut [u8]) {
        let [red, green, blue] = &self.pixels;
        let [first, last] = if blue_first { [blue, red] } else { [red, blue] };
        let mut planes = [[0; BLOCK]; 3];
        let chroma = (first.chunks(BLOCK).zip(green.chunks(BLOCK))).zip(last.chunks(BLOCK));
        let rows = out.chunks_mut(3 * BLOCK).zip(luma.chunks(BLOCK));
        for ((out, luma), ((first, green), last)) in rows.zip(chroma) {
            let mut short = [0; BLOCK];
            let luma = block(luma, &mut short);
            for (plane, chroma) in planes.iter_mut().zip([first, green, last]) {
                let mut short = [0; BLOCK];
                levels_of(self.luma, luma, block(chroma, &mut short), plane);
            }
            interleave(&planes, out);
        }
    }
}

/// Never negative, and below 2^16 for the 8-bit samples of any matrix.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn whole_parts(units: i64) -> u16 {
    (units >> UNIT) as u16
}

/// `samples`, or a copy filled up in `short` where they are less than a block.
#[inline(always)]
fn block<'a, T: Copy>(samples: &'a [T], short: &'a mut [T; BLOCK]) -> &'a [T; BLOCK] {
    if let Some(block) = samples.first_chunk() {
        return block;
    }
    for (to, from) in short.iter_mut().zip(samples) {
        *to = *from;
    }
    short
}

/// Not inlined: inside another loop the compiler doesn't vectorize it.
#[inline(never)]
fn levels_of(step: u16, luma: &[u8; BLOCK], chroma: &[u16; BLOCK], out: &mut [u8; BLOCK]) {
    for ((out, luma), chroma) in out.iter_mut().zip(luma).zip(chroma) {
        let parts = (u16::from(*luma) * step).wrapping_add(*chroma);
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let level = ((u32::from(parts) * RECIPROCAL) >> 16 >> 6) as i16;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let level = (level - ABOVE).clamp(0, 255) as u8;
        *out = level;
    }
}

/// Three planes as pixels of three bytes. Not inlined, as [`levels_of`].
#[inline(never)]
fn interleave([first, second, third]: &[[u8; BLOCK]; 3], out: &mut [u8]) {
    // x86-64 without extensions has no instruction that shuffles bytes: four
    // pixels at a time in words are faster there than single bytes.
    #[cfg(target_arch = "x86_64")]
    if out.len() == 3 * BLOCK {
        let mut pixels = [0u32; BLOCK];
        for (((to, a), b), c) in pixels.iter_mut().zip(first).zip(second).zip(third) {
            *to = u32::from(*a) | u32::from(*b) << 8 | u32::from(*c) << 16;
        }
        for (out, pixels) in out.chunks_exact_mut(12).zip(pixels.chunks_exact(4)) {
            if let ([a, b, c, d], Some((head, tail))) = (pixels, out.split_first_chunk_mut::<8>()) {
                *head = (u64::from(*a) | u64::from(*b) << 24 | u64::from(*c) << 48).to_le_bytes();
                tail.copy_from_slice(&(*c >> 16 | *d << 8).to_le_bytes());
            }
        }
        return;
    }
    for (((out, a), b), c) in (out.chunks_exact_mut(3).zip(first).zip(second)).zip(third) {
        if let [x, y, z] = out {
            (*x, *y, *z) = (*a, *b, *c);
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
            let mut lookup = Lookup::new(matrix, levels).unwrap();
            for (cb, cr) in (0..=255u8).flat_map(|cb| (0..=255u8).map(move |cr| (cb, cr))) {
                let mut row = [0u8; 768];
                let chroma = (&[f64::from(cb); 256], &[f64::from(cr); 256]);
                row_to_rgb8(matrix, levels, (&luma, chroma.0, chroma.1), 1, &mut row);
                let mut looked_up = [0u8; 768];
                lookup.chroma(&[cb; 256], &[cr; 256], 1);
                lookup.row(&samples, false, &mut looked_up);
                assert!(looked_up == row, "matrix {code}, full {full}: {cb} {cr}");
                for (y, got) in (0..=255u8).zip(row.chunks_exact(3)) {
                    let want = exact((kr, kb), full, [y, cb, cr]);
                    assert_eq!(got, want, "matrix {code}, full {full}: {y} {cb} {cr}");
                }
            }
        }
    }

    /// Whole blocks and shorter rests of them, in every layout.
    #[test]
    fn rows_of_every_width_are_the_equations_result() {
        use crate::{Chroma, Picture, PixelFormat, Plane};
        let info = ColorInfo::default();
        let (matrix, levels) = (Matrix::from_code(None), Levels::new(8, false));
        for chroma in [Chroma::Mono, Chroma::Cs420, Chroma::Cs422, Chroma::Cs444] {
            let format = PixelFormat::Yuv { chroma, depth: 8 };
            let spans = SPAN as u32 - 1..=SPAN as u32 + 2;
            for width in (1..=2 * BLOCK as u32 + 3).chain(spans) {
                let planes = (0..format.plane_count()).map(|plane| {
                    let (w, h) = format.plane_size(plane, width, 4).unwrap();
                    let samples =
                        (0..w * h).map(|n| (n * [37, 91, 53][plane] + n / 256 * 29 + width) as u8);
                    Plane::new(samples.collect(), w as usize)
                });
                let picture = Picture::new(width, 4, format, planes.collect()).unwrap();
                let shift = |on| usize::from(on);
                let across = shift(matches!(chroma, Chroma::Cs420 | Chroma::Cs422));
                let down = shift(chroma == Chroma::Cs420);
                for layout in [RgbLayout::Rgb, RgbLayout::Bgr, RgbLayout::Bitmap] {
                    let mut out = Picture::zeroed(width, 4, PixelFormat::Rgb24).unwrap();
                    assert!(picture.unscaled_to_rgb(&info, layout, &mut out));
                    for y in 0..4 {
                        let to = if layout == RgbLayout::Bitmap {
                            3 - y
                        } else {
                            y
                        };
                        let row = out.row(0, to).unwrap();
                        assert_eq!(row.len(), 3 * width as usize);
                        for (x, got) in row.chunks_exact(3).enumerate() {
                            let chroma = |plane| {
                                let row = picture.row(plane, y >> down);
                                f64::from(row.map_or(128, |row| row[x >> across]))
                            };
                            let luma = f64::from(picture.row(0, y).unwrap()[x]);
                            let mut want = to_rgb8(matrix, levels, luma, chroma(1), chroma(2));
                            if layout != RgbLayout::Rgb {
                                want.reverse();
                            }
                            assert_eq!(got, want, "{format:?} {layout:?} {width}: {x} {y}");
                        }
                    }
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
