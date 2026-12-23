//! Decoded state of one 4x4 luma block, packed into 16 bytes.

use super::{Motion, MotionReference};
use coreav_kernels_hevc::{IntraMode, MotionVector};

/// The values of one cell.
#[derive(Clone, Copy)]
pub(super) struct Fields {
    pub(super) mode: Option<IntraMode>,
    pub(super) motion: Option<Motion>,
    pub(super) skipped: bool,
    pub(super) luma_residual: bool,
    /// Depth of the coding unit, at most 3 from a 64x64 tree block to an 8x8 unit.
    pub(super) depth: u8,
    /// One bit per component.
    pub(super) reconstructed: u8,
    /// Luma quantization parameter, -64 to 63.
    pub(super) qp: i8,
    /// Number of the slice from 1 up to [`Cell::MAX_SLICE`], or 0 before the cell is decoded.
    pub(super) slice: u32,
    /// Prediction or transform block edges: bit 0 on the left, bit 1 above.
    pub(super) edges: u8,
    /// Transform block edges, laid out as in `edges`.
    pub(super) transform_edges: u8,
    pub(super) protected: bool,
}

/// All zero before the cell is decoded.
#[derive(Clone, Copy)]
pub(super) struct Cell {
    vectors: [MotionVector; 2],
    bits: u64,
}

#[derive(Clone, Copy)]
struct Field {
    shift: u32,
    width: u32,
}

impl Field {
    const fn after(previous: Self, width: u32) -> Self {
        Self {
            shift: previous.shift + previous.width,
            width,
        }
    }

    const fn mask(self) -> u64 {
        ((1 << self.width) - 1) << self.shift
    }

    const fn of(self, value: u64) -> u64 {
        value << self.shift & self.mask()
    }

    const fn get(self, bits: u64) -> u64 {
        (bits & self.mask()) >> self.shift
    }
}

const SLICE: Field = Field {
    shift: 0,
    width: 21,
};
const RECONSTRUCTED: Field = Field::after(SLICE, 3);
const EDGES: Field = Field::after(RECONSTRUCTED, 2);
const TRANSFORM_EDGES: Field = Field::after(EDGES, 2);
const LUMA_RESIDUAL: Field = Field::after(TRANSFORM_EDGES, 1);
const SKIPPED: Field = Field::after(LUMA_RESIDUAL, 1);
const PROTECTED: Field = Field::after(SKIPPED, 1);
const DEPTH: Field = Field::after(PROTECTED, 2);
/// The intra mode plus one, or zero.
const MODE: Field = Field::after(DEPTH, 6);
const QP: Field = Field::after(MODE, 7);
/// One bit per used reference list.
const LISTS: Field = Field::after(QP, 2);
/// The catalog entry and the list index of each reference, four bits each.
const REFERENCES: Field = Field::after(LISTS, 16);
const _: () = assert!(REFERENCES.shift + REFERENCES.width == u64::BITS);
const _: () = assert!(size_of::<Cell>() == 16);

impl Cell {
    pub(super) const MAX_SLICE: u32 = (1 << SLICE.width) - 1;

    pub(super) const fn empty() -> Self {
        Self {
            vectors: [MotionVector { x: 0, y: 0 }; 2],
            bits: 0,
        }
    }

    pub(super) fn mode(self) -> Option<IntraMode> {
        IntraMode::new((MODE.get(self.bits) as u8).wrapping_sub(1)).ok()
    }

    pub(super) fn motion(self) -> Option<Motion> {
        let references = REFERENCES.get(self.bits);
        let [first, second] = self.vectors;
        let first = MotionReference {
            reference: references as u8 & 15,
            index: (references >> 4) as u8 & 15,
            vector: first,
        };
        let second = MotionReference {
            reference: (references >> 8) as u8 & 15,
            index: (references >> 12) as u8,
            vector: second,
        };
        match LISTS.get(self.bits) {
            0 => None,
            1 => Some(Motion::L0(first)),
            2 => Some(Motion::L1(second)),
            _ => Some(Motion::Bi([first, second])),
        }
    }

    pub(super) const fn skipped(self) -> bool {
        self.bits & SKIPPED.mask() != 0
    }

    pub(super) const fn luma_residual(self) -> bool {
        self.bits & LUMA_RESIDUAL.mask() != 0
    }

    pub(super) const fn depth(self) -> u8 {
        DEPTH.get(self.bits) as u8
    }

    pub(super) const fn reconstructed(self) -> u8 {
        RECONSTRUCTED.get(self.bits) as u8
    }

    pub(super) const fn qp(self) -> i8 {
        (((QP.get(self.bits) as u8) << 1) as i8) >> 1
    }

    pub(super) const fn slice(self) -> u32 {
        SLICE.get(self.bits) as u32
    }

    pub(super) const fn edges(self) -> u8 {
        EDGES.get(self.bits) as u8
    }

    pub(super) const fn transform_edges(self) -> u8 {
        TRANSFORM_EDGES.get(self.bits) as u8
    }

    pub(super) const fn protected(self) -> bool {
        self.bits & PROTECTED.mask() != 0
    }

    /// Whether the cell has a mode, motion or samples.
    pub(super) const fn is_predicted(self) -> bool {
        self.bits & (MODE.mask() | LISTS.mask() | RECONSTRUCTED.mask()) != 0
    }

    /// Adds marks to a cell; marks that are already there stay.
    pub(super) const fn mark(&mut self, marks: Marks) {
        self.bits |= marks.bits();
    }

    /// Takes the motion of `other` and adds its marks to a cell without motion.
    pub(super) const fn predict(&mut self, other: Self) {
        self.vectors = other.vectors;
        self.bits |= other.bits;
    }

    fn set(&mut self, field: Field, value: u64) {
        debug_assert!(value < 1 << field.width);
        self.bits = self.bits & !field.mask() | field.of(value);
    }

    pub(super) fn set_mode(&mut self, mode: Option<IntraMode>) {
        self.set(MODE, mode.map_or(0, |mode| u64::from(mode.number()) + 1));
    }

    pub(super) fn set_motion(&mut self, motion: Option<Motion>) {
        let lists = motion.map_or([None; 2], Motion::lists);
        let (mut used, mut references) = (0, 0);
        for (list, value) in lists.into_iter().enumerate() {
            let Some(value) = value else {
                continue;
            };
            debug_assert!(value.reference < 16 && value.index < 16);
            used |= 1 << list;
            references |= u64::from(value.reference | value.index << 4) << (8 * list);
        }
        self.vectors =
            lists.map(|value| value.map_or(MotionVector { x: 0, y: 0 }, |value| value.vector));
        self.set(LISTS, used);
        self.set(REFERENCES, references);
    }

    pub(super) fn set_qp(&mut self, qp: i8) {
        debug_assert!((-64..64).contains(&qp));
        self.set(QP, u64::from(qp as u8 & 0x7f));
    }

    pub(super) fn set_reconstructed(&mut self, components: u8) {
        self.set(RECONSTRUCTED, u64::from(components));
    }

    pub(super) fn set_protected(&mut self, protected: bool) {
        self.set(PROTECTED, u64::from(protected));
    }

    pub(super) fn set_edges(&mut self, edges: u8) {
        self.set(EDGES, u64::from(edges));
    }
}

/// What the reconstruction of a block adds to its cells.
#[derive(Clone, Copy)]
pub(super) struct Marks {
    pub(super) reconstructed: u8,
    pub(super) luma_residual: bool,
    pub(super) edges: u8,
    pub(super) transform_edges: u8,
}

impl Marks {
    const fn bits(self) -> u64 {
        RECONSTRUCTED.of(self.reconstructed as u64)
            | LUMA_RESIDUAL.of(self.luma_residual as u64)
            | EDGES.of(self.edges as u64)
            | TRANSFORM_EDGES.of(self.transform_edges as u64)
    }
}

#[cfg(test)]
impl Cell {
    pub(super) fn set_slice(&mut self, slice: u32) {
        self.set(SLICE, u64::from(slice));
    }

    pub(super) fn set_depth(&mut self, depth: u8) {
        self.set(DEPTH, u64::from(depth));
    }

    pub(super) fn set_luma_residual(&mut self, coded: bool) {
        self.set(LUMA_RESIDUAL, u64::from(coded));
    }

    pub(super) fn set_transform_edges(&mut self, edges: u8) {
        self.set(TRANSFORM_EDGES, u64::from(edges));
    }
}

impl From<Fields> for Cell {
    fn from(fields: Fields) -> Self {
        let mut cell = Self::empty();
        cell.set_mode(fields.mode);
        cell.set_motion(fields.motion);
        cell.set(SKIPPED, u64::from(fields.skipped));
        cell.set(LUMA_RESIDUAL, u64::from(fields.luma_residual));
        cell.set(DEPTH, u64::from(fields.depth));
        cell.set_reconstructed(fields.reconstructed);
        cell.set_qp(fields.qp);
        cell.set(SLICE, u64::from(fields.slice));
        cell.set_edges(fields.edges);
        cell.set(TRANSFORM_EDGES, u64::from(fields.transform_edges));
        cell.set_protected(fields.protected);
        cell
    }
}
