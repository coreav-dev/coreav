//! The sample filtering process of the loop filter (section 7.14.6): the
//! filter masks, the narrow filter and the wide filters across one edge.

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::{BitDepth, Pixel, PlaneMut, round2};

/// The edges one pass of the loop filter filters (section 7.14.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// `pass` 0: vertical edges, filtered across by rows (`dx` 1).
    Vertical,
    /// `pass` 1: horizontal edges, filtered across by columns (`dy` 1).
    Horizontal,
}

/// `filterSize`: the largest filter an edge allows (section 7.14.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSize {
    /// 4 samples.
    Four,
    /// 8 samples.
    Eight,
    /// 16 samples.
    Sixteen,
}

/// The strength of an edge's filter, at 8 bits: `limit`, `blimit` and
/// `thresh` of the adaptive filter strength process (section 7.14.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Strength {
    /// `limit`.
    pub limit: u8,
    /// `blimit`.
    pub blimit: u8,
    /// `thresh`.
    pub thresh: u8,
}

/// The samples of one line across an edge: `LINE[ EDGE + k ]` is the
/// sample `k` steps past the edge, so `q0` is at `EDGE` and `p0` at
/// `EDGE - 1`.
type Line = [i64; 14];
const EDGE: i64 = 7;

fn tap(line: &Line, k: i64) -> i64 {
    usize::try_from(EDGE + k)
        .ok()
        .and_then(|i| line.get(i))
        .copied()
        .unwrap_or(0)
}

fn put(line: &mut Line, k: i64, v: i64) {
    if let Some(s) = usize::try_from(EDGE + k).ok().and_then(|i| line.get_mut(i)) {
        *s = v;
    }
}

/// Filters the first `lines` lines that cross the edge from `(x, y)` of
/// `plane`: the sample filtering process (section 7.14.6), for each
/// `MI_SIZE` (4) lines of an edge with one filter size and strength. `chroma`
/// is whether the plane is U or V. Returns `None`, writing nothing, when a
/// sample the filter may read lies outside the plane.
#[allow(clippy::too_many_arguments)]
pub fn loop_filter_edge<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    pass: Pass,
    lines: usize,
    size: FilterSize,
    chroma: bool,
    strength: Strength,
    bit_depth: BitDepth,
) -> Option<()> {
    let reach: usize = match size {
        FilterSize::Four => 2,
        FilterSize::Eight if chroma => 3,
        FilterSize::Eight => 4,
        FilterSize::Sixteen => 7,
    };
    let holds = match pass {
        Pass::Vertical => plane.holds(x.checked_sub(reach)?, y, 2 * reach, lines),
        Pass::Horizontal => plane.holds(x, y.checked_sub(reach)?, lines, 2 * reach),
    };
    if !holds {
        return None;
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        let at = (x, y);
        let done = avx2.loop_filter_edge(plane, at, pass, lines, size, chroma, strength, bit_depth);
        if done.is_some() {
            return Some(());
        }
    }
    let reach = reach as i64;
    for i in 0..lines {
        let at = |k: i64| -> (usize, usize) {
            match pass {
                Pass::Vertical => (x.wrapping_add_signed(k as isize), y + i),
                Pass::Horizontal => (x + i, y.wrapping_add_signed(k as isize)),
            }
        };
        let mut line: Line = [0; 14];
        for k in -reach..reach {
            let (sx, sy) = at(k);
            put(&mut line, k, plane.at(sx, sy));
        }
        if filter_line(&mut line, size, chroma, strength, bit_depth) {
            for k in -reach..reach {
                let (sx, sy) = at(k);
                plane.put(sx, sy, P::clip(tap(&line, k), bit_depth));
            }
        }
    }
    Some(())
}

/// The sample filtering process (section 7.14.6.1) on one line; whether it
/// changed the line.
fn filter_line(
    line: &mut Line,
    size: FilterSize,
    chroma: bool,
    strength: Strength,
    bit_depth: BitDepth,
) -> bool {
    let shift = bit_depth.bits() - 8;
    let p = |n: i64| tap(line, -n - 1);
    let q = |n: i64| tap(line, n);
    let thresh_bd = i64::from(strength.thresh) << shift;
    let hev_mask = (p(1) - p(0)).abs() > thresh_bd || (q(1) - q(0)).abs() > thresh_bd;
    let filter_len = match size {
        FilterSize::Four => 4,
        _ if chroma => 6,
        FilterSize::Eight => 8,
        FilterSize::Sixteen => 16,
    };
    let limit_bd = i64::from(strength.limit) << shift;
    let blimit_bd = i64::from(strength.blimit) << shift;
    let mut mask = (p(1) - p(0)).abs() > limit_bd
        || (q(1) - q(0)).abs() > limit_bd
        || (p(0) - q(0)).abs() * 2 + (p(1) - q(1)).abs() / 2 > blimit_bd;
    if filter_len >= 6 {
        mask |= (p(2) - p(1)).abs() > limit_bd || (q(2) - q(1)).abs() > limit_bd;
    }
    if filter_len >= 8 {
        mask |= (p(3) - p(2)).abs() > limit_bd || (q(3) - q(2)).abs() > limit_bd;
    }
    if mask {
        return false;
    }
    let threshold_bd = 1i64 << shift;
    let flat = |ns: &[i64]| {
        ns.iter()
            .all(|&n| (p(n) - p(0)).abs() <= threshold_bd && (q(n) - q(0)).abs() <= threshold_bd)
    };
    let flat_mask =
        size != FilterSize::Four && flat(if filter_len >= 8 { &[1, 2, 3] } else { &[1, 2] });
    let flat_mask2 = size == FilterSize::Sixteen && flat(&[4, 5, 6]);
    if size == FilterSize::Four || !flat_mask {
        narrow(line, hev_mask, bit_depth);
    } else if size == FilterSize::Eight || !flat_mask2 {
        wide(line, 3, chroma);
    } else {
        wide(line, 4, chroma);
    }
    true
}

/// The narrow filter process (section 7.14.6.3).
fn narrow(line: &mut Line, hev_mask: bool, bit_depth: BitDepth) {
    let bits = bit_depth.bits();
    let offset = 0x80i64 << (bits - 8);
    let filter4_clamp = |v: i64| v.clamp(-(1 << (bits - 1)), (1 << (bits - 1)) - 1);
    let ps1 = tap(line, -2) - offset;
    let ps0 = tap(line, -1) - offset;
    let qs0 = tap(line, 0) - offset;
    let qs1 = tap(line, 1) - offset;
    let filter = if hev_mask {
        filter4_clamp(ps1 - qs1)
    } else {
        0
    };
    let filter = filter4_clamp(filter + 3 * (qs0 - ps0));
    let filter1 = filter4_clamp(filter + 4) >> 3;
    let filter2 = filter4_clamp(filter + 3) >> 3;
    put(line, 0, filter4_clamp(qs0 - filter1) + offset);
    put(line, -1, filter4_clamp(ps0 + filter2) + offset);
    if !hev_mask {
        let filter = round2(filter1, 1);
        put(line, 1, filter4_clamp(qs1 - filter) + offset);
        put(line, -2, filter4_clamp(ps1 + filter) + offset);
    }
}

/// The wide filter process (section 7.14.6.4) with `log2Size` 3 or 4.
fn wide(line: &mut Line, log2_size: u32, chroma: bool) {
    let n: i64 = match (log2_size, chroma) {
        (4, _) => 6,
        (_, false) => 3,
        _ => 2,
    };
    let n2: i64 = if log2_size == 3 && !chroma { 0 } else { 1 };
    let mut f = [0i64; 12];
    for (i, out) in (-n..n).zip(f.iter_mut()) {
        let mut t = 0;
        for j in -n..=n {
            let tap_weight = if j.abs() <= n2 { 2 } else { 1 };
            t += tap(line, (i + j).clamp(-(n + 1), n)) * tap_weight;
        }
        *out = round2(t, log2_size);
    }
    for (i, &v) in (-n..n).zip(f.iter()) {
        put(line, i, v);
    }
}

#[cfg(test)]
mod tests;
