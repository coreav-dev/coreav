//! `Picture::recolored` against the equations of ITU-T H.273, 8.3, in double
//! precision and one pixel at a time.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use coreav_frame::{Chroma, ColorInfo, Picture, PixelFormat};

fn color(matrix: Option<u8>, full: bool) -> ColorInfo {
    ColorInfo {
        matrix,
        full_range: Some(full),
        ..ColorInfo::default()
    }
}

fn weights(matrix: Option<u8>) -> [f64; 3] {
    let (kr, kb) = match matrix {
        Some(1) => (0.2126, 0.0722),
        Some(4) => (0.30, 0.11),
        Some(7) => (0.212, 0.087),
        Some(9) => (0.2627, 0.0593),
        _ => (0.299, 0.114),
    };
    [kr, 1.0 - kr - kb, kb]
}

/// The offset and the range of luma and of chroma.
fn levels(depth: u8, full: bool) -> [(f64, f64); 2] {
    let one = f64::from(1u32 << (depth - 8));
    let most = f64::from((1u32 << depth) - 1);
    if full {
        [(0.0, most), (128.0 * one, most)]
    } else {
        [(16.0 * one, 219.0 * one), (128.0 * one, 224.0 * one)]
    }
}

fn sample(picture: &Picture, depth: u8, plane: usize, x: usize, y: usize) -> f64 {
    let row = picture.row(plane, y).unwrap();
    if depth == 8 {
        row[x].into()
    } else {
        u16::from_le_bytes([row[2 * x], row[2 * x + 1]]).into()
    }
}

fn random(width: u32, height: u32, format: PixelFormat, depth: u8) -> Picture {
    let mut picture = Picture::zeroed(width, height, format).unwrap();
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    for plane in 0..format.plane_count() {
        for y in 0.. {
            let Some(row) = picture.row_mut(plane, y) else {
                break;
            };
            for bytes in row.chunks_mut(if depth == 8 { 1 } else { 2 }) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let value = (state >> 32) as u16 >> (16 - depth);
                bytes.copy_from_slice(&value.to_le_bytes()[..bytes.len()]);
            }
        }
    }
    picture
}

#[test]
fn new_matrices_and_ranges_follow_the_equations() {
    let pairs = [
        (color(Some(1), false), color(Some(6), false)),
        (color(Some(6), true), color(Some(1), false)),
        (color(Some(9), false), color(Some(1), true)),
        (color(Some(7), false), color(None, false)),
        (color(Some(4), true), color(Some(2), true)),
        (color(Some(1), true), color(Some(1), false)),
        (color(Some(5), false), color(Some(6), true)),
    ];
    let shapes = [
        (Chroma::Cs420, 2, 2),
        (Chroma::Cs422, 2, 1),
        (Chroma::Cs444, 1, 1),
    ];
    for (from, to) in &pairs {
        for (chroma, across, down) in shapes {
            for (depth, width, height) in [(8, 34, 18), (8, 33, 17), (10, 33, 17), (12, 16, 5)] {
                let format = PixelFormat::Yuv { chroma, depth };
                let label = format!("{from:?} {to:?} {format:?} {width}x{height}");
                assert!(Picture::recolors(format, from, to), "{label}");
                let old = random(width, height, format, depth);
                let new = old.recolored(from, to).unwrap();
                let (width, height) = (width as usize, height as usize);
                let [luma, colour] = levels(depth, from.full_range == Some(true));
                let [new_luma, new_colour] = levels(depth, to.full_range == Some(true));
                let most = f64::from((1u32 << depth) - 1);
                let near = |got: f64, exact: f64, place: &str| {
                    let exact = exact.clamp(0.0, most);
                    assert!(
                        (got - exact).abs() < 0.51,
                        "{label} {place}: {got}, not {exact}"
                    );
                };
                let [kr, kg, kb] = weights(from.matrix);
                let [new_kr, new_kg, new_kb] = weights(to.matrix);
                let same = kr == new_kr && kb == new_kb;
                let columns = width.div_ceil(across);
                for block in 0..height.div_ceil(down) {
                    for column in 0..columns {
                        let [cb, cr] = [1, 2].map(|plane| {
                            let coded = sample(&old, depth, plane, column, block);
                            (coded - colour.0) / colour.1
                        });
                        let (mut sums, mut pixels) = ([0.0; 2], 0.0);
                        for y in (block * down..height).take(down) {
                            for x in (column * across..width).take(across) {
                                let y_ = (sample(&old, depth, 0, x, y) - luma.0) / luma.1;
                                let r = y_ + 2.0 * (1.0 - kr) * cr;
                                let b = y_ + 2.0 * (1.0 - kb) * cb;
                                let g = (y_ - kr * r - kb * b) / kg;
                                let [r, g, b] = [r, g, b].map(|v| v.clamp(0.0, 1.0));
                                let mixed = new_kr * r + new_kg * g + new_kb * b;
                                let mixed = if same { y_ } else { mixed };
                                let place = format!("luma {x} {y}");
                                let got = sample(&new, depth, 0, x, y);
                                near(got, mixed * new_luma.1 + new_luma.0, &place);
                                sums[0] += (b - mixed) / (2.0 * (1.0 - new_kb));
                                sums[1] += (r - mixed) / (2.0 * (1.0 - new_kr));
                                pixels += 1.0;
                            }
                        }
                        let means = if same {
                            [cb, cr]
                        } else {
                            sums.map(|sum| sum / pixels)
                        };
                        for (plane, mean) in (1..).zip(means) {
                            let place = format!("plane {plane} {column} {block}");
                            let got = sample(&new, depth, plane, column, block);
                            near(got, mean * new_colour.1 + new_colour.0, &place);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_new_range_alone_gives_the_nearest_sample() {
    for depth in [8, 10, 12] {
        let (width, most) = (1u32 << depth, (1i64 << depth) - 1);
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs444,
            depth,
        };
        let mut all = Picture::zeroed(width, 1, format).unwrap();
        for plane in 0..3 {
            let row = all.row_mut(plane, 0).unwrap();
            let bytes = if depth == 8 { 1 } else { 2 };
            for (value, sample) in (0u16..).zip(row.chunks_mut(bytes)) {
                sample.copy_from_slice(&value.to_le_bytes()[..bytes]);
            }
        }
        for full in [false, true] {
            let (from, to) = (color(Some(1), full), color(Some(1), !full));
            let new = all.recolored(&from, &to).unwrap();
            for plane in 0..3 {
                let kind = plane.min(1);
                let [old_levels, new_levels] = [full, !full]
                    .map(|full| levels(depth, full)[kind])
                    .map(|(offset, span)| (offset as i64, span as i64));
                for x in 0..width as usize {
                    let got = sample(&new, depth, plane, x, 0) as i64;
                    // Twice the exact result, times the old span.
                    let exact = 2 * (x as i64 - old_levels.0) * new_levels.1
                        + 2 * new_levels.0 * old_levels.1;
                    let [below, above] = [2 * got - 1, 2 * got + 1].map(|v| v * old_levels.1);
                    let fits = (below <= exact || got == 0) && (exact < above || got == most);
                    assert!(fits, "{depth} {full} {plane}: {x} gives {got}");
                }
            }
        }
    }
}

#[test]
fn colours_that_mean_the_same_or_have_no_luma_weights_stay() {
    let yuv = |chroma| PixelFormat::Yuv { chroma, depth: 8 };
    let (format, one) = (yuv(Chroma::Cs420), color(Some(1), false));
    let unstated = ColorInfo::default();
    assert!(!Picture::recolors(format, &one, &one));
    assert!(!Picture::recolors(
        format,
        &unstated,
        &color(Some(6), false)
    ));
    assert!(!Picture::recolors(
        format,
        &color(Some(5), true),
        &color(Some(2), true)
    ));
    for matrix in [0, 3, 8, 10, 11, 14] {
        let other = color(Some(matrix), false);
        assert!(!Picture::recolors(format, &one, &other), "{matrix}");
        assert!(!Picture::recolors(format, &other, &one), "{matrix}");
        assert!(random(4, 4, format, 8).recolored(&other, &one).is_err());
    }
    let grey = yuv(Chroma::Mono);
    for other in [color(Some(1), true), color(Some(6), true)] {
        assert!(!Picture::recolors(grey, &one, &other));
        assert!(random(4, 4, grey, 8).recolored(&one, &other).is_err());
    }
    assert!(!Picture::recolors(
        PixelFormat::Rgb24,
        &one,
        &color(Some(6), true)
    ));
}
