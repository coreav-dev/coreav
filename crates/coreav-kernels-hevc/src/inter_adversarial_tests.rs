#![allow(clippy::indexing_slicing)]

use crate::inter::{combine_reference, interpolate_inter_scalar};
use crate::*;
use std::{eprintln, format, vec, vec::Vec};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below((hi - lo + 1) as u64) as i64
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
}

const LUMA: [[i32; 8]; 3] = [
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];
const CHROMA: [[i32; 4]; 7] = [
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

fn iterations(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn seed() -> u64 {
    std::env::var("SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x9e37_79b9_7f4a_7c15)
}

fn sign(filter: &[i32], index: usize) -> i32 {
    filter.get(index).copied().unwrap_or(0).signum()
}

struct Plane {
    data: Vec<u16>,
    stride: usize,
    width: usize,
    height: usize,
    rows: usize,
}

fn plane(rng: &mut Rng, bits: u32, component: Component, px: i16, py: i16) -> Plane {
    let small = rng.below(3) == 0;
    let width = if small {
        rng.range(1, 8)
    } else {
        rng.range(1, 100)
    } as usize;
    let height = if small {
        rng.range(1, 8)
    } else {
        rng.range(1, 100)
    } as usize;
    let stride = width + rng.below(10) as usize;
    let extra = rng.below(4) as usize;
    let mut data = vec![0xffff_u16; stride * (height - 1) + width + extra];
    let max = (1u32 << bits) - 1;
    let pattern = rng.below(7);
    let fx: Vec<i32> = filter(component, px);
    let fy: Vec<i32> = filter(component, py);
    let taps = if component == Component::Luma { 8 } else { 4 };
    let (ax, ay) = (rng.below(taps) as usize, rng.below(taps) as usize);
    let invert = rng.below(2) == 1;
    for y in 0..height {
        for x in 0..width {
            let v = match pattern {
                0 => rng.below(u64::from(max) + 1) as u32,
                1 => 0,
                2 => max,
                3 => {
                    if rng.below(2) == 0 {
                        0
                    } else {
                        max
                    }
                }
                4 | 5 => {
                    let sx = if fx.is_empty() {
                        1
                    } else {
                        sign(&fx, (x + ax) % taps as usize)
                    };
                    let sy = if fy.is_empty() {
                        1
                    } else {
                        sign(&fy, (y + ay) % taps as usize)
                    };
                    let positive = sx * sy > 0;
                    if positive != invert { max } else { 0 }
                }
                _ => {
                    if rng.below(2) == 0 {
                        rng.below(3) as u32
                    } else {
                        max - rng.below(3) as u32
                    }
                }
            };
            data[y * stride + x] = v as u16;
        }
    }
    if rng.below(8) == 0 {
        let x = rng.below(width as u64) as usize;
        let y = rng.below(height as u64) as usize;
        data[y * stride + x] = rng.pick(&[
            (max + 1) as u16,
            0x7fff,
            0x8000,
            0xffff,
            0x8000 | max as u16,
        ]);
    }
    let rows = if rng.below(10) == 0 {
        rng.range(1, height as i64) as usize
    } else {
        height
    };
    Plane {
        data,
        stride,
        width,
        height,
        rows,
    }
}

fn filter(component: Component, phase: i16) -> Vec<i32> {
    if phase == 0 {
        return Vec::new();
    }
    match component {
        Component::Luma => LUMA[phase as usize - 1].to_vec(),
        Component::Chroma => CHROMA[phase as usize - 1].to_vec(),
    }
}

fn size(rng: &mut Rng, limit: usize) -> usize {
    if rng.below(2) == 0 {
        rng.range(1, limit as i64) as usize
    } else {
        let v = rng.pick(&[
            1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 15, 16, 17, 20, 24, 28, 31, 32, 33, 36, 40, 47, 48, 56,
            60, 63, 64,
        ]);
        v.min(limit)
    }
}

#[test]
fn adversarial_interpolation_matches_the_scalar_path() {
    let mut rng = Rng(seed());
    let n = iterations("INTERP_ITERATIONS", 3000);
    let mut checked = [0usize; 4];
    for case in 0..n {
        let bits = rng.pick(&[8u8, 10]);
        let component = if rng.below(2) == 0 {
            Component::Luma
        } else {
            Component::Chroma
        };
        let (phases, limit) = if component == Component::Luma {
            (4i16, 64)
        } else {
            (8i16, 32)
        };
        let k = (case % 64) as i16;
        let px = k % phases;
        let py = (k / phases) % phases;
        let p = plane(&mut rng, u32::from(bits), component, px, py);
        let width = size(&mut rng, limit);
        let height = size(&mut rng, limit);
        let x = if rng.below(50) == 0 {
            i32::MAX as usize
        } else {
            rng.range(0, p.width as i64 + 8) as usize
        };
        let y = rng.range(0, p.height as i64 + 8) as usize;
        let span = |r: usize, rng: &mut Rng| -> i16 {
            let reach = r as i64 + 80;
            let int = match rng.below(4) {
                0 => rng.range(-reach, reach),
                1 => rng.range(-4, 4),
                2 => rng.range(-(r as i64) - 70, -(r as i64)),
                _ => rng.range(r as i64 - 4, r as i64 + 70),
            };
            (int * i64::from(phases)).clamp(-30000, 30000) as i16
        };
        let mv = MotionVector {
            x: span(p.width, &mut rng) + px,
            y: span(p.height, &mut rng) + py,
        };
        let mv = if rng.below(200) == 0 {
            MotionVector {
                x: rng.pick(&[i16::MIN, i16::MAX]),
                y: rng.pick(&[i16::MIN, i16::MAX, 0]),
            }
        } else {
            mv
        };
        let config = InterPrediction {
            depth: BitDepth::new(bits).unwrap(),
            component,
            x,
            y,
            motion: mv,
        };
        let reference = RefPlane::prefix(&p.data, p.stride, p.width, p.height, p.rows).unwrap();
        let stride = width + rng.below(10) as usize;
        let lead = rng.below(9) as usize;
        let tail = rng.below(9) as usize;
        let len = stride * (height - 1) + width;
        let fill = rng.next() as i32;
        let mut automatic = vec![fill; lead + len + tail];
        let mut scalar = automatic.clone();
        let mut ring = vec![0i32; 512 + rng.below(4) as usize];
        for v in ring.iter_mut() {
            *v = rng.next() as i32;
        }
        let ring_copy = ring.clone();
        let mut with_rows = automatic.clone();
        let a = interpolate_inter(
            config,
            reference,
            RectMut::new(&mut automatic[lead..lead + len], stride, width, height).unwrap(),
        );
        let s = interpolate_inter_scalar(
            config,
            reference,
            RectMut::new(&mut scalar[lead..lead + len], stride, width, height).unwrap(),
        );
        let r = interpolate_inter_with_rows(
            config,
            reference,
            RectMut::new(&mut with_rows[lead..lead + len], stride, width, height).unwrap(),
            &mut ring,
        );
        let ctx = format!(
            "case {case} bits {bits} {component:?} {width}x{height} at ({x},{y}) mv {mv:?} plane {}x{} stride {} rows {} ostride {stride}",
            p.width, p.height, p.stride, p.rows
        );
        assert_eq!(a, s, "result {ctx}");
        assert_eq!(automatic, scalar, "buffer {ctx}");
        assert_eq!(r, s, "rows result {ctx}");
        assert_eq!(with_rows, scalar, "rows buffer {ctx}");
        assert_eq!(&ring[512..], &ring_copy[512..], "ring tail {ctx}");
        let fill16 = rng.next() as u16;
        let mut fused = vec![fill16; lead + len + tail];
        let mut expected = fused.clone();
        let mut predictor = vec![rng.next() as i32; width * height + rng.below(3) as usize];
        let mut scratch = vec![rng.next() as i32; 512];
        let f = predict_inter_uni(
            config,
            reference,
            RectMut::new(&mut fused[lead..lead + len], stride, width, height).unwrap(),
            &mut predictor,
            &mut scratch,
        );
        let mut reference_predictor = vec![0i32; width * height];
        let e = interpolate_inter_scalar(
            config,
            reference,
            RectMut::new(&mut reference_predictor, width, width, height).unwrap(),
        )
        .and_then(|()| {
            combine_reference(
                config.depth,
                PredictionWeight::new(0, 1, 0).unwrap(),
                Rect::new(&reference_predictor, width, width, height).unwrap(),
                None,
                RectMut::new(&mut expected[lead..lead + len], stride, width, height).unwrap(),
            )
        });
        assert_eq!(f, e, "fused result {ctx}");
        assert_eq!(fused, expected, "fused buffer {ctx}");
        checked[usize::from(s.is_ok()) + 2 * usize::from(px != 0 && py != 0)] += 1;
    }
    eprintln!(
        "interpolation cases: err/ok one-axis-or-copy {:?}, err/ok two-axis {:?}",
        &checked[..2],
        &checked[2..]
    );
}

#[test]
fn adversarial_combination_matches_the_reference() {
    let mut rng = Rng(seed() ^ 0x5555);
    let n = iterations("COMBINE_ITERATIONS", 3000);
    let mut ok = 0;
    for case in 0..n {
        let bits = rng.pick(&[8u8, 10]);
        let depth = BitDepth::new(bits).unwrap();
        let (minimum, maximum) = if bits == 8 {
            (-16830, 33150)
        } else {
            (-16880, 33247)
        };
        let width = size(&mut rng, 64);
        let height = size(&mut rng, 64);
        let denom = rng.below(8) as u8;
        let weight = |rng: &mut Rng| -> PredictionWeight {
            let base = 1i32 << denom;
            let w = match rng.below(5) {
                0 => base - 128,
                1 => base + 127,
                2 => base,
                3 => 0,
                _ => base + rng.range(-128, 127) as i32,
            };
            let r = rng.range(-128, 127) as i16;
            let o = rng.pick(&[-128i16, 127, 0, r]);
            PredictionWeight::new(denom, w as i16, o).unwrap()
        };
        let predictors = |rng: &mut Rng| -> (Vec<i32>, usize) {
            let stride = width + rng.below(9) as usize;
            let mut v = vec![i32::MIN; stride * (height - 1) + width + rng.below(3) as usize];
            let pattern = rng.below(5);
            for y in 0..height {
                for x in 0..width {
                    v[y * stride + x] = match pattern {
                        0 => rng.range(minimum as i64, maximum as i64) as i32,
                        1 => maximum,
                        2 => minimum,
                        3 => {
                            if rng.below(2) == 0 {
                                minimum
                            } else {
                                maximum
                            }
                        }
                        _ => rng.range(-64, 64) as i32 + (rng.below(1 << 14) as i32),
                    };
                }
            }
            if rng.below(10) == 0 {
                let i =
                    rng.below(height as u64) as usize * stride + rng.below(width as u64) as usize;
                v[i] = rng.pick(&[minimum - 1, maximum + 1, i32::MIN, i32::MAX]);
            }
            (v, stride)
        };
        let (a, sa) = predictors(&mut rng);
        let (b, sb) = predictors(&mut rng);
        let w0 = weight(&mut rng);
        let w1 = if rng.below(20) == 0 {
            PredictionWeight::new((denom + 1) % 8, 1 << ((denom + 1) % 8), 0).unwrap()
        } else {
            weight(&mut rng)
        };
        let stride = width + rng.below(9) as usize;
        let len = stride * (height - 1) + width;
        let lead = rng.below(5) as usize;
        let fill = rng.next() as u16;
        let ra = Rect::new(&a, sa, width, height).unwrap();
        let rb = Rect::new(&b, sb, width, height).unwrap();
        let default = PredictionWeight::new(0, 1, 0).unwrap();
        for mode in 0..4 {
            let mut got = vec![fill; lead + len + 3];
            let mut want = got.clone();
            let g = {
                let o = RectMut::new(&mut got[lead..lead + len], stride, width, height).unwrap();
                match mode {
                    0 => predict_uni(depth, ra, o),
                    1 => predict_bi(depth, ra, rb, o),
                    2 => weight_uni(depth, w0, ra, o),
                    _ => weight_bi(depth, w0, w1, ra, rb, o),
                }
            };
            let w = {
                let o = RectMut::new(&mut want[lead..lead + len], stride, width, height).unwrap();
                match mode {
                    0 => combine_reference(depth, default, ra, None, o),
                    1 => combine_reference(depth, default, ra, Some((default, rb)), o),
                    2 => combine_reference(depth, w0, ra, None, o),
                    _ => combine_reference(depth, w0, ra, Some((w1, rb)), o),
                }
            };
            let ctx = format!(
                "case {case} mode {mode} bits {bits} {width}x{height} w0 {w0:?} w1 {w1:?} strides {sa} {sb} {stride}"
            );
            assert_eq!(g, w, "result {ctx}");
            assert_eq!(got, want, "buffer {ctx}");
            ok += usize::from(g.is_ok());
        }
    }
    eprintln!("combination: {} calls, {ok} ok", 4 * n);
}

#[test]
fn every_phase_pair_matches_the_scalar_path_once() {
    let widths = [1usize, 2, 3, 4, 6, 8, 12, 16, 20, 24, 31, 32, 48, 63, 64];
    let mut n = 0;
    for bits in [8u8, 10] {
        for component in [Component::Luma, Component::Chroma] {
            let (phases, limit) = if component == Component::Luma {
                (4i16, 64)
            } else {
                (8i16, 32)
            };
            for py in 0..phases {
                for px in 0..phases {
                    let width = widths[n % widths.len()].min(limit);
                    let height = 1 + n % 3;
                    n += 1;
                    let (rw, rh) = (if n % 2 == 0 { 80 } else { 5 }, 12);
                    let stride = rw + n % 3;
                    let max = (1u16 << bits) - 1;
                    let data: Vec<u16> = (0..stride * (rh - 1) + rw)
                        .map(|i| {
                            if (i * 7 + n) % 3 == 0 {
                                max
                            } else {
                                (i as u16 * 37) & max
                            }
                        })
                        .collect();
                    let reference = RefPlane::new(&data, stride, rw, rh).unwrap();
                    let config = InterPrediction {
                        depth: BitDepth::new(bits).unwrap(),
                        component,
                        x: 2,
                        y: 4,
                        motion: MotionVector {
                            x: px - phases * (n % 4) as i16,
                            y: py,
                        },
                    };
                    let ostride = width + n % 3;
                    let len = ostride * (height - 1) + width;
                    let mut a = vec![7i32; len];
                    let mut s = a.clone();
                    assert_eq!(
                        interpolate_inter(
                            config,
                            reference,
                            RectMut::new(&mut a, ostride, width, height).unwrap()
                        ),
                        interpolate_inter_scalar(
                            config,
                            reference,
                            RectMut::new(&mut s, ostride, width, height).unwrap()
                        )
                    );
                    assert_eq!(a, s);
                    let mut f = vec![7u16; len];
                    let mut predictor = vec![0; width * height];
                    let mut rows = vec![0; 512];
                    predict_inter_uni(
                        config,
                        reference,
                        RectMut::new(&mut f, ostride, width, height).unwrap(),
                        &mut predictor,
                        &mut rows,
                    )
                    .unwrap();
                    let w = PredictionWeight::new(7, 255, -128).unwrap();
                    let mut o = vec![0u16; len];
                    let mut e = o.clone();
                    let mut sc = vec![0; width * height];
                    interpolate_inter_scalar(
                        config,
                        reference,
                        RectMut::new(&mut sc, width, width, height).unwrap(),
                    )
                    .unwrap();
                    let r = Rect::new(&sc, width, width, height).unwrap();
                    weight_bi(
                        config.depth,
                        w,
                        w,
                        r,
                        r,
                        RectMut::new(&mut o, ostride, width, height).unwrap(),
                    )
                    .unwrap();
                    combine_reference(
                        config.depth,
                        w,
                        r,
                        Some((w, r)),
                        RectMut::new(&mut e, ostride, width, height).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(o, e);
                }
            }
        }
    }
}

#[test]
fn truncated_prefix_rows_reject_like_the_scalar_path() {
    let (w, h, rows) = (40usize, 20usize, 10usize);
    let mut data = vec![100u16; w * rows + 16];
    let config = InterPrediction {
        depth: BitDepth::new(8).unwrap(),
        component: Component::Luma,
        x: 0,
        y: 0,
        motion: MotionVector { x: 1, y: 4 * 3 + 1 },
    };
    let check = |data: &[u16], my: i16| {
        let config = InterPrediction {
            motion: MotionVector { x: 1, y: my },
            ..config
        };
        let reference = RefPlane::prefix(data, w, w, h, rows).unwrap();
        let mut a = vec![0i32; 64];
        let mut s = a.clone();
        let ra = interpolate_inter(config, reference, RectMut::new(&mut a, 8, 8, 8).unwrap());
        let rs =
            interpolate_inter_scalar(config, reference, RectMut::new(&mut s, 8, 8, 8).unwrap());
        (ra, rs)
    };
    let one = check(&data, -3);
    data[2 * w + 3] = 300;
    let two = check(&data, 13);
    assert_eq!(one.0, one.1);
    assert_eq!(two.0, two.1);
}
