use crate::FrameError;
use crate::picture::zeros;
use crate::{Chroma, Picture, Plane};

/// Which way up decoded pictures are shown: one of the eight combinations of
/// quarter turns and mirrors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Orientation {
    /// Rows become columns, before the two mirrors below.
    transposed: bool,
    /// Left and right change places.
    mirrored: bool,
    /// Top and bottom change places.
    flipped: bool,
}

/// How far from a quarter turn FFmpeg still takes an angle as one, in degrees.
const TOLERANCE: f64 = 0.5;
const TAN_TOLERANCE: f64 = 0.008_726_867_790_758_79;

/// Rows of a turned plane written at a time, so that the source rows they
/// are read from stay in the cache.
const BLOCK: usize = 32;

impl Orientation {
    /// Shown as decoded.
    pub const UPRIGHT: Self = Self {
        transposed: false,
        mirrored: false,
        flipped: false,
    };

    /// Turned clockwise by `quarter_turns` × 90°.
    pub const fn clockwise(quarter_turns: u8) -> Self {
        let turns = quarter_turns % 4;
        Self {
            transposed: turns % 2 == 1,
            mirrored: turns == 1 || turns == 2,
            flipped: turns >= 2,
        }
    }

    /// Whether the columns and the rows of a picture run backwards once it is
    /// shown this way.
    pub(crate) const fn reverses(self) -> (bool, bool) {
        if self.transposed {
            (self.flipped, self.mirrored)
        } else {
            (self.mirrored, self.flipped)
        }
    }

    /// What FFmpeg does for the 3x3 display matrix `[a, b, u, c, d, v, x, y,
    /// w]` of an MP4 track (ISO/IEC 14496-12 6.2.2): each axis is taken
    /// without its scale, and offsets and perspective are ignored. `None` for
    /// an angle that isn't within half a degree of a quarter turn.
    pub fn from_matrix(matrix: &[i32; 9]) -> Option<Self> {
        let [a, b, _, c, d, ..] = matrix.map(f64::from);
        let (across, down) = ((a * a + c * c).sqrt(), (b * b + d * d).sqrt());
        if across == 0.0 || down == 0.0 {
            return Some(Self::UPRIGHT);
        }
        let (cos, sin) = (a / across, b / down);
        if cos.abs() < sin.abs() * TAN_TOLERANCE {
            let clockwise = sin > 0.0;
            // The other axis then tells a turn from a mirror.
            let mirror = (c > 0.0) == clockwise;
            Some(Self {
                transposed: true,
                mirrored: clockwise != mirror,
                flipped: !clockwise,
            })
        } else if sin.abs() <= cos.abs() * TAN_TOLERANCE {
            Some(Self {
                transposed: false,
                mirrored: a < 0.0,
                flipped: d < 0.0,
            })
        } else {
            None
        }
    }

    /// What FFmpeg does for the `[yaw, pitch, roll]` of a rectangular
    /// Matroska projection (RFC 9559 5.1.4.1.28.44 to 5.1.4.1.28.46): a yaw of
    /// 180 degrees mirrors, then the roll turns counter-clockwise. Any other
    /// yaw or pitch is ignored along with the roll. `None` for a roll that
    /// isn't within half a degree of a quarter turn.
    pub fn from_pose([yaw, pitch, roll]: [f64; 3]) -> Option<Self> {
        let mirror = yaw.abs() == 180.0;
        if pitch != 0.0 || !(mirror || yaw == 0.0) || !roll.is_finite() {
            return Some(Self::UPRIGHT);
        }
        let half = if roll < 0.0 { -0.5 } else { 0.5 };
        #[allow(clippy::cast_possible_truncation)]
        let quarters = (roll / 90.0 + half) as i64;
        #[allow(clippy::cast_precision_loss)]
        let off = roll - quarters as f64 * 90.0;
        if off.abs() > TOLERANCE {
            return None;
        }
        let turned = match quarters.rem_euclid(4) {
            0 => Self::UPRIGHT,
            1 => Self::clockwise(3),
            2 => Self::clockwise(2),
            _ => Self::clockwise(1),
        };
        Some(if mirror { turned.of_mirrored() } else { turned })
    }

    /// What FFmpeg does for a display orientation message of H.264 or HEVC
    /// (ITU-T H.264 D.2.27, ITU-T H.265 D.3.17): mirrors left to right, top to
    /// bottom, then turns `anticlockwise` by 1/65536 of a full turn each.
    /// `None` for an angle that isn't within half a degree of a quarter turn.
    pub fn from_message(mirrored: bool, flipped: bool, anticlockwise: u16) -> Option<Self> {
        const QUARTER: u16 = 1 << 14;
        // Half a degree is 91.02 of them.
        const HALF_DEGREE: u16 = 91;
        let past = anticlockwise.wrapping_add(HALF_DEGREE);
        if past % QUARTER > 2 * HALF_DEGREE {
            return None;
        }
        let quarters = u8::try_from(past / QUARTER).unwrap_or(0);
        let mut turned = Self::clockwise(4 - quarters);
        if mirrored {
            turned = turned.of_mirrored();
        }
        // Upside down is mirrored and turned by a half.
        if flipped {
            turned = turned.of_mirrored();
            turned.mirrored = !turned.mirrored;
            turned.flipped = !turned.flipped;
        }
        Some(turned)
    }

    /// This orientation of a picture that is mirrored left to right first.
    fn of_mirrored(self) -> Self {
        if self.transposed {
            Self {
                flipped: !self.flipped,
                ..self
            }
        } else {
            Self {
                mirrored: !self.mirrored,
                ..self
            }
        }
    }

    /// Whether pictures are shown as decoded.
    pub fn is_upright(self) -> bool {
        self == Self::UPRIGHT
    }

    /// Whether width and height change places.
    pub fn swaps_sides(self) -> bool {
        self.transposed
    }
}

impl Picture {
    /// Turns the picture clockwise by `quarter_turns` × 90°
    /// ([`Self::oriented`]).
    pub fn rotate(&self, quarter_turns: u8) -> Result<Picture, FrameError> {
        self.oriented(Orientation::clockwise(quarter_turns))
    }

    /// The picture as `orientation` shows it. A 4:2:2 picture whose sides
    /// change places would be 4:4:0, which the frame model has no format for;
    /// convert it first.
    pub fn oriented(&self, orientation: Orientation) -> Result<Picture, FrameError> {
        let format = self.format();
        if orientation.transposed && format.chroma() == Some(Chroma::Cs422) {
            return Err(FrameError::Unsupported(
                "a quarter turn of 4:2:2 has no pixel format",
            ));
        }
        let (width, height) = if orientation.transposed {
            (self.height(), self.width())
        } else {
            (self.width(), self.height())
        };
        let mut planes = Vec::new();
        planes
            .try_reserve_exact(format.plane_count())
            .map_err(|_| FrameError::OutOfMemory)?;
        for (index, plane) in self.planes().iter().enumerate() {
            let (rows, row_bytes) = self
                .plane_rows(index)
                .ok_or(FrameError::InvalidGeometry("no such plane"))?;
            let element = format.element_bytes(index);
            let (out_rows, out_row_bytes) = if orientation.transposed {
                (row_bytes / element, rows * element)
            } else {
                (rows, row_bytes)
            };
            let bytes = out_rows
                .checked_mul(out_row_bytes)
                .ok_or(FrameError::InvalidGeometry("plane size overflows"))?;
            let mut out = zeros(bytes)?;
            let source = Rows {
                data: plane.data(),
                stride: plane.stride(),
                rows,
                row_bytes,
            };
            match element {
                1 => source.write::<1>(orientation, &mut out, out_row_bytes),
                2 => source.write::<2>(orientation, &mut out, out_row_bytes),
                3 => source.write::<3>(orientation, &mut out, out_row_bytes),
                4 => source.write::<4>(orientation, &mut out, out_row_bytes),
                _ => None,
            }
            .ok_or(FrameError::InvalidGeometry("a turn outside the plane"))?;
            planes.push(Plane::new(out, out_row_bytes));
        }
        Picture::new(width, height, format, planes)
    }
}

struct Rows<'a> {
    data: &'a [u8],
    stride: usize,
    rows: usize,
    row_bytes: usize,
}

impl Rows<'_> {
    fn row(&self, y: usize) -> Option<&[u8]> {
        let start = y.checked_mul(self.stride)?;
        self.data.get(start..start.checked_add(self.row_bytes)?)
    }

    /// Writes the turned plane, of elements of `N` bytes, to `out`.
    fn write<const N: usize>(
        &self,
        orientation: Orientation,
        out: &mut [u8],
        out_row_bytes: usize,
    ) -> Option<()> {
        let Orientation {
            transposed,
            mirrored,
            flipped,
        } = orientation;
        let from_end =
            |reversed: bool, i: usize, len: usize| if reversed { len - 1 - i } else { i };
        if !transposed {
            for (y, out) in out.chunks_exact_mut(out_row_bytes).enumerate() {
                let row = self.row(from_end(flipped, y, self.rows))?;
                if mirrored {
                    let elements = row.chunks_exact(N).rev();
                    for (out, element) in out.chunks_exact_mut(N).zip(elements) {
                        out.copy_from_slice(element);
                    }
                } else {
                    out.copy_from_slice(row);
                }
            }
            return Some(());
        }
        let columns = self.row_bytes / N;
        for (block, out) in out
            .chunks_mut(out_row_bytes.saturating_mul(BLOCK))
            .enumerate()
        {
            let first = block * BLOCK;
            let count = out.len() / out_row_bytes;
            for x in 0..self.rows {
                let row = self.row(from_end(mirrored, x, self.rows))?;
                let start = if flipped {
                    columns - first - count
                } else {
                    first
                };
                let elements = row.get(start * N..(start + count) * N)?.chunks_exact(N);
                let lines = out.chunks_exact_mut(out_row_bytes);
                let copy = |(line, element): (&mut [u8], &[u8])| {
                    line.get_mut(x * N..(x + 1) * N)?.copy_from_slice(element);
                    Some(())
                };
                if flipped {
                    lines.zip(elements.rev()).try_for_each(copy)?;
                } else {
                    lines.zip(elements).try_for_each(copy)?;
                }
            }
        }
        Some(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::PixelFormat;

    const ONE: i32 = 0x1_0000;

    /// The orientations by the FFmpeg filters that do the same.
    const FILTERS: [(&str, Orientation); 8] = [
        ("null", of(false, false, false)),
        ("hflip", of(false, true, false)),
        ("vflip", of(false, false, true)),
        ("hflip,vflip", of(false, true, true)),
        ("transpose=0", of(true, false, false)),
        ("transpose=1", of(true, true, false)),
        ("transpose=2", of(true, false, true)),
        ("transpose=3", of(true, true, true)),
    ];

    const fn of(transposed: bool, mirrored: bool, flipped: bool) -> Orientation {
        Orientation {
            transposed,
            mirrored,
            flipped,
        }
    }

    fn name(orientation: Option<Orientation>) -> &'static str {
        let known = FILTERS.iter().find(|(_, o)| Some(*o) == orientation);
        known.map_or("other", |(name, _)| *name)
    }

    #[test]
    fn messages_are_read_as_ffmpeg_reads_them() {
        let read = |angle, h, v| name(Orientation::from_message(h, v, angle));
        for (angle, filters) in [
            (0, ["null", "hflip", "vflip", "hflip,vflip"]),
            (
                0x4000,
                ["transpose=2", "transpose=0", "transpose=3", "transpose=1"],
            ),
            (0x8000, ["hflip,vflip", "vflip", "hflip", "null"]),
            (
                0xC000,
                ["transpose=1", "transpose=3", "transpose=0", "transpose=2"],
            ),
        ] {
            let flips = [(false, false), (true, false), (false, true), (true, true)];
            for ((h, v), filter) in flips.into_iter().zip(filters) {
                for off in [0, 91, 0u16.wrapping_sub(91)] {
                    let angle = off.wrapping_add(angle);
                    assert_eq!(read(angle, h, v), filter, "{angle} {h} {v}");
                }
                for off in [92, 0x2000, 0u16.wrapping_sub(92)] {
                    let angle = off.wrapping_add(angle);
                    assert_eq!(read(angle, h, v), "other", "{angle} {h} {v}");
                }
            }
        }
    }

    #[test]
    fn matrices_are_read_as_ffmpeg_reads_them() {
        let read = |a, b, c, d| name(Orientation::from_matrix(&[a, b, 9, c, d, -9, 5, 7, 0]));
        for scale in [1, ONE / 2, ONE, 3 * ONE, i32::MAX] {
            let less = -scale;
            for (matrix, filter) in [
                ((scale, 0, 0, scale), "null"),
                ((0, scale, less, 0), "transpose=1"),
                ((less, 0, 0, less), "hflip,vflip"),
                ((0, less, scale, 0), "transpose=2"),
                ((less, 0, 0, scale), "hflip"),
                ((scale, 0, 0, less), "vflip"),
                ((0, scale, scale, 0), "transpose=0"),
                ((0, less, less, 0), "transpose=3"),
            ] {
                let (a, b, c, d) = matrix;
                assert_eq!(read(a, b, c, d), filter, "{matrix:?}");
            }
        }
        assert_eq!(read(0, 3 * ONE, -ONE, 0), "transpose=1");
        // Each axis is taken without its scale: a third of a degree here.
        assert_eq!(read(ONE, 10 * 381, -381, 10 * ONE), "null");
        assert_eq!(read(10 * ONE, 381, 10 * -381, ONE), "null");
        for (a, b, c, d) in [(0, 0, 0, 0), (0, ONE, 0, ONE), (ONE, 0, -ONE, 0)] {
            assert_eq!(read(a, b, c, d), "null");
        }
        for (base, filter) in [
            (0, "null"),
            (90, "transpose=1"),
            (180, "hflip,vflip"),
            (270, "transpose=2"),
        ] {
            for (off, near) in [(-0.51, false), (-0.49, true), (0.49, true), (0.51, false)] {
                let (sin, cos) = (f64::from(base) + off).to_radians().sin_cos();
                #[allow(clippy::cast_possible_truncation)]
                let [sin, cos] = [sin, cos].map(|v| (v * f64::from(ONE)).round() as i32);
                let expected = if near { filter } else { "other" };
                assert_eq!(read(cos, sin, -sin, cos), expected, "{base} {off}");
            }
        }
    }

    #[test]
    fn poses_are_read_as_ffmpeg_reads_them() {
        let read = |yaw, pitch, roll| name(Orientation::from_pose([yaw, pitch, roll]));
        for (roll, turned, mirrored) in [
            (0.0, "null", "hflip"),
            (90.0, "transpose=2", "transpose=0"),
            (-90.0, "transpose=1", "transpose=3"),
            (180.0, "hflip,vflip", "vflip"),
            (-180.0, "hflip,vflip", "vflip"),
            (270.0, "transpose=1", "transpose=3"),
            (450.0, "transpose=2", "transpose=0"),
            (89.6, "transpose=2", "transpose=0"),
            (-179.6, "hflip,vflip", "vflip"),
            (90.6, "other", "other"),
            (45.0, "other", "other"),
            (f64::INFINITY, "null", "null"),
            (f64::NAN, "null", "null"),
        ] {
            assert_eq!(read(0.0, 0.0, roll), turned, "{roll}");
            assert_eq!(read(180.0, 0.0, roll), mirrored, "{roll}");
            assert_eq!(read(-180.0, 0.0, roll), mirrored, "{roll}");
            for (yaw, pitch) in [(90.0, 0.0), (179.0, 0.0), (0.0, 5.0), (180.0, 5.0)] {
                assert_eq!(read(yaw, pitch, roll), "null", "{yaw} {pitch} {roll}");
            }
        }
    }

    #[test]
    fn every_element_moves_to_its_place() {
        let formats = [
            PixelFormat::YUV420P,
            PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 8,
            },
            PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 10,
            },
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 8,
            },
            PixelFormat::SemiPlanar { depth: 8 },
            PixelFormat::SemiPlanar { depth: 10 },
            PixelFormat::Rgb24,
            PixelFormat::Rgba,
        ];
        for (width, height) in [(1, 1), (7, 5), (70, 33), (33, 70), (64, 32)] {
            for format in formats {
                let mut picture = Picture::zeroed(width, height, format).unwrap();
                let mut next = 0_u32;
                for plane in 0..format.plane_count() {
                    for y in 0..picture.plane_rows(plane).unwrap().0 {
                        for value in picture.row_mut(plane, y).unwrap() {
                            next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                            *value = next.to_be_bytes()[0];
                        }
                    }
                }
                for (filter, orientation) in FILTERS {
                    let shown = picture.oriented(orientation);
                    if orientation.transposed && format.chroma() == Some(Chroma::Cs422) {
                        assert!(shown.is_err());
                        continue;
                    }
                    let shown = shown.unwrap();
                    for plane in 0..format.plane_count() {
                        let n = format.element_bytes(plane);
                        let (rows, row_bytes) = shown.plane_rows(plane).unwrap();
                        for (x, y) in
                            (0..rows).flat_map(|y| (0..row_bytes / n).map(move |x| (x, y)))
                        {
                            let x0 = if orientation.mirrored {
                                row_bytes / n - 1 - x
                            } else {
                                x
                            };
                            let y0 = if orientation.flipped { rows - 1 - y } else { y };
                            let (x0, y0) = if orientation.transposed {
                                (y0, x0)
                            } else {
                                (x0, y0)
                            };
                            assert_eq!(
                                shown.row(plane, y).unwrap()[x * n..(x + 1) * n],
                                picture.row(plane, y0).unwrap()[x0 * n..(x0 + 1) * n],
                                "{format:?} {width}x{height} {filter} {plane} {x} {y}"
                            );
                        }
                    }
                }
            }
        }
    }
}
