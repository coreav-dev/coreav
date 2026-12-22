//! Intra prediction (section 7.11.2) and prediction of chroma from luma
//! (section 7.11.5).

use crate::tables::{
    DR_INTRA_DERIVATIVE, INTRA_EDGE_KERNEL, INTRA_EDGE_TAPS, INTRA_FILTER_SCALE_BITS,
    INTRA_FILTER_TAPS, SM_WEIGHTS_TX_4X4, SM_WEIGHTS_TX_8X8, SM_WEIGHTS_TX_16X16,
    SM_WEIGHTS_TX_32X32, SM_WEIGHTS_TX_64X64,
};
use crate::{BitDepth, Pixel, Plane, PlaneMut, clip1, round2, round2_signed};

/// How a block is predicted: the predictor section 7.11.2.1 chooses from
/// `mode` and `use_filter_intra`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntraMode {
    /// `DC_PRED`: the DC intra prediction process (7.11.2.5).
    Dc,
    /// A directional mode with its angle `pAngle` in degrees,
    /// `Mode_To_Angle[ mode ] + angleDelta * ANGLE_STEP`: the directional
    /// intra prediction process (7.11.2.4). The angle is 36 to 212, the
    /// range those give.
    Directional(i32),
    /// `SMOOTH_PRED` (7.11.2.6).
    Smooth,
    /// `SMOOTH_V_PRED` (7.11.2.6).
    SmoothV,
    /// `SMOOTH_H_PRED` (7.11.2.6).
    SmoothH,
    /// `PAETH_PRED`: the basic intra prediction process (7.11.2.2).
    Paeth,
    /// The recursive intra prediction process (7.11.2.3) with
    /// `filter_intra_mode`, below 5.
    Filter(u8),
}

/// One intra prediction: the inputs of the intra prediction process
/// (section 7.11.2.1) and the sequence and neighbour state it reads.
#[derive(Clone, Copy, Debug)]
pub struct Intra {
    /// `x`: the column of the block's top left sample in the plane.
    pub x: usize,
    /// `y`: its row.
    pub y: usize,
    /// `log2W`, 2 to 6.
    pub log2w: u32,
    /// `log2H`, 2 to 6.
    pub log2h: u32,
    /// `haveLeft`.
    pub have_left: bool,
    /// `haveAbove`.
    pub have_above: bool,
    /// `haveAboveRight`.
    pub have_above_right: bool,
    /// `haveBelowLeft`.
    pub have_below_left: bool,
    /// `maxX`: the largest column of the plane's decoded area.
    pub max_x: usize,
    /// `maxY`: its largest row.
    pub max_y: usize,
    /// The predictor.
    pub mode: IntraMode,
    /// With `enable_intra_edge_filter` equal to 1, the `filterType` of the
    /// intra filter type process (7.11.2.8); `None` when the edge filter is
    /// off.
    pub edge_filter: Option<bool>,
}

/// Where `AboveRow[ -2 ]` and `LeftCol[ -2 ]` are in [`Edge`].
const EDGE_START: usize = 16;
/// `AboveRow[ i ]` and `LeftCol[ i ]` for i from -16 to 143: the 2 entries
/// before index 0 that upsampling writes, and the `w + h` after it that
/// the processes read, at most 128.
type Edge = [i64; 160];

fn edge_at(edge: &Edge, i: i64) -> i64 {
    usize::try_from(i + EDGE_START as i64)
        .ok()
        .and_then(|i| edge.get(i))
        .copied()
        .unwrap_or(0)
}

fn edge_set(edge: &mut Edge, i: i64, v: i64) {
    if let Some(e) = usize::try_from(i + EDGE_START as i64)
        .ok()
        .and_then(|i| edge.get_mut(i))
    {
        *e = v;
    }
}

/// The predicted samples of a block, `pred[ i ][ j ]` at `i * 64 + j`.
type Pred = [i64; 64 * 64];

/// Predicts the block `intra` describes from the samples of `plane` above
/// and to the left of it, and writes the prediction to `plane` (the intra
/// prediction process, section 7.11.2).
///
/// Returns `None`, writing nothing, when the block or a sample the process
/// may read (up to `max_x` and `max_y`) is outside `plane`, a side is not
/// 4 to 64 samples, a neighbour said to be available would be left of
/// column 0 or above row 0, a directional angle is not 36 to 212, or a
/// filter intra mode is above 4.
pub fn predict_intra<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    intra: &Intra,
    bit_depth: BitDepth,
) -> Option<()> {
    let Intra {
        x,
        y,
        log2w,
        log2h,
        have_left,
        have_above,
        have_above_right,
        have_below_left,
        max_x,
        max_y,
        mode,
        edge_filter,
    } = *intra;
    let valid_mode = match mode {
        IntraMode::Directional(angle) => (36..=212).contains(&angle),
        IntraMode::Filter(m) => m < 5,
        _ => true,
    };
    let (w, h) = (1usize << log2w.min(6), 1usize << log2h.min(6));
    if !(2..=6).contains(&log2w)
        || !(2..=6).contains(&log2h)
        || !valid_mode
        || !plane.holds(x, y, w, h)
        || !plane.holds(0, 0, max_x.checked_add(1)?, max_y.checked_add(1)?)
        || x > max_x
        || y > max_y
        || (have_left && x == 0)
        || (have_above && y == 0)
    {
        return None;
    }
    let source = plane.as_plane();
    let at = |col: usize, row: usize| source.at(col, row);
    let mid = 1i64 << (bit_depth.bits() - 1);
    let mut above: Edge = [0; 160];
    let mut left: Edge = [0; 160];
    for i in 0..w + h {
        let a = match (have_above, have_left) {
            (false, true) => at(x - 1, y),
            (false, false) => mid - 1,
            _ => {
                let limit = max_x.min(x + (if have_above_right { 2 * w } else { w }) - 1);
                at(limit.min(x + i), y - 1)
            }
        };
        edge_set(&mut above, i as i64, a);
        let l = match (have_left, have_above) {
            (false, true) => at(x, y - 1),
            (false, false) => mid + 1,
            _ => {
                let limit = max_y.min(y + (if have_below_left { 2 * h } else { h }) - 1);
                at(x - 1, limit.min(y + i))
            }
        };
        edge_set(&mut left, i as i64, l);
    }
    let corner = match (have_above, have_left) {
        (true, true) => at(x - 1, y - 1),
        (true, false) => at(x, y - 1),
        (false, true) => at(x - 1, y),
        (false, false) => mid,
    };
    edge_set(&mut above, -1, corner);
    edge_set(&mut left, -1, corner);
    let mut pred: Pred = [0; 64 * 64];
    let block = Block { w, h, log2w, log2h };
    match mode {
        IntraMode::Filter(m) => recursive(&mut pred, &above, &left, block, m, bit_depth),
        IntraMode::Directional(angle) => {
            let edges = Edges {
                above: &mut above,
                left: &mut left,
            };
            let space = Space {
                have_above,
                have_left,
                above_px: (max_x - x + 1).min(w),
                left_px: (max_y - y + 1).min(h),
            };
            directional(
                &mut pred,
                edges,
                block,
                angle,
                space,
                edge_filter,
                bit_depth,
            );
        }
        IntraMode::Smooth | IntraMode::SmoothV | IntraMode::SmoothH => {
            smooth(&mut pred, &above, &left, block, mode);
        }
        IntraMode::Dc => dc(
            &mut pred, &above, &left, block, have_left, have_above, mid, bit_depth,
        ),
        IntraMode::Paeth => paeth(&mut pred, &above, &left, block),
    }
    for i in 0..h {
        let row = plane.row_mut(x, y + i, w);
        for (j, p) in row.iter_mut().enumerate() {
            *p = P::clip(pred.get(i * 64 + j).copied().unwrap_or(0), bit_depth);
        }
    }
    Some(())
}

/// The size of the block being predicted.
#[derive(Clone, Copy)]
struct Block {
    w: usize,
    h: usize,
    log2w: u32,
    log2h: u32,
}

fn set(pred: &mut Pred, i: usize, j: usize, v: i64) {
    if let Some(p) = pred.get_mut(i * 64 + j) {
        *p = v;
    }
}

fn get(pred: &Pred, i: usize, j: usize) -> i64 {
    pred.get(i * 64 + j).copied().unwrap_or(0)
}

/// The basic intra prediction process (section 7.11.2.2).
fn paeth(pred: &mut Pred, above: &Edge, left: &Edge, b: Block) {
    let top_left = edge_at(above, -1);
    for i in 0..b.h {
        let l = edge_at(left, i as i64);
        for j in 0..b.w {
            let a = edge_at(above, j as i64);
            let base = a + l - top_left;
            let p_left = (base - l).abs();
            let p_top = (base - a).abs();
            let p_top_left = (base - top_left).abs();
            let v = if p_left <= p_top && p_left <= p_top_left {
                l
            } else if p_top <= p_top_left {
                a
            } else {
                top_left
            };
            set(pred, i, j, v);
        }
    }
}

/// The recursive intra prediction process (section 7.11.2.3).
fn recursive(pred: &mut Pred, above: &Edge, left: &Edge, b: Block, mode: u8, bit_depth: BitDepth) {
    let taps = INTRA_FILTER_TAPS.get(usize::from(mode));
    for i2 in 0..b.h >> 1 {
        for j4 in 0..b.w >> 2 {
            let mut p = [0i64; 7];
            for (i, p) in p.iter_mut().enumerate() {
                *p = if i < 5 {
                    if i2 == 0 {
                        edge_at(above, ((j4 << 2) + i) as i64 - 1)
                    } else if j4 == 0 && i == 0 {
                        edge_at(left, ((i2 << 1) as i64) - 1)
                    } else {
                        get(pred, (i2 << 1) - 1, (j4 << 2) + i - 1)
                    }
                } else if j4 == 0 {
                    edge_at(left, ((i2 << 1) + i - 5) as i64)
                } else {
                    get(pred, (i2 << 1) + i - 5, (j4 << 2) - 1)
                };
            }
            for i1 in 0..2 {
                for j1 in 0..4 {
                    let pr: i64 = (0..7)
                        .map(|i| {
                            let tap = taps
                                .and_then(|t| t.get((i1 << 2) + j1))
                                .and_then(|t| t.get(i))
                                .copied()
                                .unwrap_or(0);
                            i64::from(tap) * p.get(i).copied().unwrap_or(0)
                        })
                        .sum();
                    let v = clip1(round2_signed(pr, INTRA_FILTER_SCALE_BITS as u32), bit_depth);
                    set(pred, (i2 << 1) + i1, (j4 << 2) + j1, v);
                }
            }
        }
    }
}

/// The DC intra prediction process (section 7.11.2.5).
#[allow(clippy::too_many_arguments)]
fn dc(
    pred: &mut Pred,
    above: &Edge,
    left: &Edge,
    b: Block,
    have_left: bool,
    have_above: bool,
    mid: i64,
    bit_depth: BitDepth,
) {
    let left_sum: i64 = (0..b.h).map(|k| edge_at(left, k as i64)).sum();
    let above_sum: i64 = (0..b.w).map(|k| edge_at(above, k as i64)).sum();
    let v = match (have_left, have_above) {
        (true, true) => {
            let n = (b.w + b.h) as i64;
            (left_sum + above_sum + (n >> 1)) / n
        }
        (true, false) => clip1((left_sum + (b.h as i64 >> 1)) >> b.log2h, bit_depth),
        (false, true) => clip1((above_sum + (b.w as i64 >> 1)) >> b.log2w, bit_depth),
        (false, false) => mid,
    };
    for i in 0..b.h {
        for j in 0..b.w {
            set(pred, i, j, v);
        }
    }
}

/// `Sm_Weights_Tx_4x4` to `Sm_Weights_Tx_64x64` by the base 2 logarithm
/// of the side.
fn sm_weights(log2: u32) -> &'static [u8] {
    match log2 {
        2 => &SM_WEIGHTS_TX_4X4,
        3 => &SM_WEIGHTS_TX_8X8,
        4 => &SM_WEIGHTS_TX_16X16,
        5 => &SM_WEIGHTS_TX_32X32,
        _ => &SM_WEIGHTS_TX_64X64,
    }
}

/// The smooth intra prediction process (section 7.11.2.6).
fn smooth(pred: &mut Pred, above: &Edge, left: &Edge, b: Block, mode: IntraMode) {
    let weight = |table: &[u8], i: usize| i64::from(table.get(i).copied().unwrap_or(0));
    let wx = sm_weights(b.log2w);
    let wy = sm_weights(b.log2h);
    let bottom_left = edge_at(left, b.h as i64 - 1);
    let top_right = edge_at(above, b.w as i64 - 1);
    for i in 0..b.h {
        for j in 0..b.w {
            let a = edge_at(above, j as i64);
            let l = edge_at(left, i as i64);
            let v = match mode {
                IntraMode::Smooth => {
                    let p = weight(wy, i) * a
                        + (256 - weight(wy, i)) * bottom_left
                        + weight(wx, j) * l
                        + (256 - weight(wx, j)) * top_right;
                    round2(p, 9)
                }
                IntraMode::SmoothV => {
                    round2(weight(wy, i) * a + (256 - weight(wy, i)) * bottom_left, 8)
                }
                _ => round2(weight(wx, j) * l + (256 - weight(wx, j)) * top_right, 8),
            };
            set(pred, i, j, v);
        }
    }
}

/// The two edges of a directional prediction, which its filters modify.
struct Edges<'a> {
    above: &'a mut Edge,
    left: &'a mut Edge,
}

/// Which edges exist and how many of their samples lie in the decoded area:
/// `Min( w, maxX - x + 1 )` and `Min( h, maxY - y + 1 )`.
#[derive(Clone, Copy)]
struct Space {
    have_above: bool,
    have_left: bool,
    above_px: usize,
    left_px: usize,
}

/// The filter corner process (section 7.11.2.7).
fn filter_corner(above: &Edge, left: &Edge) -> i64 {
    let s = edge_at(left, 0) * 5 + edge_at(above, -1) * 6 + edge_at(above, 0) * 5;
    round2(s, 4)
}

/// The intra edge filter strength selection process (section 7.11.2.9).
fn edge_strength(w: usize, h: usize, filter_type: bool, delta: i32) -> usize {
    let d = delta.abs();
    let blk_wh = w + h;
    if !filter_type {
        match blk_wh {
            0..=8 => usize::from(d >= 56),
            9..=16 => usize::from(d >= 40),
            17..=24 => usize::from(d >= 8) + usize::from(d >= 16) + usize::from(d >= 32),
            25..=32 => 1 + usize::from(d >= 4) + usize::from(d >= 32),
            _ => 3,
        }
    } else {
        match blk_wh {
            0..=8 => usize::from(d >= 40) + usize::from(d >= 64),
            9..=16 => usize::from(d >= 20) + usize::from(d >= 48),
            17..=24 => {
                if d >= 4 {
                    3
                } else {
                    0
                }
            }
            _ => 3,
        }
    }
}

/// The intra edge upsample selection process (section 7.11.2.10).
fn use_upsample(w: usize, h: usize, filter_type: bool, delta: i32) -> bool {
    let d = delta.abs();
    let blk_wh = w + h;
    if d == 0 || d >= 40 {
        false
    } else if !filter_type {
        blk_wh <= 16
    } else {
        blk_wh <= 8
    }
}

/// The intra edge upsample process (section 7.11.2.11) of the first
/// `num_px` samples of `buf`.
fn upsample(buf: &mut Edge, num_px: usize, bit_depth: BitDepth) {
    let n = num_px as i64;
    let mut dup = [0i64; 40];
    let put = |dup: &mut [i64; 40], i: i64, v: i64| {
        if let Some(d) = usize::try_from(i).ok().and_then(|i| dup.get_mut(i)) {
            *d = v;
        }
    };
    let take = |dup: &[i64; 40], i: i64| {
        usize::try_from(i)
            .ok()
            .and_then(|i| dup.get(i))
            .copied()
            .unwrap_or(0)
    };
    put(&mut dup, 0, edge_at(buf, -1));
    for i in -1..n {
        put(&mut dup, i + 2, edge_at(buf, i));
    }
    put(&mut dup, n + 2, edge_at(buf, n - 1));
    edge_set(buf, -2, take(&dup, 0));
    for i in 0..n {
        let s = -take(&dup, i) + 9 * take(&dup, i + 1) + 9 * take(&dup, i + 2) - take(&dup, i + 3);
        edge_set(buf, 2 * i - 1, clip1(round2(s, 4), bit_depth));
        edge_set(buf, 2 * i, take(&dup, i + 2));
    }
}

/// The intra edge filter process (section 7.11.2.12) of the first `sz`
/// samples of `buf`, from `buf[ -1 ]`.
fn edge_filter(buf: &mut Edge, sz: usize, strength: usize) {
    if strength == 0 {
        return;
    }
    let sz = sz as i64;
    let mut edge = [0i64; 160];
    for (i, e) in edge.iter_mut().take(sz as usize).enumerate() {
        *e = edge_at(buf, i as i64 - 1);
    }
    let kernel = INTRA_EDGE_KERNEL.get(strength - 1);
    for i in 1..sz {
        let s: i64 = (0..INTRA_EDGE_TAPS)
            .map(|j| {
                let k = (i - 2 + j as i64).clamp(0, sz - 1);
                let tap = kernel.and_then(|t| t.get(j)).copied().unwrap_or(0);
                i64::from(tap) * edge.get(k as usize).copied().unwrap_or(0)
            })
            .sum();
        edge_set(buf, i - 1, (s + 8) >> 4);
    }
}

/// `Dr_Intra_Derivative[ i ]`.
fn derivative(i: i32) -> i64 {
    usize::try_from(i)
        .ok()
        .and_then(|i| DR_INTRA_DERIVATIVE.get(i))
        .map_or(0, |&d| i64::from(d))
}

/// The directional intra prediction process (section 7.11.2.4) at angle
/// `p_angle`.
fn directional(
    pred: &mut Pred,
    edges: Edges<'_>,
    b: Block,
    p_angle: i32,
    space: Space,
    edge_filter_type: Option<bool>,
    bit_depth: BitDepth,
) {
    let Edges { above, left } = edges;
    let (w, h) = (b.w, b.h);
    let mut upsample_above = 0u32;
    let mut upsample_left = 0u32;
    if let Some(filter_type) = edge_filter_type {
        if p_angle != 90 && p_angle != 180 {
            if p_angle > 90 && p_angle < 180 && w + h >= 24 {
                let corner = filter_corner(above, left);
                edge_set(left, -1, corner);
                edge_set(above, -1, corner);
            }
            if space.have_above {
                let strength = edge_strength(w, h, filter_type, p_angle - 90);
                let num_px = space.above_px + (if p_angle < 90 { h } else { 0 }) + 1;
                edge_filter(above, num_px, strength);
            }
            if space.have_left {
                let strength = edge_strength(w, h, filter_type, p_angle - 180);
                let num_px = space.left_px + (if p_angle > 180 { w } else { 0 }) + 1;
                edge_filter(left, num_px, strength);
            }
        }
        if use_upsample(w, h, filter_type, p_angle - 90) {
            upsample_above = 1;
            upsample(above, w + (if p_angle < 90 { h } else { 0 }), bit_depth);
        }
        if use_upsample(w, h, filter_type, p_angle - 180) {
            upsample_left = 1;
            upsample(left, h + (if p_angle > 180 { w } else { 0 }), bit_depth);
        }
    }
    let (above, left) = (&*above, &*left);
    let dx = if p_angle < 90 {
        derivative(p_angle)
    } else {
        derivative(180 - p_angle)
    };
    let dy = if p_angle > 90 && p_angle < 180 {
        derivative(p_angle - 90)
    } else {
        derivative(270 - p_angle)
    };
    let interpolate = |edge: &Edge, base: i64, shift: i64| {
        round2(
            edge_at(edge, base) * (32 - shift) + edge_at(edge, base + 1) * shift,
            5,
        )
    };
    for i in 0..h as i64 {
        for j in 0..w as i64 {
            let v = if p_angle < 90 {
                let idx = (i + 1) * dx;
                let base = (idx >> (6 - upsample_above)) + (j << upsample_above);
                let shift = ((idx << upsample_above) >> 1) & 0x1f;
                let max_base_x = ((w + h - 1) as i64) << upsample_above;
                if base < max_base_x {
                    interpolate(above, base, shift)
                } else {
                    edge_at(above, max_base_x)
                }
            } else if p_angle > 90 && p_angle < 180 {
                let idx = (j << 6) - (i + 1) * dx;
                let base = idx >> (6 - upsample_above);
                if base >= -(1 << upsample_above) {
                    let shift = ((idx << upsample_above) >> 1) & 0x1f;
                    interpolate(above, base, shift)
                } else {
                    let idx = (i << 6) - (j + 1) * dy;
                    let base = idx >> (6 - upsample_left);
                    let shift = ((idx << upsample_left) >> 1) & 0x1f;
                    interpolate(left, base, shift)
                }
            } else if p_angle > 180 {
                let idx = (j + 1) * dy;
                let base = (idx >> (6 - upsample_left)) + (i << upsample_left);
                let shift = ((idx << upsample_left) >> 1) & 0x1f;
                interpolate(left, base, shift)
            } else if p_angle == 90 {
                edge_at(above, j)
            } else {
                edge_at(left, i)
            };
            set(pred, i as usize, j as usize, v);
        }
    }
}

/// One prediction of chroma from luma: the inputs of the predict chroma
/// from luma process (section 7.11.5) and the state it reads.
#[derive(Clone, Copy, Debug)]
pub struct Cfl {
    /// `startX`: the column of the block's top left sample in the chroma
    /// plane.
    pub x: usize,
    /// `startY`: its row.
    pub y: usize,
    /// `Tx_Width_Log2[ txSz ]`, 2 to 5.
    pub log2w: u32,
    /// `Tx_Height_Log2[ txSz ]`, 2 to 5.
    pub log2h: u32,
    /// `subsampling_x`.
    pub sub_x: bool,
    /// `subsampling_y`.
    pub sub_y: bool,
    /// `MaxLumaW`.
    pub max_luma_w: usize,
    /// `MaxLumaH`.
    pub max_luma_h: usize,
    /// `CflAlphaU` or `CflAlphaV`, -16 to 16.
    pub alpha: i32,
}

/// Adds to the DC prediction already in `chroma` the scaled AC part of the
/// reconstructed `luma` samples (the predict chroma from luma process,
/// section 7.11.5).
///
/// Returns `None`, writing nothing, when the block is outside `chroma`, a
/// luma sample up to `MaxLumaW` and `MaxLumaH` is outside `luma`, a side is
/// not 4 to 32 samples, `MaxLumaW` or `MaxLumaH` is smaller than the
/// subsampled step, or `alpha` is outside -16 to 16.
pub fn predict_cfl<P: Pixel>(
    chroma: &mut PlaneMut<'_, P>,
    luma: &Plane<'_, P>,
    cfl: &Cfl,
    bit_depth: BitDepth,
) -> Option<()> {
    let sub_x = usize::from(cfl.sub_x);
    let sub_y = usize::from(cfl.sub_y);
    let (w, h) = (1usize << cfl.log2w.min(5), 1usize << cfl.log2h.min(5));
    if !(2..=5).contains(&cfl.log2w)
        || !(2..=5).contains(&cfl.log2h)
        || !(-16..=16).contains(&cfl.alpha)
        || !chroma.holds(cfl.x, cfl.y, w, h)
        || !luma.holds(0, 0, cfl.max_luma_w, cfl.max_luma_h)
        || cfl.max_luma_w < 1 << sub_x
        || cfl.max_luma_h < 1 << sub_y
    {
        return None;
    }
    let mut l = [0i64; 32 * 32];
    let mut luma_avg = 0i64;
    for i in 0..h {
        let luma_y = ((cfl.y + i) << sub_y).min(cfl.max_luma_h - (1 << sub_y));
        for j in 0..w {
            let luma_x = ((cfl.x + j) << sub_x).min(cfl.max_luma_w - (1 << sub_x));
            let mut t = 0;
            for dy in 0..=sub_y {
                for dx in 0..=sub_x {
                    t += luma.at(luma_x + dx, luma_y + dy);
                }
            }
            let v = t << (3 - sub_x - sub_y);
            if let Some(slot) = l.get_mut(i * 32 + j) {
                *slot = v;
            }
            luma_avg += v;
        }
    }
    let luma_avg = round2(luma_avg, cfl.log2w + cfl.log2h);
    let alpha = i64::from(cfl.alpha);
    for i in 0..h {
        let row = chroma.row_mut(cfl.x, cfl.y + i, w);
        for (j, p) in row.iter_mut().enumerate() {
            let scaled = round2_signed(
                alpha * (l.get(i * 32 + j).copied().unwrap_or(0) - luma_avg),
                6,
            );
            *p = P::clip(p.get() + scaled, bit_depth);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
