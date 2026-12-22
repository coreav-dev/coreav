#![allow(clippy::indexing_slicing)]

//! The palette cache merge and color context (5.11.46, 5.11.50) on inputs
//! worked through by hand from the specification.

use super::{ColorMap, MAP_SIZE, ceil_log2, get_palette_color_context, palette_cache};
use crate::tables::PALETTE_COLOR_CONTEXT;

#[test]
fn the_cache_merges_above_and_left_without_repeats() {
    let colors = |above: &[u16], left: &[u16]| palette_cache(above, left).colors().to_vec();
    assert_eq!(colors(&[10, 20, 30], &[5, 20, 40]), [5, 10, 20, 30, 40]);
    assert_eq!(colors(&[], &[5, 5, 9]), [5, 9]);
    assert_eq!(colors(&[7, 7], &[7]), [7]);
    assert_eq!(colors(&[], &[]), [] as [u16; 0]);
    let full: Vec<u16> = (0..8).collect();
    let odd: Vec<u16> = (0..8).map(|i| 100 + 2 * i).collect();
    assert_eq!(colors(&full, &odd).len(), 16);
}

fn context(map: &ColorMap, r: usize, c: usize, n: usize) -> (i8, Vec<u8>) {
    let (hash, order) = get_palette_color_context(map, r, c, n);
    (PALETTE_COLOR_CONTEXT[hash], order[..n].to_vec())
}

#[test]
fn neighbours_order_the_colors_and_select_the_context() {
    let mut map: ColorMap = [[0; MAP_SIZE]; MAP_SIZE];
    map[0][1] = 1;
    map[1][0] = 1;
    // Left and above are 1 (2 + 2), above-left is 0 (1): scores 4, 1, 0
    // hash to 4 + 2 = 6.
    assert_eq!(context(&map, 1, 1, 3), (3, vec![1, 0, 2]));
    // Only the left neighbour in the first row: hash 2.
    assert_eq!(context(&map, 0, 2, 2), (0, vec![1, 0]));
    // Only the above neighbour in the first column.
    assert_eq!(context(&map, 1, 0, 4), (0, vec![0, 1, 2, 3]));
    map[0][0] = 2;
    map[0][1] = 2;
    map[1][0] = 2;
    // Every neighbour is 2: score 5 moves 2 first and keeps the rest in
    // order.
    assert_eq!(context(&map, 1, 1, 4), (4, vec![2, 0, 1, 3]));
    map[0][1] = 3;
    // Left 2 and above 3 tie at 2 and above-left 2 adds 1: scores 3, 2.
    assert_eq!(context(&map, 1, 1, 4), (2, vec![2, 3, 0, 1]));
}

#[test]
fn ceil_log2_is_the_specification_s() {
    let got: Vec<u32> = [0, 1, 2, 3, 4, 5, 255, 256, 257].map(ceil_log2).to_vec();
    assert_eq!(got, [0, 0, 1, 2, 2, 3, 8, 8, 9]);
}
