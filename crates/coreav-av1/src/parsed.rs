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
    /// The coefficients of each transform block that are not 0.
    pub(crate) levels: Vec<Level>,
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
    pub(crate) levels: &'a [Level],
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
/// (5.11.35) with its `startX` and `startY`, how many `levels` it has, and
/// `PlaneTxType` where it has any.
#[derive(Clone, Copy)]
pub(crate) struct ParsedTransform {
    pub(crate) start_x: u32,
    pub(crate) start_y: u32,
    pub(crate) levels: u16,
    pub(crate) plane: u8,
    pub(crate) tx_sz: u8,
    /// `x` and `y`: the position in 4x4 units in the block.
    pub(crate) x: u8,
    pub(crate) y: u8,
    pub(crate) plane_tx_type: u8,
}

/// A coefficient of `Quant`: its position, up to 1023, its magnitude, of 20
/// bits (5.11.39), and its sign.
#[derive(Clone, Copy, Default)]
pub(crate) struct Level(u32);

impl Level {
    #[inline]
    pub(crate) fn new(position: usize, magnitude: u32, negative: bool) -> Level {
        debug_assert!(position < 1 << 10 && magnitude < 1 << 20);
        Level((position as u32) << 21 | magnitude << 1 | u32::from(negative))
    }

    #[inline]
    pub(crate) fn position(self) -> usize {
        (self.0 >> 21) as usize
    }

    #[inline]
    pub(crate) fn magnitude(self) -> u32 {
        (self.0 >> 1) & 0xF_FFFF
    }

    #[inline]
    pub(crate) fn is_negative(self) -> bool {
        self.0 & 1 == 1
    }
}
