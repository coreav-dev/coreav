//! The palette prediction process (section 7.11.4).

use crate::{BitDepth, Pixel, PlaneMut, holds_rows};

/// Sets the `w` by `h` samples of `plane` at `(x, y)` to `palette[ map[ i ][
/// j ] ]`, where `map[ i ][ j ]` is `map[ i * stride + j ]` (the palette
/// prediction process, section 7.11.4, with `map` starting at the
/// transform block's entry of `ColorMapY` or `ColorMapUV`).
///
/// Returns `None`, writing nothing, when the block is outside `plane`,
/// `w` is above `stride`, `map` holds fewer than `h` rows, or an index
/// of the block is not below `palette.len()`.
#[allow(clippy::too_many_arguments)]
pub fn predict_palette<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    palette: &[u16],
    map: &[u8],
    stride: usize,
    bit_depth: BitDepth,
) -> Option<()> {
    if !plane.holds(x, y, w, h) || w > stride || !holds_rows(map.len(), w, h, stride) {
        return None;
    }
    let indices = |i: usize| map.get(i * stride..i * stride + w).unwrap_or_default();
    if (0..h).any(|i| indices(i).iter().any(|&k| usize::from(k) >= palette.len())) {
        return None;
    }
    for i in 0..h {
        for (p, &k) in plane.row_mut(x, y + i, w).iter_mut().zip(indices(i)) {
            *p = P::clip(
                i64::from(palette.get(usize::from(k)).copied().unwrap_or(0)),
                bit_depth,
            );
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
