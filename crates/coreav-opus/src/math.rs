//! The few functions of real numbers the codec needs in `f32`, without
//! the C math library that `std`'s would link into every process
//! (`docs/design/audio-decode.md`, MP3 "Tables").

use core::f32::consts::LN_2;

/// 2^x to within a few units of the last place; 0 below 2^-126.
pub(crate) fn exp2(x: f32) -> f32 {
    if x.is_nan() || x <= -126.0 {
        return 0.0;
    }
    if x >= 128.0 {
        return f32::INFINITY;
    }
    // x = whole + f with f in [-1/2, 1/2].
    let mut whole = x as i32;
    if whole as f32 > x {
        whole -= 1;
    }
    let mut f = x - whole as f32;
    if f > 0.5 {
        whole += 1;
        f -= 1.0;
    }
    // e^(f ln 2) by its Taylor series; the next term is below 2^-27.
    let t = f * LN_2;
    let series = 1.0
        + t * (1.0
            + t * (1.0 / 2.0
                + t * (1.0 / 6.0
                    + t * (1.0 / 24.0
                        + t * (1.0 / 120.0 + t * (1.0 / 720.0 + t * (1.0 / 5040.0)))))));
    match u32::try_from(whole + 127) {
        Ok(biased) if biased > 0 => series * f32::from_bits(biased << 23),
        _ => 0.0,
    }
}

/// The integer nearest `x`, halves away from 0; 0 for NaN.
pub(crate) fn nearest(x: f32) -> i32 {
    (x + if x < 0.0 { -0.5 } else { 0.5 }) as i32
}

/// log2(x) for a normal positive `x`, to within a few units of the last
/// place.
#[cfg(any(test, feature = "encoder"))]
pub(crate) fn log2(x: f32) -> f32 {
    let bits = x.to_bits();
    // x = 2^whole * f with f from sqrt(1/2) to sqrt(2).
    let mut whole = (bits >> 23) as i32 - 127;
    let mut f = f64::from(f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000));
    if f > core::f64::consts::SQRT_2 {
        f *= 0.5;
        whole += 1;
    }
    // ln f = 2 atanh((f - 1) / (f + 1)); the next term is below 2^-34.
    let t = (f - 1.0) / (f + 1.0);
    let t2 = t * t;
    let series =
        1.0 + t2 * (1.0 / 3.0 + t2 * (1.0 / 5.0 + t2 * (1.0 / 7.0 + t2 * (1.0 / 9.0 + t2 / 11.0))));
    (f64::from(whole) + 2.0 * core::f64::consts::LOG2_E * t * series) as f32
}

/// The angle whose tangent is `y / x`, neither below 0, as a fraction of a
/// quarter turn; 0 for two zeros.
pub(crate) fn quarter_turns(y: f32, x: f32) -> f32 {
    use core::f64::consts::{FRAC_2_PI, SQRT_2};
    let (y, x) = (f64::from(y), f64::from(x));
    let (small, large) = if y <= x { (y, x) } else { (x, y) };
    if large <= 0.0 {
        return 0.0;
    }
    // Above tan(pi/8), atan r = pi/4 + atan((r - 1) / (r + 1)).
    let mut r = small / large;
    let mut turns = 0.0;
    if r > SQRT_2 - 1.0 {
        r = (r - 1.0) / (r + 1.0);
        turns = 0.5;
    }
    // The Taylor series; the next term is below 2^-28.
    let r2 = r * r;
    let series = (0..10)
        .rev()
        .fold(0.0, |acc, k| 1.0 / f64::from(2 * k + 1) - r2 * acc);
    turns += FRAC_2_PI * r * series;
    (if y <= x { turns } else { 1.0 - turns }) as f32
}

/// cos(pi/2 x) for x in [0, 1], as the spreading rotation takes it, by the
/// Taylor series of the cosine below 1/2 and of the sine of the complement
/// above, whose arguments stay within pi/4.
pub(crate) fn cos_half_pi(x: f32) -> f32 {
    let x = f64::from(x.clamp(0.0, 1.0));
    let r = core::f64::consts::FRAC_PI_2 * if x <= 0.5 { x } else { 1.0 - x };
    let r2 = r * r;
    // 1/2!, 1/4!, ... 1/12! and 1/3!, 1/5!, ... 1/13!, alternating in sign.
    let horner = |c: [f64; 6]| c.iter().rev().fold(0.0, |acc, &c| (acc + c) * r2);
    if x <= 0.5 {
        let even = [
            -1.0 / 2.0,
            1.0 / 24.0,
            -1.0 / 720.0,
            1.0 / 40_320.0,
            -1.0 / 3_628_800.0,
            1.0 / 479_001_600.0,
        ];
        (1.0 + horner(even)) as f32
    } else {
        let odd = [
            -1.0 / 6.0,
            1.0 / 120.0,
            -1.0 / 5_040.0,
            1.0 / 362_880.0,
            -1.0 / 39_916_800.0,
            1.0 / 6_227_020_800.0,
        ];
        (r * (1.0 + horner(odd))) as f32
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exp2_matches_std() {
        for i in -1300..=400 {
            let x = i as f32 * 0.0937;
            let (got, want) = (super::exp2(x), x.exp2());
            assert!(
                (got - want).abs() <= 4.0 * f32::EPSILON * want,
                "{x}: {got} {want}"
            );
        }
        assert_eq!(super::exp2(-200.0), 0.0);
        assert_eq!(super::exp2(0.0), 1.0);
    }

    #[test]
    fn log2_matches_std() {
        for i in -12_000..12_000 {
            let x = (i as f32 * 0.0103).exp2();
            let (got, want) = (f64::from(super::log2(x)), f64::from(x).log2());
            let last = f64::from(f32::EPSILON) * want.abs().max(0.01);
            assert!((got - want).abs() <= 2.0 * last, "{x}: {got} {want}");
        }
        assert_eq!(super::log2(1.0), 0.0);
        assert_eq!(super::log2(0.125), -3.0);
    }

    #[test]
    fn quarter_turns_match_std() {
        for i in 0..=1000 {
            let want = f64::from(i) / 1000.0;
            let (y, x) = (want * core::f64::consts::FRAC_PI_2).sin_cos();
            let got = super::quarter_turns(3.0 * y as f32, 3.0 * x.max(0.0) as f32);
            assert!((f64::from(got) - want).abs() < 2e-7, "{want}: {got}");
        }
        assert_eq!(super::quarter_turns(0.0, 0.0), 0.0);
        assert_eq!(super::quarter_turns(1.0, 0.0), 1.0);
    }

    #[test]
    fn nearest_rounds_and_saturates() {
        for (x, want) in [(0.4, 0), (0.6, 1), (-0.4, 0), (-0.6, -1), (-7.0, -7)] {
            assert_eq!(super::nearest(x), want, "{x}");
        }
        assert_eq!(super::nearest(f32::NAN), 0);
        assert_eq!(super::nearest(f32::INFINITY), i32::MAX);
    }

    #[test]
    fn cos_half_pi_matches_std() {
        for i in 0..=1000 {
            let x = i as f32 / 1000.0;
            let want = (core::f32::consts::FRAC_PI_2 * x).cos();
            assert!((super::cos_half_pi(x) - want).abs() < 2e-7, "{x}");
        }
    }
}
