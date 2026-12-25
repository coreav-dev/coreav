//! Every kernel on the same 8-bit block stored in both sample types.
#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "a panic fails the test"
)]

use crate::filter::{deblock_chroma_run_scalar, deblock_luma_run_scalar};
use crate::inverse::reconstruct_residual_scalar;
use crate::*;
use std::{vec, vec::Vec};

#[cfg(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux"))]
use crate::simd::fence::Fence;

#[cfg(not(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux")))]
struct Fence(std::boxed::Box<dyn core::any::Any>);

#[cfg(not(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux")))]
impl Fence {
    fn new() -> Self {
        Self(std::boxed::Box::new(()))
    }

    fn hold<T: Copy + 'static>(&mut self, values: &[T], _: bool) -> &mut [T] {
        self.0 = std::boxed::Box::new(values.to_vec());
        self.0.downcast_mut::<Vec<T>>().unwrap()
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    /// Samples that are flat, close together or spread over the whole range.
    fn bytes(&mut self, length: usize) -> Vec<u8> {
        let base = self.below(256) as u8;
        let spread = [1, 4, 30, 256][self.below(4)];
        (0..length)
            .map(|_| base.saturating_add(self.below(spread) as u8))
            .map(|sample| [sample, !sample][usize::from(base > 127)])
            .collect()
    }
}

fn words(bytes: &[u8]) -> Vec<u16> {
    bytes.iter().copied().map(u16::from).collect()
}

fn eight() -> BitDepth {
    BitDepth::new(8).unwrap()
}

fn ten() -> BitDepth {
    BitDepth::new(10).unwrap()
}

#[test]
fn bytes_interpolate_like_words() {
    let mut fences = [Fence::new(), Fence::new()];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for case in 0..12_000 {
        let (component, limit, units) =
            [(Component::Luma, 64, 4), (Component::Chroma, 32, 8)][case % 2];
        let width = 1 + random.below(limit);
        let tallest = [limit, 9][random.below(2)];
        let height = 1 + random.below(tallest);
        let [plane_width, plane_height] = [width, height].map(|side| match random.below(3) {
            0 => 1 + random.below(side + 8),
            _ => side + 7 + random.below(3),
        });
        let source_stride = plane_width + random.below(4);
        let source = random.bytes(source_stride * (plane_height - 1) + plane_width);
        let against_start = random.below(2) == 0;
        let [first, second] = &mut fences;
        let wide = words(&source);
        let wide = RefPlane::new(&wide, source_stride, plane_width, plane_height).unwrap();
        let narrow: &[u8] = match source.len() {
            0..=4096 => first.hold(&source, against_start),
            _ => &source,
        };
        let narrow = RefPlane::new(narrow, source_stride, plane_width, plane_height).unwrap();
        let narrow = if random.below(2) == 0 {
            narrow.checked_for(eight())
        } else {
            narrow
        };
        let mut request = || InterPrediction {
            depth: eight(),
            component,
            x: random.below(plane_width),
            y: random.below(plane_height),
            motion: MotionVector {
                x: random.below(6 * units) as i16 - 3 * units as i16,
                y: random.below(6 * units) as i16 - 3 * units as i16,
            },
        };
        let requests = [request(), request()];
        let shape = std::format!("{case} {width}x{height} {requests:?}");

        let area = width * height;
        let mut predictors = [(); 4].map(|()| vec![i32::MIN; area]);
        let [a, b, c, d] = &mut predictors;
        let target = RectMut::new(a, width, width, height).unwrap();
        interpolate_inter(requests[0], wide, target).unwrap();
        let target = RectMut::new(b, width, width, height).unwrap();
        interpolate_inter(requests[0], narrow, target).unwrap();
        let target = RectMut::new(c, width, width, height).unwrap();
        inter::interpolate_inter_scalar(requests[0], narrow, target).unwrap();
        assert_eq!(a, b, "{shape}");
        assert_eq!(a, c, "{shape}");

        let stride = width + random.below(if width > 60 { 1 } else { 4 });
        let output = random.bytes(stride * (height - 1) + width);
        let mut rows = [0; 512];
        let mut expected = words(&output);
        let target = RectMut::new(&mut expected, stride, width, height).unwrap();
        predict_inter_uni(requests[0], wide, target, a, &mut rows).unwrap();
        let actual = second.hold(&output, against_start);
        let target = RectMut::new(actual, stride, width, height).unwrap();
        predict_inter_uni(requests[0], narrow, target, b, &mut rows).unwrap();
        assert_eq!(words(actual), expected, "{shape}");

        let size = [width, height];
        let mut expected = words(&output);
        let held = predict_inter_first(requests[0], wide, size, a, &mut rows).unwrap();
        let target = RectMut::new(&mut expected, stride, width, height).unwrap();
        predict_inter_second(requests[1], wide, held, target, d, &mut rows).unwrap();
        let held = predict_inter_first(requests[0], narrow, size, b, &mut rows).unwrap();
        let actual = second.hold(&output, against_start);
        let target = RectMut::new(actual, stride, width, height).unwrap();
        predict_inter_second(requests[1], narrow, held, target, d, &mut rows).unwrap();
        assert_eq!(words(actual), expected, "{shape}");
    }
}

#[test]
fn pairs_of_taps_times_bytes_fit_sixteen_bits() {
    let filters = inter::LUMA_FILTERS.iter().map(|filter| &filter[..]);
    let filters = filters.chain(inter::CHROMA_FILTERS.iter().map(|filter| &filter[..]));
    for pair in filters.flat_map(|filter| filter.chunks_exact(2)) {
        assert!(
            pair.iter().all(|&tap| i8::try_from(tap).is_ok()),
            "{pair:?}"
        );
        for sign in [-1, 1] {
            let extreme: i32 = pair.iter().map(|&tap| (sign * tap).max(0) * 255).sum();
            assert!(i16::try_from(sign * extreme).is_ok(), "{pair:?}");
        }
    }
}

#[test]
fn bytes_at_both_extremes_of_every_filter_match_scalar() {
    for (component, taps) in [(Component::Luma, 8), (Component::Chroma, 4)] {
        let phases = if taps == 8 { 4 } else { 8 };
        let lead = taps / 2 - 1;
        for (px, py) in (0..phases).flat_map(|px| (0..phases).map(move |py| (px, py))) {
            let filter = |phase: usize| -> [i32; 8] {
                core::array::from_fn(|tap| match (phase, taps) {
                    (0, _) => 1,
                    (_, 8) => inter::LUMA_FILTERS[phase - 1][tap % taps],
                    _ => inter::CHROMA_FILTERS[phase - 1][tap % taps],
                })
            };
            let [across, down] = [filter(px), filter(py)];
            for highest in [false, true] {
                let source: Vec<u8> = (0..32 * 32)
                    .map(|n| (across[n % 32 % taps] > 0) == (down[n / 32 % taps] > 0))
                    .map(|positive| if positive == highest { 255 } else { 0 })
                    .collect();
                let reference = RefPlane::new(&source, 32, 32, 32).unwrap();
                let request = InterPrediction {
                    depth: eight(),
                    component,
                    x: lead,
                    y: lead,
                    motion: MotionVector {
                        x: px as i16,
                        y: py as i16,
                    },
                };
                for width in [2, 4, 8, 16, 22] {
                    let [mut expected, mut actual] = [(); 2].map(|()| vec![0; width * 9]);
                    let target = RectMut::new(&mut expected, width, width, 9).unwrap();
                    inter::interpolate_inter_scalar(request, reference, target).unwrap();
                    let target = RectMut::new(&mut actual, width, width, 9).unwrap();
                    interpolate_inter(request, reference, target).unwrap();
                    assert_eq!(actual, expected, "{request:?} {width} {highest}");
                }
            }
        }
    }
}

#[test]
fn bytes_combine_like_words() {
    let mut fence = Fence::new();
    let mut random = Random(0xa076_1d64_78bd_642f);
    for case in 0..4000 {
        let [width, height] = [1 + random.below(64), 1 + random.below(5)];
        let mut predictor = || {
            let (base, spread) = [(-16830, 49981), (0, 16384), (16000, 700)][random.below(3)];
            let values = (0..width * height).map(|_| base + random.below(spread) as i32);
            values.collect::<Vec<_>>()
        };
        let [first, second] = [predictor(), predictor()];
        let [first, second] =
            [&first, &second].map(|values| Rect::new(values, width, width, height).unwrap());
        let denom = random.below(8) as u8;
        let [one, two] = [(); 2].map(|()| {
            let weight = (1 << denom) + random.below(256) as i16 - 128;
            PredictionWeight::new(denom, weight, random.below(256) as i16 - 128).unwrap()
        });
        let stride = width + random.below(4);
        let output = random.bytes(stride * (height - 1) + width);
        for bi in [false, true] {
            let mut expected = words(&output);
            let target = RectMut::new(&mut expected, stride, width, height).unwrap();
            let other = bi.then_some((two, second));
            inter::combine_reference(eight(), one, first, other, target).unwrap();
            let actual = fence.hold(&output, random.below(2) == 0);
            let target = RectMut::new(actual, stride, width, height).unwrap();
            if bi {
                weight_bi(eight(), one, two, first, second, target).unwrap();
            } else {
                weight_uni(eight(), one, first, target).unwrap();
            }
            assert_eq!(words(actual), expected, "{case} {width}x{height} {bi}");
        }
    }
}

#[test]
fn bytes_predict_intra_blocks_like_words() -> Result<(), Error> {
    let mut random = Random(0xd1b5_4a32_d192_ed03);
    for n in [4, 8, 16, 32] {
        let size = BlockSize::new(n)?;
        for case in 0..35 * 24 {
            let stride = 1 + random.below(3);
            let [below, beyond] = [(); 2].map(|()| [0, n / 2, n][random.below(3)]);
            let column = random.bytes((n + below - 1) * stride + 1);
            let row = random.bytes(n + beyond);
            let corner = random.below(256) as u8;
            let mut references = [IntraReferences::new(eight()); 3];
            let [wide, narrow, runs] = &mut references;
            wide.surround(
                size,
                &IntraSides {
                    column: &words(&column),
                    stride,
                    below,
                    corner: u16::from(corner),
                    row: &words(&row),
                    beyond,
                },
            )?;
            narrow.surround(
                size,
                &IntraSides {
                    column: &column,
                    stride,
                    below,
                    corner,
                    row: &row,
                    beyond,
                },
            )?;
            runs.missing(n - below)?;
            runs.column(&column, stride, n + below)?;
            runs.sample(corner)?;
            runs.row(&row)?;
            runs.missing(n - beyond)?;
            assert_eq!(wide, narrow, "{n} {case}");
            assert_eq!(wide, runs, "{n} {case}");

            let config = IntraPrediction {
                depth: eight(),
                component: [Component::Luma, Component::Chroma][case / 35 % 2],
                mode: IntraMode::new((case % 35) as u8)?,
                strong_smoothing: case / 70 % 2 == 0,
            };
            let stride = n + random.below(4);
            let mut actual = random.bytes((n - 1) * stride + n);
            let mut expected = words(&actual);
            predict_intra(config, wide, BlockMut::new(&mut expected, stride, size)?)?;
            predict_intra(config, narrow, BlockMut::new(&mut actual, stride, size)?)?;
            assert_eq!(words(&actual), expected, "{n} {config:?}");
        }
    }
    Ok(())
}

#[test]
fn bytes_take_residuals_like_words() -> Result<(), Error> {
    let mut fence = Fence::new();
    let mut random = Random(0xe703_7ed1_a0b4_28db);
    for case in 0..12_000 {
        let n = [4, 8, 16, 32][case % 4];
        let size = BlockSize::new(n)?;
        let config = Reconstruction {
            depth: eight(),
            transform: match random.below(6) {
                0 if n == 4 => InverseTransform::Skip,
                1 if n == 4 => InverseTransform::IntraLumaDst4,
                2 => InverseTransform::Bypass,
                _ => InverseTransform::Dct,
            },
            qp: random.below(52) as u8,
        };
        let mut levels = vec![0i16; n * n];
        for _ in 0..1 + random.below(20) {
            let reach = 1 + random.below(n);
            let place = random.below(reach) * n + random.below(reach);
            levels[place] = random.below(1 << 16) as u16 as i16 >> random.below(16);
        }
        if random.below(5) == 0 {
            levels[1..].fill(0);
        }
        let levels = Block::new(&levels, n, size)?;
        let stride = n + random.below(4);
        let prediction = random.bytes((n - 1) * stride + n);
        let mut expected = words(&prediction);
        reconstruct_residual(
            config,
            levels,
            None,
            BlockMut::new(&mut expected, stride, size)?,
        )?;
        let mut scalar = prediction.clone();
        let target = BlockMut::new(&mut scalar, stride, size)?;
        reconstruct_residual_scalar(config, levels, None, target)?;
        assert_eq!(words(&scalar), expected, "{case} {n} {config:?}");
        for against_start in [false, true] {
            let actual = fence.hold(&prediction, against_start);
            reconstruct_residual(config, levels, None, BlockMut::new(actual, stride, size)?)?;
            assert_eq!(words(actual), expected, "{case} {n} {config:?}");
        }
    }
    Ok(())
}

#[test]
fn bytes_deblock_like_words() -> Result<(), Error> {
    let mut fence = Fence::new();
    let mut random = Random(0x2d35_8dcc_aa6c_78a5);
    let mut filtered = 0;
    for case in 0..6000 {
        let luma = case % 3 != 0;
        let taps = if luma { 8 } else { 4 };
        let axis = [EdgeAxis::Vertical, EdgeAxis::Horizontal][random.below(2)];
        let count = 1 + random.below(17);
        let segments = (0..count)
            .map(|_| {
                let protected = [random.below(6) == 0, random.below(6) == 0];
                let qp = 16 + random.below(36) as i32;
                let strength = [BoundaryStrength::One, BoundaryStrength::Two][random.below(2)];
                match random.below(4) {
                    0 => Ok(EdgeSegment::SKIP),
                    _ if luma => EdgeSegment::luma(eight(), qp, [0; 2], strength, protected),
                    _ => EdgeSegment::chroma(eight(), qp, 0, protected),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (lines, width) = match axis {
            EdgeAxis::Vertical => (4, count * 8 - (8 - taps)),
            EdgeAxis::Horizontal => (taps, count * 4),
        };
        let stride = width + random.below(9);
        let input = random.bytes(stride * (lines - 1) + width);
        let mut expected = words(&input);
        let mut scalar = input.clone();
        let (count, scalar_count) = if luma {
            (
                deblock_luma_run(eight(), &mut expected, stride, axis, &segments)?,
                deblock_luma_run_scalar(eight(), &mut scalar, stride, axis, &segments)?,
            )
        } else {
            (
                [
                    0,
                    0,
                    deblock_chroma_run(eight(), &mut expected, stride, axis, &segments)?,
                ],
                [
                    0,
                    0,
                    deblock_chroma_run_scalar(eight(), &mut scalar, stride, axis, &segments)?,
                ],
            )
        };
        assert_eq!((words(&scalar), scalar_count), (expected.clone(), count));
        for against_start in [false, true] {
            let actual = fence.hold(&input, against_start);
            let changed = if luma {
                deblock_luma_run(eight(), actual, stride, axis, &segments)?
            } else {
                [
                    0,
                    0,
                    deblock_chroma_run(eight(), actual, stride, axis, &segments)?,
                ]
            };
            assert_eq!(
                (words(actual), changed),
                (expected.clone(), count),
                "{case}"
            );
        }
        filtered += usize::from(words(&input) != expected);
    }
    assert!(filtered > 1000, "{filtered}");
    Ok(())
}

#[test]
fn bytes_take_sample_adaptive_offsets_like_words() -> Result<(), Error> {
    let mut fences = [Fence::new(), Fence::new()];
    let mut random = Random(0x589c_7e4b_1f36_a90d);
    for case in 0..3000 {
        let offsets: [i16; 4] = core::array::from_fn(|_| random.below(15) as i16 - 7);
        let edge = SaoEdge::new(eight(), offsets)?;
        let band = SaoBand::new(eight(), offsets, random.below(32) as u8)?;
        let size @ [width, height] = [1 + random.below(66), 1 + random.below(6)];
        let stride = width + 1 + random.below(9);
        let neighbour = [1, stride, stride + 1, stride - 1][random.below(4)];
        let extent = (height - 1) * stride + width;
        let source = random.bytes(extent + 2 * neighbour);
        let output = random.bytes(extent);
        let wide = words(&source);
        let mut expected = [words(&output), words(&output)];
        let [edges, bands] = &mut expected;
        let counts = [
            edge.apply_rows(&wide, neighbour, neighbour, edges, stride, size)?,
            band.apply_rows(bands, stride, size)?,
        ];
        let mut scalar = [output.clone(), output.clone()];
        let [edges, bands] = &mut scalar;
        let scalar_counts = [
            edge.apply_rows_scalar(&source, neighbour, neighbour, edges, stride, size)?,
            band.apply_rows_scalar(bands, stride, size)?,
        ];
        assert_eq!(scalar.map(|block| words(&block)), expected, "{case}");
        assert_eq!(scalar_counts, counts, "{case}");
        for against_start in [false, true] {
            let [first, second] = &mut fences;
            let held = first.hold(&source, against_start);
            let target = second.hold(&output, against_start);
            let count = edge.apply_rows(held, neighbour, neighbour, target, stride, size)?;
            assert_eq!((words(target), count), (expected[0].clone(), counts[0]));
            let target = second.hold(&output, against_start);
            let count = band.apply_rows(target, stride, size)?;
            assert_eq!((words(target), count), (expected[1].clone(), counts[1]));
        }

        let rows = [0, neighbour, 2 * neighbour].map(|at| &source[at..at + width]);
        let wides = rows.map(words);
        let (mut narrow, mut expected) = (vec![0u8; width], vec![0u16; width]);
        assert_eq!(
            edge.apply(rows[1], [rows[0], rows[2]], &mut narrow)?,
            edge.apply(&wides[1], [&wides[0], &wides[2]], &mut expected)?
        );
        assert_eq!(words(&narrow), expected, "{case}");
        let (mut narrow, mut expected) = (rows[1].to_vec(), wides[1].clone());
        assert_eq!(band.apply(&mut narrow)?, band.apply(&mut expected)?);
        assert_eq!(words(&narrow), expected, "{case}");
    }
    Ok(())
}

#[test]
fn bytes_are_refused_at_ten_bits_before_any_write() -> Result<(), Error> {
    let refused = Err(Error::BitDepth);
    let source = [90u8; 32 * 32];
    let mut output = [7u8; 64];
    let plane = RefPlane::new(&source, 32, 32, 32)?;
    let request = InterPrediction {
        depth: ten(),
        component: Component::Luma,
        x: 8,
        y: 8,
        motion: MotionVector { x: 1, y: 1 },
    };
    let mut predictor = [5; 64];
    let mut rows = [0; 512];
    let target = RectMut::new(&mut predictor, 8, 8, 8)?;
    assert_eq!(interpolate_inter(request, plane, target), refused);
    let target = RectMut::new(&mut predictor, 8, 8, 8)?;
    assert_eq!(
        inter::interpolate_inter_scalar(request, plane, target),
        refused
    );
    assert_eq!(predictor, [5; 64]);
    let target = RectMut::new(&mut output, 8, 8, 8)?;
    let result = predict_inter_uni(request, plane, target, &mut predictor, &mut rows);
    assert_eq!(result, refused);
    let first = predict_inter_first(request, plane, [8, 8], &mut predictor, &mut rows);
    assert!(matches!(first, Err(Error::BitDepth)));
    let level = [0; 64];
    let level = Rect::new(&level, 8, 8, 8)?;
    assert_eq!(
        predict_uni(ten(), level, RectMut::new(&mut output, 8, 8, 8)?),
        refused
    );
    assert_eq!(
        predict_bi(ten(), level, level, RectMut::new(&mut output, 8, 8, 8)?),
        refused
    );

    let size = BlockSize::new(8)?;
    let mut references = IntraReferences::new(ten());
    references.missing(33)?;
    let config = IntraPrediction {
        depth: ten(),
        component: Component::Luma,
        mode: IntraMode::new(1)?,
        strong_smoothing: false,
    };
    let target = BlockMut::new(&mut output, 8, size)?;
    assert_eq!(predict_intra(config, &references, target), refused);
    let levels = [100; 64];
    let levels = Block::new(&levels, 8, size)?;
    for transform in [InverseTransform::Dct, InverseTransform::Bypass] {
        let config = Reconstruction {
            depth: ten(),
            transform,
            qp: 30,
        };
        let target = BlockMut::new(&mut output, 8, size)?;
        assert_eq!(reconstruct_residual(config, levels, None, target), refused);
        let target = BlockMut::new(&mut output, 8, size)?;
        assert_eq!(
            reconstruct_residual_scalar(config, levels, None, target),
            refused
        );
    }

    let (two, axis) = (BoundaryStrength::Two, EdgeAxis::Horizontal);
    let luma = [EdgeSegment::luma(ten(), 40, [0; 2], two, [false; 2])?];
    let chroma = [EdgeSegment::chroma(ten(), 40, 0, [false; 2])?];
    let run = deblock_luma_run(ten(), &mut output, 8, axis, &luma);
    assert_eq!(run, Err(Error::BitDepth));
    let run = deblock_luma_run_scalar(ten(), &mut output, 8, axis, &luma);
    assert_eq!(run, Err(Error::BitDepth));
    let run = deblock_chroma_run(ten(), &mut output, 8, axis, &chroma);
    assert_eq!(run, Err(Error::BitDepth));
    let run = deblock_chroma_run_scalar(ten(), &mut output, 8, axis, &chroma);
    assert_eq!(run, Err(Error::BitDepth));

    let (edge, band) = (
        SaoEdge::new(ten(), [3; 4])?,
        SaoBand::new(ten(), [3; 4], 0)?,
    );
    let size = [8, 8];
    for result in [
        band.apply(&mut output),
        band.apply_rows(&mut output, 8, size),
        band.apply_rows_scalar(&mut output, 8, size),
        edge.apply(&source[..64], [&source[..64]; 2], &mut output),
        edge.apply_rows(&source, 40, 8, &mut output, 8, size),
        edge.apply_rows_scalar(&source, 40, 8, &mut output, 8, size),
    ] {
        assert_eq!(result, Err(Error::BitDepth));
    }
    assert_eq!(output, [7; 64]);
    assert!(samples_fit(ten(), &output) && samples_fit(eight(), &[u8::MAX; 99]));
    Ok(())
}
