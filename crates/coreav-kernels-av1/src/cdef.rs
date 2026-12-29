//! The constrained directional enhancement filter: the CDEF direction
//! process (section 7.15.2) and the CDEF filter process (section 7.15.3).

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::{CDEF_DIRECTIONS, CDEF_PRI_TAPS, CDEF_SEC_TAPS, DIV_TABLE};
use crate::{BitDepth, Pixel, Plane, PlaneMut};

/// The inputs of the CDEF filter process (section 7.15.3) besides the
/// block's position: `priStr`, `secStr`, `damping` and `dir`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdefStrength {
    /// `priStr`, scaled to the bit depth.
    pub pri: i64,
    /// `secStr`, scaled to the bit depth.
    pub sec: i64,
    /// `damping`.
    pub damping: i64,
    /// `dir`, below 8.
    pub dir: usize,
}

fn div_table(i: usize) -> i64 {
    DIV_TABLE.get(i).copied().map_or(0, i64::from)
}

/// The CDEF direction process (section 7.15.2) for the 8x8 block of luma
/// samples at `(x0, y0)` of `plane`: `yDir` and `var`, or `None` when the
/// block is not inside the plane.
pub fn cdef_direction<P: Pixel>(
    plane: Plane<'_, P>,
    x0: usize,
    y0: usize,
    bit_depth: BitDepth,
) -> Option<(usize, i64)> {
    if !plane.holds(x0, y0, 8, 8) {
        return None;
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        let cost = avx2.cdef_direction(&plane, (x0, y0), bit_depth);
        return Some(best_direction(&cost.map(i64::from)));
    }
    let mut cost = [0i64; 8];
    let mut partial = [[0i64; 15]; 8];
    let mut add = |dir: usize, k: usize, v: i64| {
        if let Some(s) = partial.get_mut(dir).and_then(|p| p.get_mut(k)) {
            *s += v;
        }
    };
    for i in 0..8 {
        for j in 0..8 {
            let x = (plane.at(x0 + j, y0 + i) >> (bit_depth.bits() - 8)) - 128;
            add(0, i + j, x);
            add(1, i + j / 2, x);
            add(2, i, x);
            add(3, 3 + i - j / 2, x);
            add(4, 7 + i - j, x);
            add(5, 3 - i / 2 + j, x);
            add(6, j, x);
            add(7, i / 2 + j, x);
        }
    }
    let sq = |dir: usize, k: usize| {
        let v = partial
            .get(dir)
            .and_then(|p| p.get(k))
            .copied()
            .unwrap_or(0);
        v * v
    };
    for i in 0..8 {
        cost[2] += sq(2, i);
        cost[6] += sq(6, i);
    }
    cost[2] *= div_table(8);
    cost[6] *= div_table(8);
    for i in 0..7 {
        cost[0] += (sq(0, i) + sq(0, 14 - i)) * div_table(i + 1);
        cost[4] += (sq(4, i) + sq(4, 14 - i)) * div_table(i + 1);
    }
    cost[0] += sq(0, 7) * div_table(8);
    cost[4] += sq(4, 7) * div_table(8);
    for (i, c) in cost.iter_mut().enumerate().skip(1).step_by(2) {
        for j in 0..5 {
            *c += sq(i, 3 + j);
        }
        *c *= div_table(8);
        for j in 0..3 {
            *c += (sq(i, j) + sq(i, 10 - j)) * div_table(2 * j + 2);
        }
    }
    Some(best_direction(&cost))
}

/// `yDir` and `var` from the `cost` of each direction.
fn best_direction(cost: &[i64; 8]) -> (usize, i64) {
    let mut best_cost = 0;
    let mut y_dir = 0;
    for (i, &c) in cost.iter().enumerate() {
        if c > best_cost {
            best_cost = c;
            y_dir = i;
        }
    }
    let opposite = cost.get((y_dir + 4) & 7).copied().unwrap_or(0);
    (y_dir, (best_cost - opposite) >> 10)
}

/// `FloorLog2( x )` for `x` above 0.
fn floor_log2(x: i64) -> i64 {
    i64::from(63 - x.leading_zeros())
}

fn constrain(diff: i64, threshold: i64, damping: i64) -> i64 {
    if threshold == 0 {
        return 0;
    }
    let damping_adj = (damping - floor_log2(threshold)).max(0);
    let magnitude = (threshold - (diff.abs() >> damping_adj)).clamp(0, diff.abs());
    if diff < 0 { -magnitude } else { magnitude }
}

/// The CDEF filter process (section 7.15.3) for the `w` by `h` block at
/// `(x0, y0)`: reads `src` (`CurrFrame`) and writes `dst` (`CdefFrame`),
/// whose row `to_y` is row `y0` of `src`.
/// A sample outside `src` is not available (`CdefAvailable` 0), so `src`
/// is the plane's part of the region `is_inside_filter_region` accepts.
/// Returns `None`, writing nothing, when the block is not inside both.
#[allow(clippy::too_many_arguments)]
pub fn cdef_filter<P: Pixel>(
    src: Plane<'_, P>,
    dst: &mut PlaneMut<'_, P>,
    x0: usize,
    y0: usize,
    to_y: usize,
    w: usize,
    h: usize,
    strength: CdefStrength,
    bit_depth: BitDepth,
) -> Option<()> {
    if !src.holds(x0, y0, w, h) || !dst.holds(x0, to_y, w, h) {
        return None;
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect()
        && let Some(()) = avx2.cdef_filter(&src, dst, (x0, y0, to_y), (w, h), strength, bit_depth)
    {
        return Some(());
    }
    let coeff_shift = bit_depth.bits() - 8;
    let CdefStrength {
        pri,
        sec,
        damping,
        dir,
    } = strength;
    let taps = usize::from((pri >> coeff_shift) & 1 == 1);
    let pri_taps = CDEF_PRI_TAPS.get(taps).copied().unwrap_or_default();
    let sec_taps = CDEF_SEC_TAPS.get(taps).copied().unwrap_or_default();
    let get_at = |i: usize, j: usize, dir: usize, k: usize, sign: isize| -> Option<i64> {
        let d = CDEF_DIRECTIONS.get(dir & 7)?.get(k)?;
        let y = (y0 + i).checked_add_signed(sign * d[0] as isize)?;
        let x = (x0 + j).checked_add_signed(sign * d[1] as isize)?;
        src.holds(x, y, 1, 1).then(|| src.at(x, y))
    };
    for i in 0..h {
        for j in 0..w {
            let x = src.at(x0 + j, y0 + i);
            let (mut sum, mut max, mut min) = (0i64, x, x);
            for k in 0..2 {
                let pri_tap = i64::from(pri_taps.get(k).copied().unwrap_or(0));
                let sec_tap = i64::from(sec_taps.get(k).copied().unwrap_or(0));
                for sign in [-1, 1] {
                    if let Some(p) = get_at(i, j, dir, k, sign) {
                        sum += pri_tap * constrain(p - x, pri, damping);
                        max = max.max(p);
                        min = min.min(p);
                    }
                    for dir_off in [-2isize, 2] {
                        let d = dir.wrapping_add_signed(dir_off) & 7;
                        if let Some(s) = get_at(i, j, d, k, sign) {
                            sum += sec_tap * constrain(s - x, sec, damping);
                            max = max.max(s);
                            min = min.min(s);
                        }
                    }
                }
            }
            let v = (x + ((8 + sum - i64::from(sum < 0)) >> 4)).clamp(min, max);
            dst.put(x0 + j, to_y + i, P::clip(v, bit_depth));
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
