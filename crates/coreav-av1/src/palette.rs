//! Palettes (sections 5.11.46, 5.11.49 and 5.11.50): each block's palette
//! colors, the cache of its neighbours' colors, and its color index maps,
//! with the CDF selection of 8.3.2.

use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::symbol::Symbols;
use crate::tables::{
    DC_PRED, MI_HEIGHT_LOG2, MI_SIZE, MI_WIDTH_LOG2, PALETTE_COLOR_CONTEXT,
    PALETTE_COLOR_HASH_MULTIPLIERS, PALETTE_COLORS, PALETTE_NUM_NEIGHBORS,
};
use crate::tile::{Block, Tile, at, block_height, block_width, read_ns, symbol};

/// The largest width and height of a block with a palette, and of its
/// color index maps.
pub(crate) const MAP_SIZE: usize = 64;

/// A color index map, `ColorMapY` or `ColorMapUV`, indexed by row then
/// column.
pub(crate) type ColorMap = [[u8; MAP_SIZE]; MAP_SIZE];

/// The width and height of the color index map of a block of size `mi_size`
/// in a plane whose subsampling is `(sub_x, sub_y)`: `blockWidth` and
/// `blockHeight` of `palette_tokens( )` (5.11.49), where a chroma side of 2
/// samples, of a 4x16 or 16x4 block, becomes 4.
pub(crate) fn color_map_size(mi_size: usize, (sub_x, sub_y): (usize, usize)) -> (usize, usize) {
    (
        (block_width(mi_size) >> sub_x).max(4),
        (block_height(mi_size) >> sub_y).max(4),
    )
}

/// One plane's palette of a block: `PaletteSizes[ plane ]` and
/// `PaletteColors[ plane ]`, where plane 1 holds the U colors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) size: u8,
    pub(crate) colors: [u16; PALETTE_COLORS],
}

impl Palette {
    pub(crate) fn colors(&self) -> &[u16] {
        self.colors
            .get(..usize::from(self.size))
            .unwrap_or(&self.colors)
    }
}

/// `CeilLog2( x )` (4.7).
fn ceil_log2(x: u32) -> u32 {
    if x < 2 { 0 } else { (x - 1).ilog2() + 1 }
}

impl<S: Symbols> Tile<'_, S> {
    /// The palettes of the block above, as `PaletteSizes` and
    /// `PaletteColors` hold them at `[ MiRow - 1 ][ MiCol ]`: within a
    /// tile, the last block decoded over a column is the one above the
    /// next block there.
    fn palette_above(&self, b: &Block, plane: usize) -> Palette {
        self.above_palette
            .get(b.mi_col)
            .map_or_else(Palette::default, |p| at(p, plane))
    }

    /// The palettes of the block to the left, at `[ MiRow ][ MiCol - 1 ]`,
    /// as [`Tile::palette_above`] reads those above.
    fn palette_left(&self, b: &Block, plane: usize) -> Palette {
        self.left_palette
            .get(b.mi_row)
            .map_or_else(Palette::default, |p| at(p, plane))
    }

    /// Records the block's palettes for the blocks below and to its right.
    pub(crate) fn store_palettes(&mut self, b: &Block, bw4: usize, bh4: usize) {
        for p in self.above_palette.iter_mut().skip(b.mi_col).take(bw4) {
            *p = b.palette;
        }
        for p in self.left_palette.iter_mut().skip(b.mi_row).take(bh4) {
            *p = b.palette;
        }
    }

    /// `palette_mode_info( )` (5.11.46).
    pub(crate) fn palette_mode_info(&mut self, b: &mut Block) -> Result<()> {
        let bsize_ctx = (usize::from(at(&MI_WIDTH_LOG2, b.mi_size))
            + usize::from(at(&MI_HEIGHT_LOG2, b.mi_size)))
        .saturating_sub(2);
        let bit_depth = u32::from(self.seq.color.bit_depth);
        if b.y_mode == DC_PRED {
            let ctx = usize::from(b.avail_u && self.palette_above(b, 0).size > 0)
                + usize::from(b.avail_l && self.palette_left(b, 0).size > 0);
            let has_palette_y = symbol(
                &mut self.sd,
                self.cdf
                    .palette_y_mode
                    .get_mut(bsize_ctx)
                    .and_then(|c| c.get_mut(ctx)),
            )? == 1;
            if has_palette_y {
                let size = symbol(&mut self.sd, self.cdf.palette_y_size.get_mut(bsize_ctx))? + 2;
                let cache = self.get_palette_cache(b, 0);
                b.palette[0] = self.palette_colors(size, cache.colors(), bit_depth, true);
            }
        }
        if b.has_chroma && b.uv_mode == DC_PRED {
            let ctx = usize::from(b.palette[0].size > 0);
            let has_palette_uv = symbol(&mut self.sd, self.cdf.palette_uv_mode.get_mut(ctx))? == 1;
            if has_palette_uv {
                let size = symbol(&mut self.sd, self.cdf.palette_uv_size.get_mut(bsize_ctx))? + 2;
                let cache = self.get_palette_cache(b, 1);
                b.palette[1] = self.palette_colors(size, cache.colors(), bit_depth, false);
                b.palette_colors_v = self.palette_colors_v(size, bit_depth);
            }
        }
        Ok(())
    }

    /// `palette_colors_y` (`luma`) or `palette_colors_u` of a palette of
    /// `size` colors, from the cache and the stream, sorted.
    fn palette_colors(
        &mut self,
        size: usize,
        cache: &[u16],
        bit_depth: u32,
        luma: bool,
    ) -> Palette {
        let sd = &mut self.sd;
        let max = (1u32 << bit_depth) - 1;
        let mut p = Palette {
            size: size as u8,
            ..Palette::default()
        };
        let mut slots = p.colors.iter_mut().take(size);
        let mut idx = 0;
        let mut last = 0;
        for &color in cache {
            if idx >= size {
                break;
            }
            if sd.read_literal(1) == 1 {
                if let Some(slot) = slots.next() {
                    *slot = color;
                }
                idx += 1;
            }
        }
        if idx < size {
            last = sd.read_literal(bit_depth);
            if let Some(slot) = slots.next() {
                *slot = last as u16;
            }
            idx += 1;
        }
        let mut palette_bits = 0;
        if idx < size {
            let min_bits = bit_depth - 3;
            palette_bits = min_bits + sd.read_literal(2);
        }
        for slot in slots {
            let delta = sd.read_literal(palette_bits) + u32::from(luma);
            last = (last + delta).min(max);
            *slot = last as u16;
            let range = (1 << bit_depth) - last - u32::from(luma);
            palette_bits = palette_bits.min(ceil_log2(range));
        }
        if let Some(colors) = p.colors.get_mut(..size) {
            colors.sort_unstable();
        }
        p
    }

    /// `palette_colors_v` of a palette of `size` colors.
    fn palette_colors_v(&mut self, size: usize, bit_depth: u32) -> [u16; PALETTE_COLORS] {
        let sd = &mut self.sd;
        let mut colors = [0; PALETTE_COLORS];
        let mut slots = colors.iter_mut().take(size);
        if sd.read_literal(1) == 1 {
            let min_bits = bit_depth - 4;
            let max_val = 1i32 << bit_depth;
            let palette_bits = min_bits + sd.read_literal(2);
            let mut last = sd.read_literal(bit_depth) as i32;
            if let Some(slot) = slots.next() {
                *slot = last as u16;
            }
            for slot in slots {
                let mut palette_delta_v = sd.read_literal(palette_bits) as i32;
                if palette_delta_v != 0 && sd.read_literal(1) == 1 {
                    palette_delta_v = -palette_delta_v;
                }
                let mut val = last + palette_delta_v;
                if val < 0 {
                    val += max_val;
                }
                if val >= max_val {
                    val -= max_val;
                }
                last = val.clamp(0, max_val - 1);
                *slot = last as u16;
            }
        } else {
            for slot in slots {
                *slot = sd.read_literal(bit_depth) as u16;
            }
        }
        colors
    }

    /// `get_palette_cache( plane )` (5.11.46): the colors of the palettes
    /// above and to the left, merged in ascending order without repeats.
    fn get_palette_cache(&self, b: &Block, plane: usize) -> Cache {
        let above = if (b.mi_row * MI_SIZE) % 64 != 0 {
            self.palette_above(b, plane)
        } else {
            Palette::default()
        };
        let left = if b.avail_l {
            self.palette_left(b, plane)
        } else {
            Palette::default()
        };
        palette_cache(above.colors(), left.colors())
    }

    /// `palette_tokens( )` (5.11.49): the block's `ColorMapY` and
    /// `ColorMapUV`.
    pub(crate) fn palette_tokens(&mut self, b: &Block) -> Result<()> {
        let mut block_height = block_height(b.mi_size);
        let mut block_width = block_width(b.mi_size);
        let mut onscreen_height = block_height.min(self.mi_rows.saturating_sub(b.mi_row) * MI_SIZE);
        let mut onscreen_width = block_width.min(self.mi_cols.saturating_sub(b.mi_col) * MI_SIZE);
        let size_y = usize::from(b.palette[0].size);
        if size_y > 0 {
            let area = Area {
                block_width,
                block_height,
                onscreen_width,
                onscreen_height,
            };
            read_color_map(
                &mut self.sd,
                &mut self.cdf,
                &mut self.color_map_y,
                size_y,
                area,
                false,
            )?;
        }
        let size_uv = usize::from(b.palette[1].size);
        if size_uv > 0 {
            block_height >>= self.sub_y;
            block_width >>= self.sub_x;
            onscreen_height >>= self.sub_y;
            onscreen_width >>= self.sub_x;
            if block_width < 4 {
                block_width += 2;
                onscreen_width += 2;
            }
            if block_height < 4 {
                block_height += 2;
                onscreen_height += 2;
            }
            let area = Area {
                block_width,
                block_height,
                onscreen_width,
                onscreen_height,
            };
            read_color_map(
                &mut self.sd,
                &mut self.cdf,
                &mut self.color_map_uv,
                size_uv,
                area,
                true,
            )?;
        }
        Ok(())
    }
}

/// The merge of `get_palette_cache( plane )` (5.11.46) of the above and
/// left colors, each in ascending order.
fn palette_cache(above: &[u16], left: &[u16]) -> Cache {
    let mut cache = Cache::default();
    let (mut above_idx, mut left_idx) = (0, 0);
    while let (Some(&above_c), Some(&left_c)) = (above.get(above_idx), left.get(left_idx)) {
        if left_c < above_c {
            cache.push(left_c);
            left_idx += 1;
        } else {
            cache.push(above_c);
            above_idx += 1;
            if left_c == above_c {
                left_idx += 1;
            }
        }
    }
    for &val in above
        .iter()
        .skip(above_idx)
        .chain(left.iter().skip(left_idx))
    {
        cache.push(val);
    }
    cache
}

/// `PaletteCache` and the number of colors in it.
#[derive(Clone, Copy, Default)]
struct Cache {
    colors: [u16; 2 * PALETTE_COLORS],
    n: usize,
}

impl Cache {
    /// Appends `color` unless it repeats the last color.
    fn push(&mut self, color: u16) {
        let last = self.n.checked_sub(1).and_then(|i| self.colors.get(i));
        if last == Some(&color) {
            return;
        }
        if let Some(slot) = self.colors.get_mut(self.n) {
            *slot = color;
            self.n += 1;
        }
    }

    fn colors(&self) -> &[u16] {
        self.colors.get(..self.n).unwrap_or(&self.colors)
    }
}

/// The sizes of a color index map: the block's and the part of it inside
/// the frame.
#[derive(Clone, Copy)]
struct Area {
    block_width: usize,
    block_height: usize,
    onscreen_width: usize,
    onscreen_height: usize,
}

/// One plane's part of `palette_tokens( )` (5.11.49): reads `map` for a
/// palette of `n` colors in wavefront order, then extends it past the
/// frame's edge.
fn read_color_map<S: Symbols>(
    sd: &mut S,
    cdf: &mut Cdfs,
    map: &mut ColorMap,
    n: usize,
    area: Area,
    uv: bool,
) -> Result<()> {
    let Area {
        block_width,
        block_height,
        onscreen_width,
        onscreen_height,
    } = area;
    if block_width > MAP_SIZE
        || block_height > MAP_SIZE
        || onscreen_width == 0
        || onscreen_height == 0
    {
        return Err(Error::Invalid("a palette block's size is out of range"));
    }
    let color_index_map = read_ns(sd, n as i32);
    set(map, 0, 0, color_index_map as u8);
    for i in 1..onscreen_height + onscreen_width - 1 {
        let first = i.min(onscreen_width - 1);
        let last = (i + 1).saturating_sub(onscreen_height);
        for j in (last..=first).rev() {
            let (hash, color_order) = get_palette_color_context(map, i - j, j, n);
            let ctx = usize::try_from(at(&PALETTE_COLOR_CONTEXT, hash))
                .map_err(|_| Error::Invalid("a palette color context is out of range"))?;
            let idx = palette_color_idx(sd, cdf, uv, n, ctx)?;
            set(map, i - j, j, at(&color_order, idx));
        }
    }
    for row in map.iter_mut().take(onscreen_height) {
        let edge = at(row, onscreen_width - 1);
        for v in row.iter_mut().take(block_width).skip(onscreen_width) {
            *v = edge;
        }
    }
    let edge = map
        .get(onscreen_height - 1)
        .copied()
        .unwrap_or([0; MAP_SIZE]);
    for row in map.iter_mut().take(block_height).skip(onscreen_height) {
        for (v, &e) in row.iter_mut().zip(&edge).take(block_width) {
            *v = e;
        }
    }
    Ok(())
}

fn set(map: &mut ColorMap, r: usize, c: usize, v: u8) {
    if let Some(slot) = map.get_mut(r).and_then(|row| row.get_mut(c)) {
        *slot = v;
    }
}

/// `palette_color_idx_y` (`uv` false) or `palette_color_idx_uv` of a
/// palette of `n` colors, with the CDF of 8.3.2.
fn palette_color_idx<S: Symbols>(
    sd: &mut S,
    cdf: &mut Cdfs,
    uv: bool,
    n: usize,
    ctx: usize,
) -> Result<usize> {
    match (uv, n) {
        (false, 2) => symbol(sd, cdf.palette_size2_y_color.get_mut(ctx)),
        (false, 3) => symbol(sd, cdf.palette_size3_y_color.get_mut(ctx)),
        (false, 4) => symbol(sd, cdf.palette_size4_y_color.get_mut(ctx)),
        (false, 5) => symbol(sd, cdf.palette_size5_y_color.get_mut(ctx)),
        (false, 6) => symbol(sd, cdf.palette_size6_y_color.get_mut(ctx)),
        (false, 7) => symbol(sd, cdf.palette_size7_y_color.get_mut(ctx)),
        (false, 8) => symbol(sd, cdf.palette_size8_y_color.get_mut(ctx)),
        (true, 2) => symbol(sd, cdf.palette_size2_uv_color.get_mut(ctx)),
        (true, 3) => symbol(sd, cdf.palette_size3_uv_color.get_mut(ctx)),
        (true, 4) => symbol(sd, cdf.palette_size4_uv_color.get_mut(ctx)),
        (true, 5) => symbol(sd, cdf.palette_size5_uv_color.get_mut(ctx)),
        (true, 6) => symbol(sd, cdf.palette_size6_uv_color.get_mut(ctx)),
        (true, 7) => symbol(sd, cdf.palette_size7_uv_color.get_mut(ctx)),
        (true, 8) => symbol(sd, cdf.palette_size8_uv_color.get_mut(ctx)),
        _ => Err(Error::Invalid("a palette size is out of range")),
    }
}

/// `get_palette_color_context( colorMap, r, c, n )` (5.11.50):
/// `ColorContextHash` and `ColorOrder`.
fn get_palette_color_context(
    map: &ColorMap,
    r: usize,
    c: usize,
    n: usize,
) -> (usize, [u8; PALETTE_COLORS]) {
    let mut scores = [0usize; PALETTE_COLORS];
    let mut color_order: [u8; PALETTE_COLORS] = core::array::from_fn(|i| i as u8);
    let mut score = |r: usize, c: usize, add: usize| {
        let neighbor = map.get(r).map_or(0, |row| at(row, c));
        if let Some(s) = scores.get_mut(usize::from(neighbor)) {
            *s += add;
        }
    };
    if c > 0 {
        score(r, c - 1, 2);
    }
    if r > 0 && c > 0 {
        score(r - 1, c - 1, 1);
    }
    if r > 0 {
        score(r - 1, c, 2);
    }
    for i in 0..PALETTE_NUM_NEIGHBORS {
        let mut max_score = at(&scores, i);
        let mut max_idx = i;
        for j in i + 1..n {
            if at(&scores, j) > max_score {
                max_score = at(&scores, j);
                max_idx = j;
            }
        }
        if max_idx != i {
            if let Some(s) = scores.get_mut(i..=max_idx) {
                s.rotate_right(1);
            }
            if let Some(o) = color_order.get_mut(i..=max_idx) {
                o.rotate_right(1);
            }
        }
    }
    let hash = scores
        .iter()
        .zip(&PALETTE_COLOR_HASH_MULTIPLIERS)
        .map(|(&s, &m)| s * usize::from(m))
        .sum();
    (hash, color_order)
}

#[cfg(test)]
mod tests;
