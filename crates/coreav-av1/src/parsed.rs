//! What parsing a superblock leaves for its reconstruction: its blocks, in
//! decoding order, with their transform blocks, coefficients and color
//! index maps. Reconstruction reads this and the frame's block information
//! and no symbol, so the two need not run together.

use crate::tile::Block;

/// The parsed blocks of a superblock.
#[derive(Default)]
pub(crate) struct ParsedSuperblock {
    pub(crate) blocks: Vec<ParsedBlock>,
    /// The transform blocks of all the blocks, in decoding order.
    pub(crate) transforms: Vec<ParsedTransform>,
    /// `ColorMapY` and `ColorMapUV` of the blocks that have palettes, row
    /// after row, each row as long as the block in the plane.
    pub(crate) color_maps: Vec<u8>,
    /// The coefficients: for each transform block the first `eob` in the
    /// order of its scan.
    pub(crate) levels: Vec<i32>,
}

impl ParsedSuperblock {
    pub(crate) fn clear(&mut self) {
        self.blocks.clear();
        self.transforms.clear();
        self.color_maps.clear();
        self.levels.clear();
    }

    /// All of it.
    pub(crate) fn superblock(&self) -> Superblock<'_> {
        Superblock {
            blocks: &self.blocks,
            transforms: &self.transforms,
            color_maps: &self.color_maps,
            levels: &self.levels,
        }
    }
}

/// The records of one superblock. `color_maps` are those of every
/// superblock recorded with it, which its blocks index.
#[derive(Clone, Copy)]
pub(crate) struct Superblock<'a> {
    pub(crate) blocks: &'a [ParsedBlock],
    pub(crate) transforms: &'a [ParsedTransform],
    pub(crate) color_maps: &'a [u8],
    pub(crate) levels: &'a [i32],
}

/// A parsed block.
pub(crate) struct ParsedBlock {
    pub(crate) block: Block,
    /// How many transform blocks it has.
    pub(crate) transforms: usize,
    /// Where `ColorMapY` and `ColorMapUV` start in
    /// [`ParsedSuperblock::color_maps`].
    pub(crate) color_maps: [usize; 2],
}

/// A parsed transform block: the arguments of `transform_block( )`
/// (5.11.35) with its `startX` and `startY`, `eob`, and `PlaneTxType` where
/// `eob` is not 0.
#[derive(Clone, Copy)]
pub(crate) struct ParsedTransform {
    pub(crate) start_x: u32,
    pub(crate) start_y: u32,
    pub(crate) eob: u16,
    pub(crate) plane: u8,
    pub(crate) tx_sz: u8,
    /// `x` and `y`: the position in 4x4 units in the block.
    pub(crate) x: u8,
    pub(crate) y: u8,
    pub(crate) plane_tx_type: u8,
}
