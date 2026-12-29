#![forbid(unsafe_code)]

use super::*;
use crate::api::REFERENCES;
use crate::motion::{Layout, Part};
use std::num::NonZeroU64;

const SPLIT_SATD: u64 = 64;
const SETTLED_SPLIT_SATD: u64 = 4 * SPLIT_SATD;
const HEXAGON_ROUNDS: usize = 16;
/// The most rounds of the eight-point refinement at each of half- and
/// quarter-sample steps.
const SUBPEL_ROUNDS: usize = 2;
/// The positions one subpel search can score: its starts, the hexagon
/// rounds and their final cross, and the subpel rounds.
#[cfg(test)]
const SEARCH_POSITIONS: usize = 12 + 6 * HEXAGON_ROUNDS + 4 + 2 * SUBPEL_ROUNDS * 8;
const NEAR_DIVISOR: u64 = 8;
const FINALISTS: usize = 2;
/// The second finalist's largest cost, in percent of the least cost, while the
/// best candidate codes no chroma.
const SECOND_FINALIST: u64 = 105;

/// The lists of the two partitions of B mb_type 4 to 21 (Table 7-14), each
/// pair coded as 16x8 and then as 8x16.
const B_PAIRS: [(u8, u8); 9] = [
    (motion::L0, motion::L0),
    (motion::L1, motion::L1),
    (motion::L0, motion::L1),
    (motion::L1, motion::L0),
    (motion::L0, motion::BI),
    (motion::L1, motion::BI),
    (motion::BI, motion::L0),
    (motion::BI, motion::L1),
    (motion::BI, motion::BI),
];

/// A vector as [`Inter`] keeps it. The level's vectors and their differences
/// fit 16 bits; a vector that does not is kept as one that is not
/// [valid](Mv::valid) either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Short([i16; 2]);

impl Short {
    const ZERO: Self = Self([0; 2]);

    #[inline]
    fn of(mv: Mv) -> Self {
        let fit = |v: i32| v.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        Self([fit(mv.x), fit(mv.y)])
    }

    #[inline]
    fn mv(self) -> Mv {
        let [x, y] = self.0;
        Mv {
            x: x.into(),
            y: y.into(),
        }
    }
}

/// A [`Part`] as [`Inter`] keeps it, in 16 bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Kept {
    at: [u8; 2],
    size: [u8; 2],
    mv: Short,
    back: Short,
    lists: u8,
    refs: [u8; 2],
}

impl Kept {
    const NONE: Self = Self {
        at: [0; 2],
        size: [0; 2],
        mv: Short::ZERO,
        back: Short::ZERO,
        lists: motion::L0,
        refs: [0; 2],
    };

    #[inline]
    fn of(part: Part) -> Self {
        Self {
            at: [part.x as u8, part.y as u8],
            size: [part.width as u8, part.height as u8],
            mv: Short::of(part.mv),
            back: Short::of(part.back),
            lists: part.lists,
            refs: part.refs,
        }
    }

    #[inline]
    fn part(&self) -> Part {
        Part {
            x: self.at[0].into(),
            y: self.at[1].into(),
            width: self.size[0].into(),
            height: self.size[1].into(),
            mv: self.mv.mv(),
            back: self.back.mv(),
            lists: self.lists,
            refs: self.refs,
        }
    }
}

/// The prediction of an inter macroblock. In a B slice it is B_Skip or
/// B_Direct_16x16 (`direct`, with the motion of each 8x8 quadrant derived),
/// or one 16x16 partition or two 16x8 or 8x16 partitions, each from list 0,
/// list 1 or both.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Inter {
    pub(super) layout: Layout,
    parts: [Kept; 16],
    pub(super) len: usize,
    differences: [[Short; 16]; 2],
    pub(super) skip: bool,
    pub(super) b: bool,
    pub(super) direct: bool,
}

impl Inter {
    pub(super) fn new(layout: Layout) -> Result<Self> {
        let mut inter = Self {
            layout,
            parts: [Kept::NONE; 16],
            len: 0,
            differences: [[Short::ZERO; 16]; 2],
            skip: false,
            b: false,
            direct: false,
        };
        let parts = &mut inter.parts;
        inter.len = layout.place(|index, part| {
            *parts.get_mut(index).ok_or(Error::Internal)? = Kept::of(part);
            Ok(())
        })?;
        Ok(inter)
    }

    /// The partitions.
    #[inline]
    pub(super) fn iter(&self) -> impl Iterator<Item = Part> {
        self.parts.iter().take(self.len).map(|part| part.part())
    }

    fn first(&self) -> Part {
        self.parts[0].part()
    }

    fn set_first(&mut self, mv: Mv) {
        self.parts[0].mv = Short::of(mv);
    }

    /// A B slice macroblock of `layout` (16x16, 16x8 or 8x16) whose
    /// partitions predict from `lists` with the vectors `mv` and `back`.
    pub(super) fn b(layout: Layout, motion: &[(u8, Mv, Mv)]) -> Result<Self> {
        if matches!(layout, Layout::Sub(_)) {
            return Err(Error::Internal);
        }
        let mut inter = Self::new(layout)?;
        inter.b = true;
        if motion.len() != inter.len {
            return Err(Error::Internal);
        }
        for (part, &(lists, mv, back)) in inter.parts.iter_mut().zip(motion) {
            part.lists = lists;
            part.mv = if lists & motion::L0 != 0 {
                Short::of(mv)
            } else {
                Short::ZERO
            };
            part.back = if lists & motion::L1 != 0 {
                Short::of(back)
            } else {
                Short::ZERO
            };
        }
        Ok(inter)
    }

    /// B_Skip (`skip`) or B_Direct_16x16 with the derived motion `direct`.
    pub(super) fn direct(direct: &motion::Direct, skip: bool) -> Result<Self> {
        let mut inter = Self::new(Layout::Sub([0; 4]))?;
        inter.b = true;
        inter.direct = true;
        inter.skip = skip;
        for (part, &(lists, mv, back)) in inter.parts.iter_mut().zip(&direct.quadrants) {
            part.lists = lists;
            part.mv = Short::of(mv);
            part.back = Short::of(back);
        }
        Ok(inter)
    }

    fn derive(&mut self, border: Border<'_>) -> Result<()> {
        if self.direct {
            return Ok(());
        }
        if self.b && matches!(self.layout, Layout::Sub(_)) {
            return Err(Error::Internal);
        }
        for list in 0..2 {
            let border = Border { list, ..border };
            let mut grid = [None; 16];
            let differences = self.differences.get_mut(list).ok_or(Error::Internal)?;
            for (part, difference) in self.parts.iter().zip(differences.iter_mut()).take(self.len) {
                let part = part.part();
                let used = part.lists >> list & 1 != 0;
                *difference = if used {
                    Short::of(part.vector(list).difference(border.predictor(
                        &grid,
                        part,
                        self.layout,
                    )?)?)
                } else {
                    Short::ZERO
                };
                motion::occupy(
                    &mut grid,
                    part,
                    used.then(|| (part.vector(list), part.reference(list))),
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn motion(&self) -> Result<MotionMb> {
        let mut motion = MotionMb {
            intra: false,
            ..MotionMb::default()
        };
        for part in self.iter() {
            for y in (part.y..part.y + part.height).step_by(4) {
                for x in (part.x..part.x + part.width).step_by(4) {
                    let block = y / 4 * 4 + x / 4;
                    *motion.vectors.get_mut(block).ok_or(Error::Internal)? = part.mv;
                    *motion.back.get_mut(block).ok_or(Error::Internal)? = part.back;
                    *motion.lists.get_mut(block).ok_or(Error::Internal)? = part.lists;
                    for (list, refs) in motion.refs.iter_mut().enumerate() {
                        *refs.get_mut(block).ok_or(Error::Internal)? =
                            if part.lists >> list & 1 != 0 {
                                part.reference(list)
                            } else {
                                0
                            };
                    }
                }
            }
        }
        Ok(motion)
    }

    /// The motion vector differences of `list`, by partition.
    #[inline]
    pub(super) fn differences(&self, list: usize) -> impl Iterator<Item = Mv> {
        self.differences
            .get(list)
            .into_iter()
            .flatten()
            .map(|difference| difference.mv())
    }

    /// The motion vectors that clause A.3.1 counts for the limit on two
    /// consecutive macroblocks: two for each bi-predicted partition, and
    /// eight for a direct macroblock, whose four quadrants may each be
    /// bi-predicted.
    pub(super) fn vectors(&self) -> usize {
        if self.direct {
            return 8;
        }
        self.parts
            .iter()
            .take(self.len)
            .map(|part| part.lists.count_ones() as usize)
            .sum()
    }

    /// mb_type of a B slice macroblock (Table 7-14).
    pub(super) fn b_type(&self) -> Result<u32> {
        if self.direct {
            return Ok(0);
        }
        let [first, second] = [0, 1].map(|index| self.parts.get(index).map(|part| part.lists));
        let vertical = match self.layout {
            Layout::Whole => {
                return match first {
                    Some(motion::L0) => Ok(1),
                    Some(motion::L1) => Ok(2),
                    Some(motion::BI) => Ok(3),
                    _ => Err(Error::Internal),
                };
            }
            Layout::Horizontal => 0,
            Layout::Vertical => 1,
            Layout::Sub(_) => return Err(Error::Internal),
        };
        let pair = first.zip(second).ok_or(Error::Internal)?;
        let index = B_PAIRS
            .iter()
            .position(|&lists| lists == pair)
            .ok_or(Error::Internal)?;
        u32::try_from(4 + 2 * index + vertical).map_err(|_| Error::Internal)
    }

    /// ref_idx_lX of each partition that predicts from `list`, as te(v)
    /// with `active` entries in the list (clause 9.1.2).
    fn reference_indices(&self, w: &mut impl Sink, list: usize, active: u8) -> Result<()> {
        if active < 2 {
            return Ok(());
        }
        for part in self.partitions() {
            if part.lists >> list & 1 == 0 {
                continue;
            }
            let index = part.reference(list);
            if active == 2 {
                w.flag(index == 0)?;
            } else {
                w.ue(u32::from(index))?;
            }
        }
        Ok(())
    }

    /// Whether transform_size_8x8_flag may follow the coded block pattern:
    /// no partition is smaller than 8x8 (clause 7.3.5).
    pub(super) fn sizes_transform(&self) -> bool {
        !matches!(self.layout, Layout::Sub(shapes) if shapes != [0; 4])
    }

    /// The first part of each macroblock partition, which holds the
    /// partition's reference indices.
    pub(super) fn partitions(&self) -> impl Iterator<Item = Part> {
        let sub = matches!(self.layout, Layout::Sub(_));
        self.iter()
            .filter(move |part| !sub || (part.x % 8 == 0 && part.y % 8 == 0))
    }

    pub(super) fn syntax(&self, w: &mut impl Sink, active: [u8; 2]) -> Result<()> {
        if self.b {
            w.ue(self.b_type()?)?;
            if self.direct {
                return Ok(());
            }
            for (list, &active) in active.iter().enumerate() {
                self.reference_indices(w, list, active)?;
            }
            for list in 0..2 {
                for (part, d) in self.iter().zip(self.differences(list)) {
                    if part.lists >> list & 1 != 0 {
                        d.write(w)?;
                    }
                }
            }
            return Ok(());
        }
        w.ue(self.layout.code())?;
        if let Layout::Sub(shapes) = self.layout {
            for shape in shapes {
                w.ue(u32::from(shape))?;
            }
        }
        self.reference_indices(w, 0, active[0])?;
        for d in self.differences(0).take(self.len) {
            d.write(w)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pattern {
    Hexagon,
    Refine,
}

struct Plan {
    inter: Inter,
    rank: u64,
    cost: u64,
    luma: Tile,
}

/// What an exact evaluation takes instead of working it out again: the
/// luma prediction, the Cb and Cr predictions when known, and whether the
/// macroblock's vector differences are already derived.
#[derive(Clone, Copy)]
struct Known<'a> {
    luma: &'a Tile,
    chroma: Option<&'a [Tile; 2]>,
    derived: bool,
}

impl Inter {
    fn covering(&self, at: Part) -> Option<Part> {
        self.iter()
            .find(|p| (p.x..p.x + p.width).contains(&at.x) && (p.y..p.y + p.height).contains(&at.y))
    }
}

fn mb_list(mb: &MotionMb, list: usize) -> &[Mv; 16] {
    if list == 0 { &mb.vectors } else { &mb.back }
}

/// The reference pictures of list 0 and list 1, by reference index.
pub(super) type Refs<'a> = [&'a [&'a Reference]; 2];

/// Predicts `part` of the macroblock at (`mx`, `my`) into `tile` from the
/// lists it uses, averaging the two predictions of a bi-predicted part
/// (Equation 8-273).
pub(super) fn predict(
    refs: Refs<'_>,
    tile: &mut Tile,
    part: Part,
    mx: usize,
    my: usize,
    component: usize,
) -> Result<()> {
    let reference = |list: usize| -> Result<&Reference> {
        refs.get(list)
            .and_then(|pictures| pictures.get(usize::from(*part.refs.get(list)?)))
            .copied()
            .ok_or(Error::Internal)
    };
    match part.lists {
        motion::L0 => predict_one(reference(0)?, tile, part, part.mv, (mx, my), component),
        motion::L1 => predict_one(reference(1)?, tile, part, part.back, (mx, my), component),
        motion::BI => {
            predict_one(reference(0)?, tile, part, part.mv, (mx, my), component)?;
            let mut back = Tile::empty();
            predict_one(
                reference(1)?,
                &mut back,
                part,
                part.back,
                (mx, my),
                component,
            )?;
            let area = if component == 0 {
                part
            } else {
                Part {
                    x: part.x / 2,
                    y: part.y / 2,
                    width: part.width / 2,
                    height: part.height / 2,
                    ..part
                }
            };
            average(tile, &back, area)
        }
        _ => Err(Error::Internal),
    }
}

/// Predicts every partition of `inter` into `luma` and `chroma` when given.
/// A direct macroblock whose quadrants share one motion is predicted as one
/// 16x16 part, which gives the same samples.
pub(super) fn predict_inter(
    refs: Refs<'_>,
    inter: &Inter,
    mut luma: Option<&mut Tile>,
    mut chroma: Option<&mut [Tile; 2]>,
    (mx, my): (usize, usize),
) -> Result<()> {
    let parts = inter.parts.get(..inter.len).ok_or(Error::Internal)?;
    let whole;
    let parts = match parts {
        [first, rest @ ..]
            if inter.direct
                && rest
                    .iter()
                    .all(|p| (p.lists, p.mv, p.back) == (first.lists, first.mv, first.back)) =>
        {
            whole = [Kept {
                at: [0; 2],
                size: [16; 2],
                ..*first
            }];
            &whole[..]
        }
        _ => parts,
    };
    for part in parts {
        let part = part.part();
        if let Some(luma) = luma.as_deref_mut() {
            predict(refs, luma, part, mx, my, 0)?;
        }
        if let Some(chroma) = chroma.as_deref_mut() {
            for (c, tile) in chroma.iter_mut().enumerate() {
                predict(refs, tile, part, mx, my, c + 1)?;
            }
        }
    }
    Ok(())
}

/// Replaces the samples of `out` in the area of `part` by their rounded
/// average with those of `other` (Equation 8-273).
fn average(out: &mut Tile, other: &Tile, part: Part) -> Result<()> {
    if part.width >= 4 {
        let own = out.clone();
        let at = Tile::at(part.x, part.y);
        return crate::kernels::average_rows(
            out.0.get_mut(at..).ok_or(Error::Internal)?,
            STRIDE,
            [&own.0, &other.0].map(|tile| tile.get(at..).unwrap_or_default()),
            STRIDE,
            (part.width, part.height),
        );
    }
    for row in part.y..part.y + part.height {
        let at = Tile::at(part.x, row);
        let out = out.0.get_mut(at..at + part.width).ok_or(Error::Internal)?;
        let other = other.0.get(at..at + part.width).ok_or(Error::Internal)?;
        for (out, &other) in out.iter_mut().zip(other) {
            *out = crate::kernels::average(*out, other);
        }
    }
    Ok(())
}

/// Copies the luma samples of `from` in the area of `part` into `to`.
fn copy_part(to: &mut Tile, from: &Tile, part: Part) -> Result<()> {
    to.copy_area(from, part.x, part.y, (part.width, part.height))
}

/// The SATD of the luma samples of `tile` in the area of `part`, in squares
/// of its shorter side.
fn area_satd(tile: &Tile, source: &Tile, part: Part) -> Result<u64> {
    let side = part.width.min(part.height);
    let mut satd = 0;
    for y in (part.y..part.y + part.height).step_by(side) {
        for x in (part.x..part.x + part.width).step_by(side) {
            satd += tile.satd(source, x, y, side)?;
        }
    }
    Ok(satd)
}

/// Predicts the area of `part` from `reference` with the vector `mv`.
pub(super) fn predict_one(
    reference: &Reference,
    tile: &mut Tile,
    part: Part,
    mv: Mv,
    (mx, my): (usize, usize),
    component: usize,
) -> Result<()> {
    if component == 0 {
        let samples = reference.luma((mx * 16 + part.x, my * 16 + part.y), mv)?;
        let out = tile
            .0
            .get_mut(Tile::at(part.x, part.y)..)
            .ok_or(Error::Internal)?;
        let shape = (part.width, part.height);
        return crate::kernels::average_rows(out, STRIDE, samples, reference.luma_stride(), shape);
    }
    let (x, y) = (part.x / 2, part.y / 2);
    let (width, height) = (part.width / 2, part.height / 2);
    let (src, xf, yf) =
        reference.chroma(component - 1, (mx * 8 + x, my * 8 + y), (width, height), mv)?;
    let dst = BlockMut::new(&mut tile.0, Tile::at(x, y), STRIDE, width, height)
        .map_err(|_| Error::Internal)?;
    crate::kernels::pixels().chroma_mc(dst, src, xf, yf);
    Ok(())
}

/// The motion search and inter candidates of one macroblock. Motion is
/// searched in the picture at `index` of list `list`.
#[derive(Clone, Copy)]
pub(super) struct Search<'a> {
    pub(super) lists: Refs<'a>,
    pub(super) list: usize,
    pub(super) index: u8,
    pub(super) decision: &'a Decision<'a>,
    pub(super) border: Border<'a>,
    pub(super) mx: usize,
    pub(super) my: usize,
    pub(super) previous: u8,
    pub(super) colocated: Option<&'a MotionMb>,
    pub(super) hint: Option<&'a MotionMb>,
    /// The distance in output order from each list 0 picture.
    pub(super) distances: [u32; REFERENCES],
}

impl<'a> Search<'a> {
    /// The picture motion is searched in.
    fn reference(&self) -> Result<&'a Reference> {
        self.lists
            .get(self.list)
            .and_then(|pictures| pictures.get(usize::from(self.index)))
            .copied()
            .ok_or(Error::Internal)
    }
}

type Ranked = (u64, u32, Mv);

/// A probed vector as one integer: the complement of its score, its vector
/// rate and the vector, from the most significant bits down. Integers compare
/// in the reverse order of the tuples of the three, and no vector is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Probed(NonZeroU64);

impl Probed {
    fn from_key(key: u64) -> Option<Self> {
        NonZeroU64::new(key).map(Self)
    }

    const VECTOR: u32 = 26;
    const RATE: u32 = 19;
    const SCORE: u32 = 19;

    fn new(score: u64, rate: u32, mv: Mv) -> Result<Self> {
        if score >= (1 << Self::SCORE) - 1 || rate >> Self::RATE != 0 || !mv.valid() {
            return Err(Error::Internal);
        }
        let key = (score << Self::RATE | u64::from(rate)) << Self::VECTOR | Self::vector(mv);
        NonZeroU64::new(!key).map(Self).ok_or(Error::Internal)
    }

    /// This vector with `sad` added to its score.
    #[cfg(test)]
    fn plus(self, sad: u64) -> Result<Self> {
        if sad >= self.score() ^ ((1 << Self::SCORE) - 1) {
            return Err(Error::Internal);
        }
        NonZeroU64::new(self.0.get() - (sad << (Self::RATE + Self::VECTOR)))
            .map(Self)
            .ok_or(Error::Internal)
    }

    fn vector(mv: Mv) -> u64 {
        u64::from((mv.x + 8192) as u32) << 12 | u64::from((mv.y + 2048) as u32)
    }

    #[cfg(test)]
    fn key(held: Option<Self>) -> u64 {
        held.map_or(0, |held| held.0.get())
    }

    /// The better of two vectors.
    #[cfg(test)]
    fn best(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        NonZeroU64::new(Self::key(a).max(Self::key(b))).map(Self)
    }

    /// The worse of two vectors, or none when either is missing.
    #[cfg(test)]
    fn worst(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        NonZeroU64::new(Self::key(a).min(Self::key(b))).map(Self)
    }

    fn score(self) -> u64 {
        !self.0.get() >> (Self::RATE + Self::VECTOR)
    }

    fn rate(self) -> u32 {
        (!self.0.get() >> Self::VECTOR) as u32 & ((1 << Self::RATE) - 1)
    }

    fn mv(self) -> Mv {
        let key = !self.0.get();
        Mv {
            x: (key >> 12 & 0x3fff) as i32 - 8192,
            y: (key & 0xfff) as i32 - 2048,
        }
    }

    fn is(self, mv: Mv) -> bool {
        !self.0.get() & ((1 << Self::VECTOR) - 1) == Self::vector(mv)
    }
}

pub(super) struct Motions {
    /// The luma predictions of the last two rescored vectors; `kept` holds
    /// the best of the last [`Search::compact`].
    predicted: [Tile; 2],
    kept: usize,
    /// The prediction of B_Skip and B_Direct_16x16, or of P_Skip and the
    /// P_L0_16x16 with the same vector, in luma then Cb and Cr.
    skip: (Tile, [Tile; 2]),
}

impl Motions {
    pub(super) fn new() -> Self {
        Self {
            predicted: [Tile::empty(), Tile::empty()],
            kept: 0,
            skip: (Tile::empty(), [Tile::empty(), Tile::empty()]),
        }
    }

    /// The luma prediction of the vector the last [`Search::compact`] gave.
    fn prediction(&self) -> Result<&Tile> {
        self.predicted.get(self.kept).ok_or(Error::Internal)
    }
}

/// Every vector a search has scored, and the best four of them: the reference
/// [`Best`] is tested against.
#[cfg(test)]
struct Table {
    seen: [Option<Probed>; SEARCH_POSITIONS],
    len: usize,
    index: [(u32, u8); 256],
    stamp: u32,
    ranked: [Option<Probed>; 4],
    integer: Option<Probed>,
    /// The highest score that can still enter `ranked` or `integer`.
    limit: u64,
}

#[cfg(test)]
impl Table {
    fn new() -> Self {
        Self {
            seen: [None; SEARCH_POSITIONS],
            len: 0,
            index: [(0, 0); 256],
            stamp: 1,
            ranked: [None; 4],
            integer: None,
            limit: u64::MAX,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.index = [(0, 0); 256];
            self.stamp = 1;
        }
        self.ranked = [None; 4];
        self.integer = None;
        self.limit = u64::MAX;
    }

    fn slot(mv: Mv) -> usize {
        let key = (mv.x as u32).wrapping_mul(0x9e37_79b1) ^ (mv.y as u32).wrapping_mul(0x85eb_ca77);
        (key >> 24) as usize
    }

    fn find(&self, mv: Mv) -> Result<Option<Probed>> {
        let mut slot = Self::slot(mv);
        loop {
            let &(stamp, at) = self.index.get(slot).ok_or(Error::Internal)?;
            if stamp != self.stamp {
                return Ok(None);
            }
            let value = self
                .seen
                .get(usize::from(at))
                .copied()
                .flatten()
                .ok_or(Error::Internal)?;
            if value.is(mv) {
                return Ok(Some(value));
            }
            slot = (slot + 1) % self.index.len();
        }
    }

    fn insert(&mut self, value: Probed) -> Result<()> {
        *self.seen.get_mut(self.len).ok_or(Error::Internal)? = Some(value);
        let mv = value.mv();
        let mut slot = Self::slot(mv);
        while self.index.get(slot).ok_or(Error::Internal)?.0 == self.stamp {
            slot = (slot + 1) % self.index.len();
        }
        *self.index.get_mut(slot).ok_or(Error::Internal)? = (
            self.stamp,
            u8::try_from(self.len).map_err(|_| Error::Internal)?,
        );
        self.len += 1;
        if (mv.x | mv.y) & 3 == 0 {
            self.integer = Probed::best(self.integer, Some(value));
        }
        let mut next = Some(value);
        for held in &mut self.ranked {
            let worse = Probed::worst(*held, next);
            *held = Probed::best(*held, next);
            next = worse;
        }
        let [.., fourth] = self.ranked;
        self.limit = Probed::worst(fourth, self.integer).map_or(u64::MAX, Probed::score);
        Ok(())
    }

    fn finalists(&self, predictor: Mv) -> Result<[Option<Mv>; 6]> {
        let mut finalists = [None; 6];
        let mut len = 0;
        for mv in self
            .ranked
            .iter()
            .flatten()
            .map(|value| value.mv())
            .chain([Mv::default(), predictor])
        {
            if finalists.contains(&Some(mv))
                || !self
                    .seen
                    .get(..self.len)
                    .ok_or(Error::Internal)?
                    .iter()
                    .flatten()
                    .any(|value| value.is(mv))
            {
                continue;
            }
            *finalists.get_mut(len).ok_or(Error::Internal)? = Some(mv);
            len += 1;
        }
        Ok(finalists)
    }
}

/// What the probes of one partition's search share.
struct Probing<'a> {
    part: Part,
    predictor: Mv,
    source: &'a [u8],
    offsets: super::frame::LumaOffsets<'a>,
    planes: &'a [u8],
    stride: usize,
    rates: cabac::MotionRates<'a>,
    weight: u64,
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    kernels: Option<crate::simd::Probes<'a>>,
}

/// The best vectors of one search, as keys of [`Probed`], 0 where missing.
#[derive(Default)]
struct Best {
    ranked: [u64; 2],
    integer: u64,
}

impl Best {
    /// Ranks a vector. One already ranked changes nothing.
    fn rank(&mut self, key: u64) {
        let [first, second] = self.ranked;
        self.ranked = [
            first.max(key),
            if key < first {
                second.max(key)
            } else if key > first {
                first
            } else {
                second
            },
        ];
    }

    fn integer(&self) -> Result<Mv> {
        Probed::from_key(self.integer)
            .map(Probed::mv)
            .ok_or(Error::Internal)
    }
}

/// Points of a search pattern in its step, four to a batch: their columns and
/// their rows.
type Batch = [[i32; 4]; 2];

const HEXAGON: [Batch; 2] = [
    [[2, -2, 1, -1], [0, 0, 2, 2]],
    [[1, -1, 1, -1], [-2, -2, -2, -2]],
];
/// The points of [`HEXAGON`] not scored before a move in quarter samples.
const HEXAGON_NEXT: [((i32, i32), [Batch; 1]); 6] = [
    ((8, 0), [[[2, 1, 1, 2], [0, 2, -2, 0]]]),
    ((-8, 0), [[[-2, -1, -1, -2], [0, 2, -2, 0]]]),
    ((4, 8), [[[2, 1, -1, 2], [0, 2, 2, 0]]]),
    ((-4, 8), [[[-2, 1, -1, -2], [0, 2, 2, 0]]]),
    ((4, -8), [[[2, 1, -1, 2], [0, -2, -2, 0]]]),
    ((-4, -8), [[[-2, 1, -1, -2], [0, -2, -2, 0]]]),
];
const CROSS: [Batch; 1] = [[[1, -1, 0, 0], [0, 0, 1, -1]]];
const SQUARE: [Batch; 2] = [
    [[1, -1, 0, 0], [0, 0, 1, -1]],
    [[1, -1, 1, -1], [1, 1, -1, -1]],
];
/// The points of [`SQUARE`] not scored before a move, by its row and column.
const SQUARE_NEXT: [&[Batch]; 9] = [
    &[[[-1, 0, 1, -1], [-1, -1, -1, 0]], [[-1; 4], [1; 4]]],
    &[[[-1, 0, 1, 0], [-1, -1, -1, -1]]],
    &[[[-1, 0, 1, 1], [-1, -1, -1, 0]], [[1; 4], [1; 4]]],
    &[[[-1, -1, -1, -1], [-1, 0, 1, 0]]],
    &[],
    &[[[1, 1, 1, 1], [-1, 0, 1, 0]]],
    &[[[-1, 0, 1, -1], [1, 1, 1, 0]], [[-1; 4], [-1; 4]]],
    &[[[-1, 0, 1, 0], [1, 1, 1, 1]]],
    &[[[-1, 0, 1, 1], [1, 1, 1, 0]], [[1; 4], [-1; 4]]],
];

impl Probing<'_> {
    /// The keys of four vectors, 0 for a vector outside the range of the level.
    fn keys(&self, mvs: [Mv; 4]) -> Result<[u64; 4]> {
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if let Some(kernels) = &self.kernels
            && let Some(keys) = kernels.keys([mvs.map(|mv| mv.x), mvs.map(|mv| mv.y)])
        {
            #[cfg(test)]
            tests::PROBES.with(|count| count.set(count.get() + 4));
            return Ok(keys);
        }
        let offsets = mvs.map(|mv| self.offsets.of(mv));
        let shape = (self.part.width, self.part.height);
        let plane = |offset: usize| self.planes.get(offset..).ok_or(Error::Internal);
        let [a, b, c, d] = offsets;
        let sads = if offsets.iter().any(|[a, b]| a != b) {
            let pair = |[a, b]: [usize; 2]| Ok([plane(a)?, plane(b)?]);
            let blocks = [pair(a)?, pair(b)?, pair(c)?, pair(d)?];
            crate::kernels::sad_x4_avg(self.source, STRIDE, blocks, self.stride, shape)?
        } else {
            let blocks = [plane(a[0])?, plane(b[0])?, plane(c[0])?, plane(d[0])?];
            crate::kernels::sad_x4(self.source, STRIDE, blocks, self.stride, shape)?
        };
        let mut keys = [0; 4];
        for ((key, sad), mv) in keys.iter_mut().zip(sads).zip(mvs) {
            if let Ok(difference) = mv.difference(self.predictor) {
                #[cfg(test)]
                tests::PROBES.with(|count| count.set(count.get() + 1));
                let bits = self.rates.rate(difference.x, difference.y);
                let score = sad + satd_rate(self.weight, bits);
                *key = Probed::new(score, bits, mv)?.0.get();
            }
        }
        Ok(keys)
    }

    /// Scores the vectors a search starts from, the predictor first, and
    /// gives the predictor's key.
    fn starts(&self, mvs: &[Mv], best: &mut Best) -> Result<u64> {
        let mut predicted = None;
        for held in mvs.chunks(4) {
            let first = *held.first().ok_or(Error::Internal)?;
            let mvs = std::array::from_fn(|i| held.get(i).copied().unwrap_or(first));
            let keys = self.keys(mvs)?;
            predicted.get_or_insert(keys[0]);
            for (mv, key) in mvs.into_iter().zip(keys) {
                best.rank(key);
                if (mv.x | mv.y) & 3 == 0 {
                    best.integer = best.integer.max(key);
                }
            }
        }
        predicted.ok_or(Error::Internal)
    }

    /// Scores the points of `batches` around `origin`, `step` quarter samples
    /// apart, and gives the best key.
    fn ring(&self, origin: Mv, step: i32, batches: &[Batch], best: &mut Best) -> Result<u64> {
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if let Some(kernels) = &self.kernels
            && let Some(most) = kernels.ring([origin.x, origin.y], step, batches, &mut best.ranked)
        {
            #[cfg(test)]
            tests::PROBES.with(|count| count.set(count.get() + 4 * batches.len()));
            return Ok(most);
        }
        let mut most = 0;
        for [columns, rows] in batches {
            let mut mvs = [origin; 4];
            for ((mv, x), y) in mvs.iter_mut().zip(columns).zip(rows) {
                mv.x += x * step;
                mv.y += y * step;
            }
            for key in self.keys(mvs)? {
                best.rank(key);
                most = most.max(key);
            }
        }
        Ok(most)
    }
}

/// Scores the vectors of `mvs` that `motions` has not seen by SAD and
/// vector rate, and keeps those within its limit. Gives the least of the
/// scores `motions` holds for `mvs` afterwards. `distinct` says no vector
/// is twice in `mvs`.
#[cfg(test)]
fn probe(
    at: &Probing<'_>,
    mvs: &[Mv],
    distinct: bool,
    motions: &mut Table,
) -> Result<Option<Probed>> {
    let limit = motions.limit;
    let mut entries: [Option<Probed>; 12] = [None; 12];
    let mut offsets = [[0; 2]; 12];
    let mut sads = [0; 12];
    let mut kinds = [[0u8; 12]; 2];
    let mut lens = [0; 2];
    let mut len = 0;
    let mut least = None;
    for &mv in mvs {
        #[cfg(test)]
        tests::PROBES.with(|count| count.set(count.get() + 1));
        let difference = match mv.difference(at.predictor) {
            Ok(difference) => difference,
            Err(Error::Syntax) => continue,
            Err(e) => return Err(e),
        };
        if !distinct && entries.iter().flatten().any(|entry| entry.is(mv)) {
            continue;
        }
        if let Some(seen) = motions.find(mv)? {
            least = Probed::best(least, Some(seen));
            continue;
        }
        let bits = at.rates.rate(difference.x, difference.y);
        let rate = satd_rate(at.weight, bits);
        if rate > limit {
            continue;
        }
        *entries.get_mut(len).ok_or(Error::Internal)? = Some(Probed::new(rate, bits, mv)?);
        *offsets.get_mut(len).ok_or(Error::Internal)? = at.offsets.of(mv);
        let kind = usize::from((mv.x | mv.y) & 1 != 0);
        let count = lens.get_mut(kind).ok_or(Error::Internal)?;
        *kinds
            .get_mut(kind)
            .and_then(|kind| kind.get_mut(*count))
            .ok_or(Error::Internal)? = len as u8;
        *count += 1;
        len += 1;
    }
    let [single, averaged] = &kinds;
    let [singles, averages] = lens;
    let shape = (at.part.width, at.part.height);
    let plane = |offset: usize| at.planes.get(offset..).ok_or(Error::Internal);
    let mut score = |batch: &[u8], averaged: bool| -> Result<()> {
        let mut held = [[0; 2]; 4];
        let first = usize::from(*batch.first().ok_or(Error::Internal)?);
        for (i, held) in held.iter_mut().enumerate() {
            let index = batch.get(i).map_or(first, |&index| usize::from(index));
            *held = *offsets.get(index).ok_or(Error::Internal)?;
        }
        let [a, b, c, d] = held;
        let totals = if averaged {
            let pair = |[a, b]: [usize; 2]| Ok([plane(a)?, plane(b)?]);
            let blocks = [pair(a)?, pair(b)?, pair(c)?, pair(d)?];
            crate::kernels::sad_x4_avg(at.source, STRIDE, blocks, at.stride, shape)?
        } else {
            let blocks = [plane(a[0])?, plane(b[0])?, plane(c[0])?, plane(d[0])?];
            crate::kernels::sad_x4(at.source, STRIDE, blocks, at.stride, shape)?
        };
        for (&index, &total) in batch.iter().zip(&totals) {
            *sads.get_mut(usize::from(index)).ok_or(Error::Internal)? = total;
        }
        Ok(())
    };
    for batch in single.get(..singles).ok_or(Error::Internal)?.chunks(4) {
        score(batch, false)?;
    }
    for batch in averaged.get(..averages).ok_or(Error::Internal)?.chunks(4) {
        score(batch, true)?;
    }
    for (entry, &sad) in entries.iter().flatten().zip(&sads) {
        let value = entry.plus(sad)?;
        if value.score() <= motions.limit {
            motions.insert(value)?;
            least = Probed::best(least, Some(value));
        }
    }
    Ok(least)
}

#[cfg(test)]
struct Prepared {
    luma: Luma,
    chroma: [Tile; 2],
    sums: [[i32; 4]; 2],
    levels: [[[i32; 16]; 4]; 2],
}

#[cfg(test)]
fn overlaps(part: Part, x: usize, y: usize, size: usize) -> bool {
    x < part.x + part.width && x + size > part.x && y < part.y + part.height && y + size > part.y
}

impl Search<'_> {
    #[cfg(test)]
    fn probe(&self, part: Part, mvs: &[Mv], predictor: Mv, motions: &mut Table) -> Result<()> {
        probe(&self.probing(part, predictor)?, mvs, false, motions).map(|_| ())
    }

    fn probing(&self, part: Part, predictor: Mv) -> Result<Probing<'_>> {
        let reference = self.reference()?;
        let source = self
            .decision
            .source
            .0
            .get(Tile::at(part.x, part.y)..)
            .ok_or(Error::Internal)?;
        let offsets = reference.luma_offsets((self.mx * 16 + part.x, self.my * 16 + part.y));
        let (planes, stride) = (reference.luma_planes(), reference.luma_stride());
        let rates = self
            .decision
            .contexts
            .motion_rates(self.motion_increments(part));
        let weight = self.motion_weight()?;
        Ok(Probing {
            #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
            kernels: crate::kernels::arithmetic()
                .zip(rates.rows())
                .and_then(|(simd, rates)| {
                    simd.probes(crate::simd::Area {
                        source,
                        source_stride: STRIDE,
                        planes,
                        stride,
                        shape: (part.width, part.height),
                        starts: offsets.quarter,
                        origin: offsets.origin,
                        last: offsets.last,
                        predictor: [predictor.x, predictor.y],
                        rates,
                        weight,
                    })
                }),
            part,
            predictor,
            source,
            offsets,
            planes,
            stride,
            rates,
            weight,
        })
    }

    /// The ctxIdxInc of the first bins of the motion vector difference of
    /// `part`.
    fn motion_increments(&self, part: Part) -> [usize; 2] {
        cabac::motion_increments(
            self.decision.context.cabac(),
            part.y / 4 * 4 + part.x / 4,
            self.list,
        )
    }

    /// The reference pictures of list 0 and list 1.
    fn refs(&self) -> Refs<'_> {
        self.lists
    }

    /// The CABAC rate of the motion vector difference of `part`.
    #[cfg(test)]
    fn motion_rate(&self, part: Part, difference: Mv) -> u32 {
        self.decision
            .contexts
            .motion_rate(self.motion_increments(part), difference.x, difference.y)
    }

    /// `mv`, a vector from the first list 0 picture, scaled to the distance
    /// of the picture at `index`.
    fn scaled(&self, mv: Mv, index: u8) -> Mv {
        let at = |i: usize| i64::from(self.distances.get(i).copied().unwrap_or(1).max(1));
        let (to, from) = (at(usize::from(index)), at(0));
        let scale = |v: i32| i32::try_from(i64::from(v) * to / from).unwrap_or(0);
        Mv {
            x: scale(mv.x),
            y: scale(mv.y),
        }
    }

    /// The CABAC rate of ref_idx_l0 `index` of `part`, with the context of
    /// its first bin read from the neighbouring macroblocks alone.
    fn reference_rate(&self, part: Part, index: u8) -> u32 {
        let active = self.lists.first().map_or(0, |list| list.len());
        if active < 2 {
            return 0;
        }
        cabac::reference_rate(
            self.decision.contexts,
            self.decision.context.cabac(),
            part.y / 4 * 4 + part.x / 4,
            index,
        )
    }

    fn motion_weight(&self) -> Result<u64> {
        let weight = t::absolute_rate_weight(self.decision.qp)?;
        Ok(if self.decision.shifted {
            weight * SHIFTED_MOTION_WEIGHT
        } else {
            weight
        })
    }

    fn motion_cost(&self, rate: u32) -> Result<u64> {
        Ok(satd_rate(self.motion_weight()?, rate))
    }

    /// The CABAC rate of the macroblock type, sub-macroblock types and motion
    /// vector differences of `inter`.
    fn header_rate(&self, inter: &Inter) -> Result<u32> {
        let mut estimate = self.decision.contexts.estimate();
        estimate.inter(
            inter,
            self.decision.context.cabac(),
            &mut cabac::Mb::default(),
        )?;
        Ok(estimate.rate)
    }

    #[cfg(test)]
    fn score(
        &self,
        part: Part,
        mv: Mv,
        predictor: Mv,
        motions: &mut Table,
    ) -> Result<Option<Ranked>> {
        self.probe(part, &[mv], predictor, motions)?;
        Ok(motions
            .find(mv)?
            .map(|value| (value.score(), value.rate(), value.mv())))
    }

    #[cfg(test)]
    fn motions(&self, part: Part, predictor: Mv) -> Result<Table> {
        let mut motions = Table::new();
        self.score(part, Mv::default(), predictor, &mut motions)?;
        self.score(part, predictor, predictor, &mut motions)?;
        self.score(
            part,
            Mv {
                x: (predictor.x + 2).div_euclid(4) * 4,
                y: (predictor.y + 2).div_euclid(4) * 4,
            },
            predictor,
            &mut motions,
        )?;
        for step in [64, 32, 16, 8, 4] {
            for _ in 0..2 {
                let centre = motions.integer.ok_or(Error::Internal)?.mv();
                for dx in [-step, 0, step] {
                    for dy in [-step, 0, step] {
                        let mv = Mv {
                            x: centre.x + dx,
                            y: centre.y + dy,
                        };
                        if (dx != 0 || dy != 0)
                            && (-64..=64).contains(&mv.x)
                            && (-64..=64).contains(&mv.y)
                        {
                            self.score(part, mv, predictor, &mut motions)?;
                        }
                    }
                }
                if motions.integer.ok_or(Error::Internal)?.mv() == centre {
                    break;
                }
            }
        }
        let centre = motions.integer.ok_or(Error::Internal)?;
        let mut centre = (centre.score(), centre.rate(), centre.mv());
        for step in [2, 1] {
            let origin = centre.2;
            for dx in [-step, 0, step] {
                for dy in [-step, 0, step] {
                    if dx != 0 || dy != 0 {
                        if let Some(value) = self.score(
                            part,
                            Mv {
                                x: origin.x + dx,
                                y: origin.y + dy,
                            },
                            predictor,
                            &mut motions,
                        )? {
                            centre = centre.min(value);
                        }
                    }
                }
            }
        }
        Ok(motions)
    }

    #[cfg(test)]
    fn prepare(&self, base: &Inter, index: usize) -> Result<Prepared> {
        let changed = base.parts.get(index).ok_or(Error::Internal)?.part();
        let mut prepared = Prepared {
            luma: Luma {
                eight: false,
                mode: None,
                modes: [2; 16],
                levels: [[0; 16]; 16],
                dc: [0; 16],
                tile: Tile::empty(),
            },
            chroma: [Tile::empty(), Tile::empty()],
            sums: [[0; 4]; 2],
            levels: [[[0; 16]; 4]; 2],
        };
        for (i, part) in base.iter().enumerate() {
            if i == index {
                continue;
            }
            predict(
                self.refs(),
                &mut prepared.luma.tile,
                part,
                self.mx,
                self.my,
                0,
            )?;
            for (c, tile) in prepared.chroma.iter_mut().enumerate() {
                predict(self.refs(), tile, part, self.mx, self.my, c + 1)?;
            }
        }
        let quant = t::Quant::of(self.decision.qp)?;
        for (k, levels) in prepared.luma.levels.iter_mut().enumerate() {
            let (x, y) = xy(k);
            if !overlaps(changed, x, y, 4) {
                *levels = prepared.luma.tile.code(self.decision.source, x, y, quant)?;
            }
        }
        let quant = t::Quant::chroma_inter(t::chroma_qp(self.decision.qp))?;
        for (((tile, source), sums), blocks) in prepared
            .chroma
            .iter()
            .zip(self.decision.csources)
            .zip(&mut prepared.sums)
            .zip(&mut prepared.levels)
        {
            for (k, (sum, levels)) in sums.iter_mut().zip(blocks).enumerate() {
                if !overlaps(changed, k % 2 * 8, k / 2 * 8, 8) {
                    let coefficients = tile.forward(source, k % 2 * 4, k / 2 * 4)?;
                    *sum = coefficients.dc();
                    *levels = quant.levels(&coefficients, true);
                }
            }
        }
        Ok(prepared)
    }

    #[cfg(test)]
    fn evaluate_part(&self, mut inter: Inter, index: usize, base: &Prepared) -> Result<Candidate> {
        if !motion::admitted(self.previous, inter.len) {
            return Err(Error::Syntax);
        }
        inter.derive(self.border)?;
        let part = inter.parts.get(index).ok_or(Error::Internal)?.part();
        let mut luma = base.luma.clone();
        predict(self.refs(), &mut luma.tile, part, self.mx, self.my, 0)?;
        let quant = t::Quant::of(self.decision.qp)?;
        for (k, levels) in luma.levels.iter_mut().enumerate() {
            let (x, y) = xy(k);
            if overlaps(part, x, y, 4) {
                *levels = luma.tile.code(self.decision.source, x, y, quant)?;
            }
        }
        let mut chroma = base.chroma.clone();
        let mut sums = base.sums;
        let mut levels = base.levels;
        let quant = t::Quant::chroma_inter(t::chroma_qp(self.decision.qp))?;
        for (c, (((tile, source), sums), blocks)) in chroma
            .iter_mut()
            .zip(self.decision.csources)
            .zip(&mut sums)
            .zip(&mut levels)
            .enumerate()
        {
            predict(self.refs(), tile, part, self.mx, self.my, c + 1)?;
            for (k, (sum, levels)) in sums.iter_mut().zip(blocks).enumerate() {
                if overlaps(part, k % 2 * 8, k / 2 * 8, 8) {
                    let coefficients = tile.forward(source, k % 2 * 4, k / 2 * 4)?;
                    *sum = coefficients.dc();
                    *levels = quant.levels(&coefficients, true);
                }
            }
        }
        let chroma = chroma_reconstruct(&chroma, &sums, levels, t::chroma_qp(self.decision.qp))?;
        self.decision.candidate(luma, chroma, Some(inter), 0)
    }

    #[cfg(test)]
    fn evaluated(&self, inter: Inter) -> Result<Candidate> {
        let mut candidate = Candidate::empty();
        let mut luma = Tile::empty();
        predict_inter(
            self.refs(),
            &inter,
            Some(&mut luma),
            None,
            (self.mx, self.my),
        )?;
        let known = Known {
            luma: &luma,
            chroma: None,
            derived: false,
        };
        self.evaluate(&mut candidate, &inter, None, known)?;
        Ok(candidate)
    }

    /// Codes `inter` into `slot` and scores it, predicting the chroma that
    /// `known` does not give.
    fn evaluate(
        &self,
        slot: &mut Candidate,
        inter: &Inter,
        ceiling: Option<super::Ceiling>,
        known: Known<'_>,
    ) -> Result<()> {
        #[cfg(test)]
        tests::EVALUATIONS.with(|count| count.set(count.get() + 1));
        if !motion::admitted(self.previous, inter.vectors()) {
            return Err(Error::Syntax);
        }
        let Candidate {
            luma,
            chroma,
            inter: chosen,
            ..
        } = slot;
        let inter = chosen.insert(inter.clone());
        if !known.derived {
            inter.derive(self.border)?;
        }
        #[cfg(test)]
        {
            let mut derived = inter.clone();
            derived.derive(self.border)?;
            assert!(derived == *inter);
            let mut fresh = (Tile::empty(), [Tile::empty(), Tile::empty()]);
            let (fresh_luma, fresh_chroma) = &mut fresh;
            let at = (self.mx, self.my);
            predict_inter(self.refs(), inter, Some(fresh_luma), Some(fresh_chroma), at)?;
            let area = |tile: &Tile, n: usize| {
                (0..n)
                    .flat_map(|y| (0..n).map(move |x| Tile::at(x, y)))
                    .map(|at| tile.0[at])
                    .collect::<Vec<_>>()
            };
            assert!(area(known.luma, 16) == area(fresh_luma, 16));
            for (known, fresh) in known.chroma.into_iter().flatten().zip(fresh_chroma.iter()) {
                assert!(area(known, 8) == area(fresh, 8));
            }
        }
        luma.eight = false;
        luma.mode = None;
        luma.modes = [2; 16];
        luma.dc = [0; 16];
        luma.tile.clone_from(known.luma);
        match known.chroma {
            Some(tiles) => chroma.tiles.clone_from(tiles),
            None => {
                let at = (self.mx, self.my);
                predict_inter(self.refs(), inter, None, Some(&mut chroma.tiles), at)?;
            }
        }
        if inter.skip {
            chroma.mode = 0;
        } else {
            let quant = t::Quant::of(self.decision.qp)?;
            luma.tile
                .code_luma(self.decision.source, quant, &mut luma.levels)?;
            chroma.residual(self.decision.csources, t::chroma_qp(self.decision.qp))?;
        }
        self.decision.score(slot, 0, ceiling)
    }

    #[cfg(test)]
    fn trial(
        &self,
        base: &Inter,
        index: usize,
        mv: Mv,
        best: &mut Option<Candidate>,
        refusal: &mut Error,
    ) -> Result<()> {
        let prepared = self.prepare(base, index)?;
        self.trial_prepared(base, index, mv, &prepared, best, refusal)
    }

    #[cfg(test)]
    fn trial_prepared(
        &self,
        base: &Inter,
        index: usize,
        mv: Mv,
        prepared: &Prepared,
        best: &mut Option<Candidate>,
        refusal: &mut Error,
    ) -> Result<()> {
        if !mv.valid() {
            return Ok(());
        }
        let mut candidate = base.clone();
        candidate.parts.get_mut(index).ok_or(Error::Internal)?.mv = Short::of(mv);
        match self.evaluate_part(candidate, index, prepared) {
            Ok(candidate) => consider(best, candidate),
            Err(Error::Coefficient | Error::Syntax) => {}
            Err(Error::MacroblockLimit) => *refusal = Error::MacroblockLimit,
            Err(e) => return Err(e),
        }
        Ok(())
    }

    #[cfg(test)]
    fn search_parts(
        &self,
        mut base: Inter,
        start: usize,
        end: usize,
        refusal: &mut Error,
    ) -> Result<Option<Candidate>> {
        #[cfg(test)]
        tests::SEARCHES.with(|count| count.set(count.get() + 1));
        let mut result = None;
        for index in start..end {
            let mut grid = [None; 16];
            for p in base.iter().take(index) {
                motion::commit(&mut grid, p)?;
            }
            let part = base.parts.get(index).ok_or(Error::Internal)?.part();
            let predictor = self.border.predictor(&grid, part, base.layout)?;
            let prepared = match self.prepare(&base, index) {
                Ok(prepared) => prepared,
                Err(Error::Coefficient | Error::Syntax) => return Ok(None),
                Err(e) => return Err(e),
            };
            let motions = self.motions(part, predictor)?;
            let mut best = None;
            for mv in motions.finalists(predictor)?.into_iter().flatten() {
                self.trial_prepared(&base, index, mv, &prepared, &mut best, refusal)?;
            }
            let Some(best) = best else {
                return Ok(None);
            };
            base = best.inter.as_ref().ok_or(Error::Internal)?.clone();
            result = Some(best);
        }
        Ok(result)
    }

    /// The best two vectors of a search of `part` and its predictor, as far as
    /// they are valid.
    fn walk(
        &self,
        part: Part,
        predictor: Mv,
        seeds: &[Option<Mv>],
        pattern: Pattern,
    ) -> Result<[Option<Probed>; 3]> {
        let at = self.probing(part, predictor)?;
        let mut best = Best::default();
        let rounded = |mv: Mv| Mv {
            x: (mv.x + 2).div_euclid(4) * 4,
            y: (mv.y + 2).div_euclid(4) * 4,
        };
        let mut starts = [Mv::default(); 12];
        let mut len = 0;
        for mv in [predictor, Mv::default(), rounded(predictor)]
            .into_iter()
            .chain(seeds.iter().flatten().map(|&mv| rounded(mv)))
        {
            if !starts.iter().take(len).any(|&old| old == mv) {
                *starts.get_mut(len).ok_or(Error::Internal)? = mv;
                len += 1;
            }
        }
        let predicted = at.starts(starts.get(..len).ok_or(Error::Internal)?, &mut best)?;
        let quantum = (part.width * part.height) as u64 * (1u64 << (self.decision.qp / 6));
        let centre = Probed::from_key(best.integer).ok_or(Error::Internal)?;
        if centre.score() * NEAR_DIVISOR > quantum {
            let mut batches = &HEXAGON[..];
            for _ in 0..if pattern == Pattern::Hexagon {
                HEXAGON_ROUNDS
            } else {
                0
            } {
                let origin = best.integer()?;
                best.integer = best.integer.max(at.ring(origin, 4, batches, &mut best)?);
                let to = best.integer()?;
                if to == origin {
                    break;
                }
                batches = HEXAGON_NEXT
                    .iter()
                    .find(|(step, _)| *step == (to.x - origin.x, to.y - origin.y))
                    .map(|(_, batches)| &batches[..])
                    .ok_or(Error::Internal)?;
            }
            let origin = best.integer()?;
            best.integer = best.integer.max(at.ring(origin, 4, &CROSS, &mut best)?);
        }
        let mut centre = best.integer;
        for step in [2, 1] {
            let mut batches = &SQUARE[..];
            for _ in 0..SUBPEL_ROUNDS {
                let origin = Probed::from_key(centre).ok_or(Error::Internal)?.mv();
                centre = centre.max(at.ring(origin, step, batches, &mut best)?);
                let to = Probed::from_key(centre).ok_or(Error::Internal)?.mv();
                if to == origin {
                    break;
                }
                batches = SQUARE_NEXT
                    .get(((to.y - origin.y) / step * 3 + (to.x - origin.x) / step + 4) as usize)
                    .ok_or(Error::Internal)?;
            }
        }
        let [first, second] = best.ranked;
        Ok([first, second, predicted].map(Probed::from_key))
    }

    /// [`Search::walk`] with every vector scored once and kept in a [`Table`].
    #[cfg(test)]
    fn reference_walk(
        &self,
        part: Part,
        predictor: Mv,
        seeds: &[Option<Mv>],
        pattern: Pattern,
    ) -> Result<[Option<Probed>; 3]> {
        let motions = &mut Table::new();
        let rounded = |mv: Mv| Mv {
            x: (mv.x + 2).div_euclid(4) * 4,
            y: (mv.y + 2).div_euclid(4) * 4,
        };
        let mut starts = [Mv::default(); 12];
        let mut len = 0;
        for mv in [Mv::default(), predictor, rounded(predictor)]
            .into_iter()
            .chain(seeds.iter().flatten().map(|&mv| rounded(mv)))
        {
            *starts.get_mut(len).ok_or(Error::Internal)? = mv;
            len += 1;
        }
        let at = self.probing(part, predictor)?;
        probe(
            &at,
            starts.get(..len).ok_or(Error::Internal)?,
            false,
            motions,
        )?;
        let quantum = (part.width * part.height) as u64 * (1u64 << (self.decision.qp / 6));
        let near = |motions: &Table| {
            motions
                .integer
                .is_some_and(|best| best.score() * NEAR_DIVISOR <= quantum)
        };
        if !near(motions) {
            for _ in 0..if pattern == Pattern::Hexagon {
                HEXAGON_ROUNDS
            } else {
                0
            } {
                let origin = motions.integer.ok_or(Error::Internal)?.mv();
                let points =
                    [(8, 0), (-8, 0), (4, 8), (-4, 8), (4, -8), (-4, -8)].map(|(dx, dy)| Mv {
                        x: origin.x + dx,
                        y: origin.y + dy,
                    });
                probe(&at, &points, true, motions)?;
                if motions.integer.ok_or(Error::Internal)?.mv() == origin {
                    break;
                }
            }
            let origin = motions.integer.ok_or(Error::Internal)?.mv();
            let points = [(4, 0), (-4, 0), (0, 4), (0, -4)].map(|(dx, dy)| Mv {
                x: origin.x + dx,
                y: origin.y + dy,
            });
            probe(&at, &points, true, motions)?;
        }
        let mut centre = motions.integer;
        for step in [2, 1] {
            for _ in 0..SUBPEL_ROUNDS {
                let origin = centre.ok_or(Error::Internal)?.mv();
                let points = [
                    (step, 0),
                    (-step, 0),
                    (0, step),
                    (0, -step),
                    (step, step),
                    (-step, step),
                    (step, -step),
                    (-step, -step),
                ]
                .map(|(dx, dy)| Mv {
                    x: origin.x + dx,
                    y: origin.y + dy,
                });
                centre = Probed::best(centre, probe(&at, &points, true, motions)?);
                if centre.is_some_and(|centre| centre.is(origin)) {
                    break;
                }
            }
        }
        Ok([
            motions.ranked[0],
            motions.ranked[1],
            motions.find(predictor)?,
        ])
    }

    fn compact(
        &self,
        motions: &mut Motions,
        part: Part,
        predictor: Mv,
        seeds: &[Option<Mv>],
        pattern: Pattern,
    ) -> Result<Ranked> {
        let retained = self.walk(part, predictor, seeds, pattern)?;
        let mut best = None;
        for (index, value) in retained.iter().enumerate() {
            let Some(value) = *value else {
                continue;
            };
            let (bits, mv) = (value.rate(), value.mv());
            if retained.iter().take(index).flatten().any(|old| old.is(mv)) {
                continue;
            }
            #[cfg(test)]
            tests::RESCORES.with(|count| count.set(count.get() + 1));
            let free = usize::from(motions.kept == 0);
            let tile = motions.predicted.get_mut(free).ok_or(Error::Internal)?;
            predict_one(self.reference()?, tile, part, mv, (self.mx, self.my), 0)?;
            let cost = self.motion_cost(bits)? + area_satd(tile, self.decision.source, part)?;
            let value = (cost, bits, mv);
            if best.is_none_or(|old| value < old) {
                best = Some(value);
                motions.kept = free;
            }
        }
        best.ok_or(Error::Internal)
    }

    fn coalesce(&self, inter: &mut Inter) -> Result<u32> {
        inter.derive(self.border)?;
        let rate = self.header_rate(inter)?;
        let mut key = (rate, inter.len, inter.layout.code());
        if !matches!(inter.layout, Layout::Sub(_)) {
            return Ok(rate);
        }
        let motion = inter.motion()?;
        for layout in [Layout::Whole, Layout::Horizontal, Layout::Vertical] {
            let mut merged = Inter::new(layout)?;
            if !motion::admitted(self.previous, merged.len) {
                continue;
            }
            for part in merged.parts.iter_mut().take(merged.len) {
                let block = usize::from(part.at[1] / 4 * 4 + part.at[0] / 4);
                part.mv = Short::of(*motion.vectors.get(block).ok_or(Error::Internal)?);
                part.refs[0] = *motion.refs[0].get(block).ok_or(Error::Internal)?;
            }
            let other = merged.motion()?;
            if (other.vectors, other.refs) != (motion.vectors, motion.refs) {
                continue;
            }
            merged.derive(self.border)?;
            let next = (self.header_rate(&merged)?, merged.len, merged.layout.code());
            if next < key {
                key = next;
                *inter = merged;
            }
        }
        Ok(key.0)
    }

    /// The cost of a macroblock coded with the prediction syntax of `inter`
    /// and no residual.
    fn syntax_floor(&self, inter: &Inter) -> Result<u64> {
        let mut estimate = self.decision.contexts.estimate();
        estimate.skip(self.decision.context.cabac(), false);
        self.decision
            .cost(0, estimate.rate + self.header_rate(inter)?)
    }

    fn propose(
        &self,
        motions: &mut Motions,
        layout: Layout,
        ceiling: Option<u64>,
        enclosing: &[Option<&Inter>],
        pattern: Pattern,
    ) -> Result<Option<Plan>> {
        let mut inter = Inter::new(layout)?;
        if !motion::admitted(self.previous, inter.len) {
            return Ok(None);
        }
        #[cfg(test)]
        tests::SEARCHES.with(|count| count.set(count.get() + 1));
        let floor = self.syntax_floor(&Inter::new(Layout::Whole)?)?;
        if ceiling.is_some_and(|cost| cost < floor) {
            return Ok(None);
        }
        let mut grid = [None; 16];
        let mut rank = 0;
        let mut satd = 0;
        let mut luma = Tile::empty();
        let pictures = self.lists.first().copied().unwrap_or(&[]);
        for kept in inter.parts.iter_mut().take(inter.len) {
            let mut part = kept.part();
            let [a, b, c] = self.border.neighbour_vectors(&grid, part)?;
            let colocated = self
                .colocated
                .filter(|mb| !mb.intra)
                .and_then(|mb| mb.vectors.get(part.y / 4 * 4 + part.x / 4).copied());
            let mut seeds = [a, b, c, colocated, None, None, None, None];
            for (seed, plan) in seeds.iter_mut().skip(4).zip(enclosing) {
                *seed = plan.and_then(|plan| plan.covering(part)).map(|p| p.mv);
            }
            let enclosed = enclosing
                .first()
                .copied()
                .flatten()
                .and_then(|plan| plan.covering(part))
                .map(|p| p.refs[0]);
            let quantum = (part.width * part.height) as u64 * (1u64 << (self.decision.qp / 6));
            let mut chosen: Option<(u64, u64, u32, Mv, u8)> = None;
            let mut first = Mv::default();
            for index in (0..).take(pictures.len()) {
                if let Some((_, cost, ..)) = chosen {
                    if cost * NEAR_DIVISOR <= quantum || enclosed.is_some_and(|r| r != index) {
                        continue;
                    }
                    *seeds.last_mut().ok_or(Error::Internal)? = Some(self.scaled(first, index));
                }
                part.refs[0] = index;
                let predictor = self.border.predictor(&grid, part, layout)?;
                let search = Search { index, ..*self };
                let pattern = if index == 0 { pattern } else { Pattern::Refine };
                let (cost, bits, mv) = search.compact(motions, part, predictor, &seeds, pattern)?;
                if index == 0 {
                    first = mv;
                }
                let total = cost + self.motion_cost(self.reference_rate(part, index))?;
                if chosen.is_none_or(|old| total < old.0) {
                    chosen = Some((total, cost, bits, mv, index));
                    copy_part(&mut luma, motions.prediction()?, part)?;
                }
            }
            let (total, cost, bits, mv, index) = chosen.ok_or(Error::Internal)?;
            rank += total;
            satd += cost - self.motion_cost(bits)?;
            part.mv = mv;
            part.refs[0] = index;
            motion::commit(&mut grid, part)?;
            *kept = Kept::of(part);
        }
        let bits = self.coalesce(&mut inter)?;
        let cost = satd + self.motion_cost(bits)?;
        Ok(Some(Plan {
            inter,
            rank,
            cost,
            luma,
        }))
    }

    fn quiet(&self, skip: &Candidate) -> Result<bool> {
        let quant = t::Quant::of(self.decision.qp)?;
        let mut blocks = [t::Forward::ZERO; 4];
        for band in 0..4 {
            skip.luma
                .tile
                .forward_band(self.decision.source, band, &mut blocks)?;
            for block in &blocks {
                if !quant.zero(block, false) {
                    return Ok(false);
                }
            }
        }
        let qp = t::chroma_qp(self.decision.qp);
        let quant = t::Quant::chroma_inter(qp)?;
        for (tile, source) in skip.chroma.tiles.iter().zip(self.decision.csources) {
            let mut sums = [0; 4];
            tile.forward_chroma(source, &mut blocks)?;
            for (sum, block) in sums.iter_mut().zip(&blocks) {
                *sum = block.dc();
                if !quant.zero(block, true) {
                    return Ok(false);
                }
            }
            if !t::chroma_dc_quantizes_to_zero(sums, qp)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    fn candidates_best(
        &self,
        best: &mut Option<Candidate>,
        refusal: &mut Error,
    ) -> Result<IntraScope> {
        let mut slots = Slots::seeded(best.take())?;
        let result = self.candidates(&mut slots, &mut Motions::new(), refusal);
        *best = slots.best().cloned();
        result
    }

    pub(super) fn candidates(
        &self,
        slots: &mut Slots,
        motions: &mut Motions,
        refusal: &mut Error,
    ) -> Result<IntraScope> {
        let mut settled = false;
        let mut coded = None;
        if motion::admitted(self.previous, 1) {
            let mv = self.border.skip()?;
            if mv.valid() {
                let mut skip = Inter::new(Layout::Whole)?;
                skip.skip = true;
                skip.set_first(mv);
                let (luma, chroma) = &mut motions.skip;
                predict_inter(
                    self.refs(),
                    &skip,
                    Some(luma),
                    Some(chroma),
                    (self.mx, self.my),
                )?;
                let known = Known {
                    luma,
                    chroma: Some(chroma),
                    derived: false,
                };
                match self.evaluate(slots.trial(), &skip, None, known) {
                    Ok(()) => {
                        let trial = slots.trial();
                        let quiet = self.quiet(trial)?;
                        let cost = trial.key.cost;
                        slots.keep();
                        if quiet {
                            return Ok(IntraScope::None);
                        }
                        let mut inter = Inter::new(Layout::Whole)?;
                        inter.set_first(mv);
                        coded = Some(mv);
                        match self.evaluate(slots.trial(), &inter, None, known) {
                            Ok(()) => {
                                settled = slots.trial().key.cost >= cost;
                                slots.keep();
                            }
                            Err(Error::Coefficient | Error::Syntax) => {}
                            Err(Error::MacroblockLimit) => *refusal = Error::MacroblockLimit,
                            Err(e) => return Err(e),
                        }
                    }
                    Err(Error::Coefficient | Error::Syntax) => {}
                    Err(Error::MacroblockLimit) => *refusal = Error::MacroblockLimit,
                    Err(e) => return Err(e),
                }
            }
        }
        let ceiling = slots.best().map(|candidate| candidate.key.cost);
        let whole = self.propose(motions, Layout::Whole, ceiling, &[], Pattern::Hexagon)?;
        let bound = if settled {
            SETTLED_SPLIT_SATD
        } else {
            SPLIT_SATD
        };
        let mut plans = [whole, None, None, None];
        let [whole, horizontal, vertical, split] = &mut plans;
        if whole
            .as_ref()
            .is_none_or(|plan| plan.rank > bound << (self.decision.qp / 6))
        {
            let enclosing = [whole.as_ref().map(|plan| &plan.inter)];
            *horizontal = self.propose(
                motions,
                Layout::Horizontal,
                ceiling,
                &enclosing,
                Pattern::Refine,
            )?;
            *vertical = self.propose(
                motions,
                Layout::Vertical,
                ceiling,
                &enclosing,
                Pattern::Refine,
            )?;
            let enclosing = [&*whole, &*horizontal, &*vertical]
                .map(|plan| plan.as_ref().map(|plan| &plan.inter));
            *split = self.propose(
                motions,
                Layout::Sub([0; 4]),
                ceiling,
                &enclosing,
                Pattern::Hexagon,
            )?;
        }
        let rank = plans.iter().flatten().map(|plan| plan.rank).min();
        let mut order = [0, 1, 2, 3];
        order.sort_by_key(|&index| {
            plans
                .get(index)
                .and_then(Option::as_ref)
                .map_or(u64::MAX, |plan| plan.cost)
        });
        let mut finalists = [None; FINALISTS];
        let mut chosen = 0;
        for plan in order
            .iter()
            .filter_map(|&index| plans.get(index).and_then(Option::as_ref))
        {
            if chosen == FINALISTS {
                break;
            }
            let duplicate = finalists
                .iter()
                .flatten()
                .any(|old: &&Plan| old.inter == plan.inter);
            let coded_whole = plan.inter.layout == Layout::Whole
                && coded.is_some_and(|mv| {
                    let part = plan.inter.first();
                    part.mv == mv && part.refs[0] == 0
                });
            if !duplicate && !coded_whole {
                *finalists.get_mut(chosen).ok_or(Error::Internal)? = Some(plan);
                chosen += 1;
            }
        }
        let least = order
            .first()
            .and_then(|&index| plans.get(index)?.as_ref())
            .map_or(0, |plan| plan.cost);
        for (place, plan) in finalists.into_iter().flatten().enumerate() {
            if place > 0
                && plan.cost * 100 > least * SECOND_FINALIST
                && slots
                    .best()
                    .is_some_and(|best| best.state.cabac.patterns().1 == 0)
            {
                continue;
            }
            let floor = self.syntax_floor(&plan.inter)?;
            if super::enabled(super::Shortcut::Floors)
                && slots
                    .best()
                    .is_some_and(|candidate| candidate.key.cost < floor)
            {
                continue;
            }
            let ceiling = super::ceiling(slots, floor);
            let known = Known {
                luma: &plan.luma,
                chroma: None,
                derived: true,
            };
            match self.evaluate(slots.trial(), &plan.inter, ceiling, known) {
                Ok(()) => slots.keep(),
                Err(Error::Coefficient | Error::Syntax) => {}
                Err(Error::MacroblockLimit) => *refusal = Error::MacroblockLimit,
                Err(e) => return Err(e),
            }
        }
        Ok(if settled {
            IntraScope::Sixteen
        } else {
            IntraScope::Quick(rank.filter(|_| slots.best().is_some()))
        })
    }

    /// Evaluates `inter` exactly into the trial slot and keeps it when it
    /// is the best so far, recording a macroblock limit refusal.
    fn try_exact(
        &self,
        slots: &mut Slots,
        inter: &Inter,
        ceiling: Option<super::Ceiling>,
        known: Known<'_>,
        refusal: &mut Error,
    ) -> Result<bool> {
        match self.evaluate(slots.trial(), inter, ceiling, known) {
            Ok(()) => {
                slots.keep();
                Ok(true)
            }
            Err(Error::Coefficient | Error::Syntax) => Ok(false),
            Err(Error::MacroblockLimit) => {
                *refusal = Error::MacroblockLimit;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Codes the macroblock as the two-partition B mb_type of `layout` and
    /// pair `index` of [`B_PAIRS`], with vectors that vary by partition
    /// and macroblock.
    #[cfg(test)]
    fn forced_b(
        &self,
        slots: &mut Slots,
        (layout, index): (Layout, usize),
        refusal: &mut Error,
    ) -> Result<IntraScope> {
        let (first, second) = *B_PAIRS.get(index).ok_or(Error::Internal)?;
        let (mx, my) = (self.mx as i32, self.my as i32);
        let at = |k: i32| Mv {
            x: (mx * 7 + my * 5 + k * 11) % 23 - 11,
            y: (my * 3 + mx * 2 + k * 5) % 13 - 6,
        };
        let inter = Inter::b(layout, &[(first, at(0), at(1)), (second, at(2), at(3))])?;
        let expected = inter.b_type()?;
        let mut luma = Tile::empty();
        predict_inter(
            self.refs(),
            &inter,
            Some(&mut luma),
            None,
            (self.mx, self.my),
        )?;
        let known = Known {
            luma: &luma,
            chroma: None,
            derived: false,
        };
        self.try_exact(slots, &inter, None, known, refusal)?;
        let kept = slots
            .best()
            .and_then(|best| best.inter.as_ref())
            .is_some_and(|kept| kept.b_type() == Ok(expected));
        if !kept {
            return Err(Error::Internal);
        }
        Ok(IntraScope::None)
    }

    /// Codes two of every three macroblocks, drawn from `seed`, the
    /// macroblock's position and a call count, as a two-partition B type
    /// with drawn lists and vectors, and leaves the others to the search,
    /// so that forced partitions meet every kind of neighbour. True when
    /// the drawn macroblock is kept.
    #[cfg(test)]
    fn mixed_b(&self, slots: &mut Slots, seed: u64, refusal: &mut Error) -> Result<bool> {
        let call = crate::tests::MIXED_CALLS.with(|count| count.replace(count.get() + 1));
        let mut state = seed
            ^ call.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ ((self.mx as u64) << 32 | self.my as u64);
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        if next() % 3 == 0 {
            return Ok(false);
        }
        let layout = if next() % 2 == 0 {
            Layout::Horizontal
        } else {
            Layout::Vertical
        };
        let pair = usize::try_from(next() % 9).map_err(|_| Error::Internal)?;
        let (first, second) = *B_PAIRS.get(pair).ok_or(Error::Internal)?;
        let range = [12, 64, 320][usize::try_from(next() % 3).map_err(|_| Error::Internal)?];
        let same = next() % 4 == 0;
        let [mv, back, second_mv, second_back] = [(); 4].map(|()| {
            let mut component = || (next() % (2 * range + 1)) as i32 - range as i32;
            Mv {
                x: component(),
                y: component(),
            }
        });
        let other = if same {
            (mv, back)
        } else {
            (second_mv, second_back)
        };
        let inter = Inter::b(layout, &[(first, mv, back), (second, other.0, other.1)])?;
        let mut luma = Tile::empty();
        predict_inter(
            self.refs(),
            &inter,
            Some(&mut luma),
            None,
            (self.mx, self.my),
        )?;
        let known = Known {
            luma: &luma,
            chroma: None,
            derived: false,
        };
        let kept = self.try_exact(slots, &inter, None, known, refusal)?;
        if kept {
            crate::tests::MIXED_FORCED.with(|count| count.set(count.get() + 1));
        }
        Ok(kept)
    }

    /// The search of this macroblock in the first picture of `list`.
    fn in_list(&self, list: usize) -> Result<Self> {
        let search = Search {
            list,
            index: 0,
            border: Border {
                list,
                ..self.border
            },
            ..*self
        };
        search.reference()?;
        Ok(search)
    }

    /// A B macroblock of two 16x8 or 8x16 partitions (`layout`). Each
    /// partition is searched in both lists from its own predictor, and
    /// takes list 0, list 1 or both by SATD and vector rate, in order, so
    /// the second partition's predictors see the first's choice. None when
    /// the partitions repeat one 16x16 prediction or break a limit.
    fn b_split(
        &self,
        searches: &[Search<'_>; 2],
        motions: &mut Motions,
        layout: Layout,
        whole: [Mv; 2],
        direct: &motion::Direct,
    ) -> Result<Option<Plan>> {
        let mut inter = Inter::new(layout)?;
        inter.b = true;
        let mut grids = [[None; 16]; 2];
        let mut rank = 0;
        let mut satd = 0;
        let mut luma = Tile::empty();
        let mut predicted = [Tile::empty(), Tile::empty(), Tile::empty()];
        for kept in inter.parts.iter_mut().take(inter.len) {
            let mut part = kept.part();
            let block = part.y / 4 * 4 + part.x / 4;
            let quadrant = part.y / 8 * 2 + part.x / 8;
            let mut found = [(0, 0, Mv::default()); 2];
            for (list, ((search, found), tile)) in searches
                .iter()
                .zip(&mut found)
                .zip(&mut predicted)
                .enumerate()
            {
                let grid = grids.get(list).ok_or(Error::Internal)?;
                let predictor = search.border.predictor(grid, part, layout)?;
                let [a, b, c] = search.border.neighbour_vectors(grid, part)?;
                let derived = direct
                    .quadrants
                    .get(quadrant)
                    .filter(|(lists, _, _)| lists >> list & 1 != 0)
                    .map(|&(_, mv, back)| if list == 0 { mv } else { back });
                let hint = self
                    .hint
                    .filter(|mb| !mb.intra)
                    .and_then(|mb| mb_list(mb, list).get(block).copied());
                let seeds = [a, b, c, whole.get(list).copied(), derived, hint];
                *found = search.compact(motions, part, predictor, &seeds, Pattern::Refine)?;
                copy_part(tile, motions.prediction()?, part)?;
            }
            let [(l0, l0_bits, mv), (l1, l1_bits, back)] = found;
            let [forward, backward, both] = &mut predicted;
            copy_part(both, forward, part)?;
            average(both, backward, part)?;
            let bits = l0_bits + l1_bits;
            let choices = [
                (l0, l0 - self.motion_cost(l0_bits)?, motion::L0),
                (l1, l1 - self.motion_cost(l1_bits)?, motion::L1),
            ];
            let bi_satd = area_satd(both, self.decision.source, part)?;
            let (cost, part_satd, lists) = choices
                .into_iter()
                .chain([(bi_satd + self.motion_cost(bits)?, bi_satd, motion::BI)])
                .min_by_key(|&(cost, _, lists)| (cost, lists))
                .ok_or(Error::Internal)?;
            part = Part {
                lists,
                mv: if lists & motion::L0 != 0 {
                    mv
                } else {
                    Mv::default()
                },
                back: if lists & motion::L1 != 0 {
                    back
                } else {
                    Mv::default()
                },
                ..part
            };
            let chosen = match lists {
                motion::L0 => forward,
                motion::L1 => backward,
                _ => both,
            };
            copy_part(&mut luma, chosen, part)?;
            for (list, grid) in grids.iter_mut().enumerate() {
                let used = lists >> list & 1 != 0;
                motion::occupy(
                    grid,
                    part,
                    used.then(|| (part.vector(list), part.reference(list))),
                )?;
            }
            rank += cost;
            satd += part_satd;
            *kept = Kept::of(part);
        }
        let [first, second, ..] = inter.parts;
        if (first.lists, first.mv, first.back) == (second.lists, second.mv, second.back) {
            return Ok(None);
        }
        if !motion::admitted(self.previous, inter.vectors()) {
            return Ok(None);
        }
        match inter.derive(self.border) {
            Ok(()) => {}
            Err(Error::Syntax) => return Ok(None),
            Err(e) => return Err(e),
        }
        let cost = satd + self.motion_cost(self.header_rate(&inter)?)?;
        Ok(Some(Plan {
            inter,
            rank,
            cost,
            luma,
        }))
    }

    /// The inter candidates of a B slice macroblock: B_Skip from spatial
    /// direct prediction, then a 16x16 partition from list 0, list 1 or both
    /// and, when that leaves a large SATD, two 16x8 or 8x16 partitions, ranked
    /// by SATD and header rate, with the best [`FINALISTS`] scored exactly.
    /// B_Direct_16x16 is scored before them unless its SATD, without what an
    /// even change of brightness adds, is above the best of those estimates.
    pub(super) fn b_candidates(
        &self,
        slots: &mut Slots,
        motions: &mut Motions,
        refusal: &mut Error,
    ) -> Result<IntraScope> {
        #[cfg(test)]
        if let Some(forced) = crate::tests::FORCED_B.get() {
            return self.forced_b(slots, forced, refusal);
        }
        #[cfg(test)]
        if let Some(seed) = crate::tests::MIXED_B.get()
            && self.mixed_b(slots, seed, refusal)?
        {
            return Ok(IntraScope::None);
        }
        let direct = self.border.direct(self.colocated)?;
        let mut direct_satd = None;
        if motion::admitted(self.previous, 8) {
            let skip = Inter::direct(&direct, true)?;
            let (luma, chroma) = &mut motions.skip;
            predict_inter(
                self.refs(),
                &skip,
                Some(luma),
                Some(chroma),
                (self.mx, self.my),
            )?;
            let known = Known {
                luma,
                chroma: Some(chroma),
                derived: false,
            };
            if self.try_exact(slots, &skip, None, known, refusal)? {
                let best = slots.best().ok_or(Error::Internal)?;
                if best.inter.as_ref().is_some_and(|i| i.skip) && self.quiet(best)? {
                    return Ok(IntraScope::None);
                }
                let source = self.decision.source;
                // An even change of brightness adds half its sum to the SATD, but
                // is coded as DC levels alone.
                let even = u64::from(luma.sum().abs_diff(source.sum()) / 2);
                direct_satd = Some(luma.satd(source, 0, 0, 16)?.saturating_sub(even));
            }
        }
        let whole = Part {
            width: 16,
            height: 16,
            ..Part::default()
        };
        let searches = [self.in_list(0)?, self.in_list(1)?];
        let mut best = [None; 2];
        let mut predicted = [Tile::empty(), Tile::empty()];
        let mut satds = [0; 2];
        for (list, ((best, search), (tile, satd))) in best
            .iter_mut()
            .zip(&searches)
            .zip(predicted.iter_mut().zip(&mut satds))
            .enumerate()
        {
            let predictor = search.border.predictor(&[None; 16], whole, Layout::Whole)?;
            let [a, b, c] = search.border.neighbour_vectors(&[None; 16], whole)?;
            let seeds = direct.quadrants.map(|(lists, mv, back)| {
                (lists >> list & 1 != 0).then_some(if list == 0 { mv } else { back })
            });
            let hint = self
                .hint
                .filter(|mb| !mb.intra)
                .map(|mb| if list == 0 { mb.vectors[0] } else { mb.back[0] });
            let seeds = [a, b, c, seeds[0], seeds[1], seeds[2], seeds[3], hint];
            let (cost, bits, mv) =
                search.compact(motions, whole, predictor, &seeds, Pattern::Hexagon)?;
            tile.clone_from(motions.prediction()?);
            *satd = cost - search.motion_cost(bits)?;
            *best = Some(mv);
        }
        let [Some(forward), Some(backward)] = best else {
            return Err(Error::Internal);
        };
        let mut plans: [Option<Plan>; 5] = [None, None, None, None, None];
        for (plan, lists) in plans.iter_mut().zip([motion::L0, motion::L1, motion::BI]) {
            let mut inter = Inter::b(Layout::Whole, &[(lists, forward, backward)])?;
            if !motion::admitted(self.previous, inter.vectors()) {
                continue;
            }
            match inter.derive(self.border) {
                Ok(()) => {}
                Err(Error::Syntax) => continue,
                Err(e) => return Err(e),
            }
            let [forward_luma, backward_luma] = &predicted;
            let [forward_satd, backward_satd] = satds;
            let (luma, satd) = match lists {
                motion::L0 => (forward_luma.clone(), forward_satd),
                motion::L1 => (backward_luma.clone(), backward_satd),
                _ => {
                    let mut both = forward_luma.clone();
                    average(&mut both, backward_luma, whole)?;
                    let satd = both.satd(self.decision.source, 0, 0, 16)?;
                    (both, satd)
                }
            };
            let cost = satd + self.motion_cost(self.header_rate(&inter)?)?;
            *plan = Some(Plan {
                inter,
                rank: cost,
                cost,
                luma,
            });
        }
        let whole_rank = plans.iter().flatten().map(|plan| plan.rank).min();
        if whole_rank.is_none_or(|rank| rank > SPLIT_SATD << (self.decision.qp / 6)) {
            for (plan, layout) in plans
                .iter_mut()
                .skip(3)
                .zip([Layout::Horizontal, Layout::Vertical])
            {
                *plan = self.b_split(&searches, motions, layout, [forward, backward], &direct)?;
            }
        }
        let rank = plans.iter().flatten().map(|plan| plan.rank).min();
        let mut order = [0, 1, 2, 3, 4];
        order.sort_by_key(|&index| {
            plans
                .get(index)
                .and_then(Option::as_ref)
                .map_or(u64::MAX, |plan| plan.cost)
        });
        let least = order
            .first()
            .and_then(|&index| plans.get(index)?.as_ref())
            .map_or(u64::MAX, |plan| plan.cost);
        if direct_satd.is_some_and(|satd| satd <= least) {
            let (luma, chroma) = &motions.skip;
            let known = Known {
                luma,
                chroma: Some(chroma),
                derived: false,
            };
            let direct = Inter::direct(&direct, false)?;
            self.try_exact(slots, &direct, None, known, refusal)?;
        }
        for plan in order
            .iter()
            .filter_map(|&index| plans.get(index).and_then(Option::as_ref))
            .take(FINALISTS)
        {
            let floor = self.syntax_floor(&plan.inter)?;
            if super::enabled(super::Shortcut::Floors)
                && slots
                    .best()
                    .is_some_and(|candidate| candidate.key.cost < floor)
            {
                continue;
            }
            let ceiling = super::ceiling(slots, floor);
            let known = Known {
                luma: &plan.luma,
                chroma: None,
                derived: true,
            };
            self.try_exact(slots, &plan.inter, ceiling, known, refusal)?;
        }
        Ok(IntraScope::Quick(rank.filter(|_| slots.best().is_some())))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{Colour, Gop, Limits, Settings};
    use coreav_kernels_h264::Block;

    fn probed((score, rate, mv): Ranked) -> Probed {
        Probed::new(score, rate, mv).unwrap()
    }

    #[test]
    fn probed_vectors_keep_their_fields_and_reverse_the_order_of_their_tuples() {
        let mut values = Vec::new();
        for score in [0, 1, 65280, (1 << 19) - 2] {
            for rate in [0, 1, (1 << 19) - 1] {
                for x in [-8192, -1, 0, 8191] {
                    for y in [-2048, -1, 0, 2047] {
                        values.push((score, rate, Mv { x, y }));
                    }
                }
            }
        }
        for &a in &values {
            let packed = probed(a);
            assert_eq!((packed.score(), packed.rate(), packed.mv()), a);
            assert_eq!(probed((0, a.1, a.2)).plus(a.0).unwrap(), packed);
            assert!(packed.plus((1 << 19) - 1 - a.0).is_err());
            for &b in &values {
                let other = probed(b);
                assert_eq!(packed.is(b.2), a.2 == b.2);
                assert_eq!(
                    Probed::best(Some(packed), Some(other)),
                    Some(probed(a.min(b)))
                );
                assert_eq!(
                    Probed::worst(Some(packed), Some(other)),
                    Some(probed(a.max(b)))
                );
            }
            assert_eq!(Probed::best(None, Some(packed)), Some(packed));
            assert_eq!(Probed::worst(None, Some(packed)), None);
        }
        assert!(Probed::new((1 << 19) - 1, 0, Mv::default()).is_err());
        assert!(Probed::new(0, 1 << 19, Mv::default()).is_err());
        assert!(Probed::new(0, 0, Mv { x: 8192, y: 0 }).is_err());
    }

    #[test]
    fn probes_rank_as_sorted_tuples_of_score_rate_and_vector() {
        let mut state = 0xc0ff_ee00_dead_10cc_u64;
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) % n
        };
        let tuple = |p: Option<Probed>| p.map(|p| (p.score(), p.rate(), p.mv()));
        let mut motions = Table::new();
        let (mut inserted, mut at_limit) = (0u32, 0u32);
        for _ in 0..10_000 {
            motions.clear();
            let mut seen: Vec<Ranked> = Vec::new();
            let span = [3, 9, 8000][below(3) as usize];
            let scores = [2, 6, 100_000][below(3) as usize];
            for _ in 0..below(100) {
                let mut axis =
                    |most: i32| (below(2 * span + 1) as i32 - span as i32).clamp(-most, most - 1);
                let mv = Mv {
                    x: axis(8192),
                    y: axis(2048),
                };
                let found = seen.iter().copied().find(|value| value.2 == mv);
                assert_eq!(tuple(motions.find(mv).unwrap()), found);
                if found.is_some() {
                    continue;
                }
                let value = (below(scores), below(3) as u32, mv);
                at_limit += u32::from(value.0 == motions.limit);
                if value.0 > motions.limit {
                    continue;
                }
                motions.insert(probed(value)).unwrap();
                seen.push(value);
                inserted += 1;
                let mut sorted = seen.clone();
                sorted.sort_unstable();
                let ranked: [_; 4] = std::array::from_fn(|i| sorted.get(i).copied());
                let whole = |value: &&Ranked| value.2.x % 4 == 0 && value.2.y % 4 == 0;
                let integer = sorted.iter().find(whole).copied();
                assert_eq!(motions.ranked.map(tuple), ranked);
                assert_eq!(tuple(motions.integer), integer);
                let limit = ranked[3].zip(integer).map(|(r, i)| r.0.max(i.0));
                assert_eq!(motions.limit, limit.unwrap_or(u64::MAX));
            }
        }
        assert!(
            inserted > 100_000 && at_limit > 10_000,
            "{inserted} {at_limit}"
        );
    }

    #[test]
    fn kept_partitions_hold_every_layout_reference_and_vector() {
        assert_eq!(std::mem::size_of::<Kept>(), 16);
        let mut layouts = vec![Layout::Whole, Layout::Horizontal, Layout::Vertical];
        layouts.extend((0..4).map(|shape| Layout::Sub([shape, 3 - shape, 1, 2])));
        for layout in layouts {
            let mut parts = [Part::default(); 16];
            let len = layout.parts(&mut parts).unwrap();
            let mut inter = Inter::new(layout).unwrap();
            assert_eq!(inter.len, len);
            for (i, (part, kept)) in parts.iter_mut().zip(&mut inter.parts).enumerate() {
                let i = i as i32;
                part.mv = Mv {
                    x: i - 8192,
                    y: 2047 - i,
                };
                part.back = Mv {
                    x: 8191 - i,
                    y: i - 2048,
                };
                part.lists = 1 + (i % 3) as u8;
                part.refs = [i as u8, 15 - i as u8];
                *kept = Kept::of(*part);
            }
            assert!(inter.iter().eq(parts.iter().take(len).copied()));
            assert!(inter.first() == parts[0]);
        }
    }

    #[test]
    fn a_kept_vector_outside_the_level_stays_outside() {
        let edges = [-8192, 8191, -2048, 2047, -32768, 32767];
        for v in edges
            .into_iter()
            .flat_map(|edge| (-2..=2).map(move |d| edge + d))
            .chain([65536, -65536, 65536 + 4, 1 << 30, i32::MIN, i32::MAX, 0])
        {
            for mv in [Mv { x: v, y: 0 }, Mv { x: 0, y: v }, Mv { x: v, y: v }] {
                let kept = Short::of(mv).mv();
                assert_eq!(kept.valid(), mv.valid(), "{mv:?}");
                if i16::try_from(v).is_ok() {
                    assert_eq!(kept, mv);
                }
            }
        }
    }

    #[test]
    fn copied_areas_change_only_their_samples() {
        let from = Tile(std::array::from_fn(|i| (i % 251) as u8));
        let empty = Tile([255; STRIDE * 18]);
        for (width, height) in [4, 8, 16]
            .into_iter()
            .flat_map(|w| [(w, 4), (w, 8), (w, 16)])
        {
            for (x, y) in (0..16)
                .step_by(4)
                .flat_map(|y| (0..16).step_by(4).map(move |x| (x, y)))
            {
                if x + width > 16 || y + height > 16 {
                    continue;
                }
                let mut to = empty.clone();
                to.copy_area(&from, x, y, (width, height)).unwrap();
                let mut want = empty.clone();
                for row in y..y + height {
                    for column in x..x + width {
                        let at = Tile::at(column, row);
                        want.0[at] = from.0[at];
                    }
                }
                assert!(to.0 == want.0, "{width}x{height} at {x},{y}");
            }
        }
        for width in [0, 2, 12, 17] {
            assert_eq!(
                empty.clone().copy_area(&from, 0, 0, (width, 4)),
                Err(Error::Internal)
            );
        }
    }

    #[test]
    fn reference_indices_are_coded_as_te_before_the_vector_differences() {
        let coded = |refs: [u8; 5], active: u8| {
            let mut inter = Inter::new(Layout::Sub([0, 1, 0, 0])).unwrap();
            for (part, index) in inter.parts.iter_mut().zip(refs) {
                part.refs[0] = index;
            }
            inter.differences[0][0] = Short::of(Mv { x: 3, y: -1 });
            let mut written = Bits::new(4096);
            inter.syntax(&mut written, [active, 0]).unwrap();
            written.nal(0x61).unwrap()
        };
        let expected = |indices: &dyn Fn(&mut Bits)| {
            let mut bits = Bits::new(4096);
            bits.ue(3).unwrap();
            for shape in [0, 1, 0, 0] {
                bits.ue(shape).unwrap();
            }
            indices(&mut bits);
            Mv { x: 3, y: -1 }.write(&mut bits).unwrap();
            for _ in 1..5 {
                Mv::default().write(&mut bits).unwrap();
            }
            bits.nal(0x61).unwrap()
        };
        assert_eq!(coded([0; 5], 1), expected(&|_| {}));
        assert_eq!(
            coded([1, 1, 1, 0, 1], 2),
            expected(&|bits| {
                for flag in [false, false, true, false] {
                    bits.flag(flag).unwrap();
                }
            })
        );
        assert_eq!(
            coded([2, 1, 1, 0, 3], 4),
            expected(&|bits| {
                for index in [2, 1, 0, 3] {
                    bits.ue(index).unwrap();
                }
            })
        );
    }

    #[test]
    fn motion_rates_are_the_mvd_bins_of_the_header_walk() {
        let reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let whole = Inter::new(Layout::Whole).unwrap();
        let part = whole.first();
        let zero = search.header_rate(&whole).unwrap() - search.motion_rate(part, Mv::default());
        for value in (-600..=600).chain([-16_384, -8192, 8191, 16_383]) {
            for difference in [
                Mv { x: value, y: 0 },
                Mv { x: 0, y: value },
                Mv {
                    x: value,
                    y: -value,
                },
            ] {
                let mut inter = whole.clone();
                inter.differences[0][0] = Short::of(difference);
                let rate = search.motion_rate(part, difference);
                assert_eq!(search.header_rate(&inter).unwrap(), zero + rate);
            }
        }
    }

    std::thread_local! {
        pub(super) static SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static EVALUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static RESCORES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn retained_motion_reranking_is_deterministic_and_bounded() {
        let mut reference = [
            FramePlane::new(32, 32).unwrap(),
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(16, 16).unwrap(),
        ];
        for (p, sample) in reference[0].data.iter_mut().enumerate() {
            *sample = (p * 37 + p / 11 * 53) as u8;
        }
        let mut source = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = (x * 23 + y * 19) as u8;
            }
        }
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let part = Inter::new(Layout::Whole).unwrap().first();
        for predictor in [Mv::default(), Mv { x: 3, y: -7 }, Mv { x: 8191, y: 2047 }] {
            let mut selected = None;
            for _ in 0..2 {
                PROBES.with(|count| count.set(0));
                RESCORES.with(|count| count.set(0));
                let value = search
                    .compact(&mut Motions::new(), part, predictor, &[], Pattern::Hexagon)
                    .unwrap();
                assert!(value.2.valid());
                assert!(value.2.difference(predictor).is_ok());
                assert!(PROBES.with(|count| count.get()) <= PART_PROBES);
                assert!((1..=3).contains(&RESCORES.with(|count| count.get())));
                if let Some(old) = selected {
                    assert_eq!(value, old);
                }
                selected = Some(value);
            }
        }
    }

    #[test]
    fn coalesced_motion_preserves_prediction_coefficients_and_probe_budget() {
        let mut reference = [
            FramePlane::new(64, 64).unwrap(),
            FramePlane::new(32, 32).unwrap(),
            FramePlane::new(32, 32).unwrap(),
        ];
        for plane in &mut reference {
            for (p, sample) in plane.data.iter_mut().enumerate() {
                *sample = (112 + (p / plane.width * 3 + p % plane.width * 5) % 32) as u8;
            }
        }
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [2, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        for phase in 0..4 {
            let a = Mv {
                x: phase,
                y: -phase,
            };
            let b = Mv {
                x: phase + 4,
                y: 4 - phase,
            };
            let c = Mv {
                x: phase + 8,
                y: -phase,
            };
            let d = Mv {
                x: phase,
                y: 8 - phase,
            };
            for (origin, picture) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let reference = Reference::of(&reference);
                let search = Search {
                    lists: [&[&reference, &reference], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: origin,
                    my: origin,
                    previous: 12,
                    colocated: None,
                    hint: None,
                };
                for (vectors, layout) in [
                    ([a, a, a, a], Layout::Whole),
                    ([a, a, b, b], Layout::Horizontal),
                    ([a, b, a, b], Layout::Vertical),
                    ([a, b, c, d], Layout::Sub([0; 4])),
                ] {
                    let mut original = Inter::new(Layout::Sub([0; 4])).unwrap();
                    for (part, mv) in original.parts.iter_mut().zip(vectors) {
                        part.mv = Short::of(mv);
                        part.refs[0] = picture;
                    }
                    original.derive(search.border).unwrap();
                    let mut bits = Bits::new(usize::MAX);
                    original.syntax(&mut bits, [2, 0]).unwrap();
                    PROBES.with(|count| count.set(0));
                    let mut merged = original.clone();
                    let merged_rate = search.coalesce(&mut merged).unwrap();
                    assert_eq!(merged_rate, search.header_rate(&merged).unwrap());
                    let mut merged_bits = Bits::new(usize::MAX);
                    merged.syntax(&mut merged_bits, [2, 0]).unwrap();
                    let merged_bits = merged_bits.len;
                    assert_eq!(PROBES.with(|count| count.get()), 0);
                    assert_eq!(merged.layout, layout);
                    assert!(motion::admitted(search.previous, merged.len));
                    let (kept, given) = (merged.motion().unwrap(), original.motion().unwrap());
                    assert_eq!((kept.vectors, kept.refs), (given.vectors, given.refs));
                    let before = search.evaluated(original).unwrap();
                    let after = search.evaluated(merged).unwrap();
                    assert_eq!(before.luma.tile.0, after.luma.tile.0);
                    assert_eq!(before.luma.levels, after.luma.levels);
                    assert_eq!(before.chroma.levels, after.chroma.levels);
                    assert_eq!(before.chroma.dc, after.chroma.dc);
                    for (a, b) in before.chroma.tiles.iter().zip(&after.chroma.tiles) {
                        assert_eq!(a.0, b.0);
                    }
                    assert_eq!(before.key.bits - after.key.bits, bits.len - merged_bits);
                    assert_eq!(
                        before.key.cost + decision.cost(0, after.key.rate).unwrap(),
                        after.key.cost + decision.cost(0, before.key.rate).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn split_search_runs_only_when_the_whole_prediction_leaves_a_large_satd() {
        let mut reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for plane in &mut reference {
            plane.data.fill(128);
        }
        let csources = [Tile::empty(), Tile::empty()];
        for (amplitude, searches) in [(4, 1), (60, 4)] {
            let mut source = Tile::empty();
            for y in 0..16 {
                for x in 0..16 {
                    source.0[Tile::at(x, y)] = if (x + y) % 2 == 0 {
                        128 + amplitude
                    } else {
                        128 - amplitude
                    };
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx: 0,
                my: 0,
                previous: 0,
                colocated: None,
                hint: None,
            };
            let whole = search
                .propose(
                    &mut Motions::new(),
                    Layout::Whole,
                    None,
                    &[],
                    Pattern::Hexagon,
                )
                .unwrap()
                .unwrap();
            assert_eq!(whole.rank > SPLIT_SATD << (28 / 6), searches == 4);
            SEARCHES.with(|count| count.set(0));
            search
                .candidates_best(&mut None, &mut Error::Coefficient)
                .unwrap();
            assert_eq!(SEARCHES.with(|count| count.get()), searches);
        }
    }

    #[test]
    fn settled_macroblocks_need_four_times_the_satd_before_the_split_search() {
        let mut reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for plane in &mut reference {
            plane.data.fill(128);
        }
        let csources = [Tile::empty(), Tile::empty()];
        let mut settled_between_bounds = false;
        for qp in [22, 28] {
            for (noise, spike) in (0..8).flat_map(|noise| [0, 4, 8, 12].map(|spike| (noise, spike)))
            {
                let mut state = 99u32;
                let mut source = Tile::empty();
                for y in 0..16 {
                    for x in 0..16 {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        let sample = (state % (2 * noise + 1)) as i32 - noise as i32;
                        let peak = if x < 4 && y < 4 && (x + y) % 2 == 0 {
                            spike
                        } else {
                            0
                        };
                        source.0[Tile::at(x, y)] = (128 + sample + peak) as u8;
                    }
                }
                let decision = Decision {
                    source: &source,
                    csources: &csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice: true,
                        b_slice: false,
                        active: [1, 0],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                    qp,
                    compact: false,
                    shifted: false,
                    pending_skip: 0,
                };
                let search = Search {
                    lists: [&[&Reference::of(&reference)], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: 0,
                    my: 0,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                let whole = search
                    .propose(
                        &mut Motions::new(),
                        Layout::Whole,
                        None,
                        &[],
                        Pattern::Hexagon,
                    )
                    .unwrap()
                    .unwrap();
                SEARCHES.with(|count| count.set(0));
                let scope = search
                    .candidates_best(&mut None, &mut Error::Coefficient)
                    .unwrap();
                let settled = scope == IntraScope::Sixteen;
                let bound = if settled { 4 * SPLIT_SATD } else { SPLIT_SATD } << (qp / 6);
                let expected = match scope {
                    IntraScope::None => 0,
                    _ => 1 + 3 * usize::from(whole.rank > bound),
                };
                assert_eq!(SEARCHES.with(|count| count.get()), expected);
                settled_between_bounds |=
                    settled && whole.rank > SPLIT_SATD << (qp / 6) && whole.rank <= bound;
            }
        }
        assert!(settled_between_bounds);
    }

    #[test]
    fn inter_syntax_floors_preserve_equal_bounds_and_skip_noncompetitive_trials() {
        let mut reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for plane in &mut reference {
            plane.data.fill(128);
        }
        let csources = [Tile::empty(), Tile::empty()];
        for (pixels, value, evaluations) in [(1, 129, 1), (1, 168, 2)] {
            let mut source = Tile::empty();
            for x in 0..pixels {
                source.0[Tile::at(x, 0)] = value;
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx: 0,
                my: 0,
                previous: 0,
                colocated: None,
                hint: None,
            };
            EVALUATIONS.with(|count| count.set(0));
            SEARCHES.with(|count| count.set(0));
            PROBES.with(|count| count.set(0));
            let mut best = None;
            let scope = search
                .candidates_best(&mut best, &mut Error::Coefficient)
                .unwrap();
            assert!(best.unwrap().inter.unwrap().skip);
            assert_eq!(EVALUATIONS.with(|count| count.get()), evaluations);
            let expected = if evaluations == 1 {
                IntraScope::None
            } else {
                IntraScope::Sixteen
            };
            assert_eq!(scope, expected);
            if evaluations == 1 {
                assert_eq!(SEARCHES.with(|count| count.get()), 0);
                assert_eq!(PROBES.with(|count| count.get()), 0);
            } else {
                assert_eq!(SEARCHES.with(|count| count.get()), 1);
                assert!(PROBES.with(|count| count.get()) > 0);
            }
            let floor = search
                .syntax_floor(&Inter::new(Layout::Whole).unwrap())
                .unwrap();
            assert!(
                search
                    .propose(
                        &mut Motions::new(),
                        Layout::Whole,
                        Some(floor - 1),
                        &[],
                        Pattern::Hexagon
                    )
                    .unwrap()
                    .is_none()
            );
            assert!(
                search
                    .propose(
                        &mut Motions::new(),
                        Layout::Whole,
                        Some(floor),
                        &[],
                        Pattern::Hexagon
                    )
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    fn intra_syntax_floor_skips_only_strictly_uncompetitive_construction() {
        let mut reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for plane in &mut reference {
            plane.data.fill(128);
        }
        let base = Tile::empty();
        let csources = [base.clone(), base.clone()];
        let mut source = base.clone();
        source.0[Tile::at(0, 0)] = 129;
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let mut estimate = decision.contexts.estimate();
        estimate.skip(decision.context.cabac(), false);
        estimate.intra_floor(false);
        let floor = decision.cost(0, estimate.rate).unwrap();
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let mut skip = Inter::new(Layout::Whole).unwrap();
        skip.skip = true;
        for equality in [false, true] {
            let mut seeded = search.evaluated(skip.clone()).unwrap();
            seeded.key.cost = if equality { floor } else { floor - 1 };
            let mut expected = Some(seeded.clone());
            if equality {
                consider(
                    &mut expected,
                    decision
                        .quick(
                            &base,
                            &csources,
                            intra_availability(search.border),
                            IntraScope::Quick(None),
                        )
                        .unwrap(),
                );
            }
            let mut best = Some(seeded);
            super::super::tests::INTRA_PAIRS.with(|count| count.set(0));
            decision
                .intra_best(
                    &base,
                    &csources,
                    intra_availability(search.border),
                    IntraScope::Quick(None),
                    &mut best,
                    &mut Error::Coefficient,
                )
                .unwrap();
            assert!(best.unwrap().key == expected.unwrap().key);
            assert_eq!(
                super::super::tests::INTRA_PAIRS.with(|count| count.get()),
                usize::from(equality)
            );
        }
    }

    const PART_PROBES: usize = 3 + 7 + 6 * HEXAGON_ROUNDS + 4 + 2 * SUBPEL_ROUNDS * 8;

    #[test]
    fn colocated_and_whole_block_seeds_reach_motion_beyond_the_pattern() {
        let (width, height) = (160, 32);
        let mut reference = [
            FramePlane::new(width, height).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
        ];
        let mut seed = 0x2545_f491u32;
        for sample in &mut reference[0].data {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *sample = (seed >> 24) as u8;
        }
        let far = Mv { x: 4 * 96, y: 0 };
        let mut source = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = reference[0].data[y * width + 16 + 96 + x];
            }
        }
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let moving = MotionMb {
            intra: false,
            vectors: [far; 16],
            ..MotionMb::default()
        };
        let intra = MotionMb::default();
        let chosen = |colocated, layout, seed: Option<Mv>| {
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx: 1,
                my: 0,
                previous: 0,
                colocated,
                hint: None,
            };
            let enclosing = seed.map(|mv| {
                let mut whole = Inter::new(Layout::Whole).unwrap();
                whole.set_first(mv);
                whole
            });
            let inter = search
                .propose(
                    &mut Motions::new(),
                    layout,
                    None,
                    &[enclosing.as_ref()],
                    Pattern::Hexagon,
                )
                .unwrap()
                .unwrap()
                .inter;
            inter.motion().unwrap().vectors
        };
        assert_eq!(chosen(Some(&moving), Layout::Whole, None), [far; 16]);
        assert_ne!(chosen(None, Layout::Whole, None), [far; 16]);
        assert_ne!(chosen(Some(&intra), Layout::Whole, None), [far; 16]);
        assert_eq!(chosen(None, Layout::Sub([0; 4]), Some(far)), [far; 16]);
        assert_ne!(chosen(None, Layout::Sub([0; 4]), None), [far; 16]);
    }

    #[test]
    fn halves_moving_apart_are_coded_as_two_partitions() {
        let (width, height) = (64, 48);
        let mut reference = [
            FramePlane::new(width, height).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
        ];
        for plane in &mut reference {
            let width = plane.width;
            for (p, sample) in plane.data.iter_mut().enumerate() {
                let (x, y) = ((p % width) as f64, (p / width) as f64);
                *sample = (128.0 + 60.0 * (x * 0.31).sin() + 50.0 * (y * 0.23).cos()
                    - 15.0 * ((x + 2.0 * y) * 0.13).sin()) as u8;
            }
        }
        let (mx, my) = (1, 1);
        for (layout, first, second) in [
            (Layout::Horizontal, Mv { x: 8, y: 0 }, Mv { x: -4, y: 4 }),
            (Layout::Vertical, Mv { x: 0, y: 4 }, Mv { x: 8, y: -4 }),
        ] {
            let mut source = Tile::empty();
            let mut csources = [Tile::empty(), Tile::empty()];
            let mut inter = Inter::new(layout).unwrap();
            inter.set_first(first);
            inter.parts[1].mv = Short::of(second);
            for part in inter.iter() {
                for y in part.y..part.y + part.height {
                    for x in part.x..part.x + part.width {
                        let at = (my * 16 + y) as i32 + part.mv.y / 4;
                        let column = (mx * 16 + x) as i32 + part.mv.x / 4;
                        source.0[Tile::at(x, y)] =
                            reference[0].data[at as usize * width + column as usize];
                    }
                }
                for (c, tile) in csources.iter_mut().enumerate() {
                    predict(
                        [&[&Reference::of(&reference)], &[]],
                        tile,
                        part,
                        mx,
                        my,
                        c + 1,
                    )
                    .unwrap();
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx,
                my,
                previous: 0,
                colocated: None,
                hint: None,
            };
            let mut best = None;
            search
                .candidates_best(&mut best, &mut Error::Coefficient)
                .unwrap();
            let chosen = best.unwrap().inter.unwrap();
            assert_eq!(chosen.layout, layout);
            assert_eq!(chosen.motion().unwrap(), inter.motion().unwrap());
        }
    }

    #[test]
    fn halves_from_different_lists_are_two_partitions_of_a_b_macroblock() {
        let (width, height) = (64, 48);
        let store = |phase: f64| {
            let mut planes = [
                FramePlane::new(width, height).unwrap(),
                FramePlane::new(width / 2, height / 2).unwrap(),
                FramePlane::new(width / 2, height / 2).unwrap(),
            ];
            for plane in &mut planes {
                let width = plane.width;
                for (p, sample) in plane.data.iter_mut().enumerate() {
                    let (x, y) = ((p % width) as f64, (p / width) as f64);
                    *sample = (128.0
                        + 60.0 * (x * 0.31 + phase).sin()
                        + 50.0 * (y * 0.23 - phase).cos()) as u8;
                }
            }
            Reference::of(&planes)
        };
        let (past, future) = (store(0.0), store(2.0));
        let lists: Refs<'_> = [&[&past], &[&future]];
        let (mx, my) = (1, 1);
        let mv = Mv { x: 8, y: 1 };
        let back = Mv { x: -4, y: 6 };
        for layout in [Layout::Horizontal, Layout::Vertical] {
            for order in [[motion::L0, motion::L1], [motion::L1, motion::L0]] {
                let want = Inter::b(layout, &order.map(|lists| (lists, mv, back))).unwrap();
                let mut source = Tile::empty();
                let mut csources = [Tile::empty(), Tile::empty()];
                predict_inter(
                    lists,
                    &want,
                    Some(&mut source),
                    Some(&mut csources),
                    (mx, my),
                )
                .unwrap();
                let decision = Decision {
                    source: &source,
                    csources: &csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice: false,
                        b_slice: true,
                        active: [1, 1],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(28, 1).unwrap(),
                    qp: 28,
                    compact: false,
                    shifted: false,
                    pending_skip: 0,
                };
                let search = Search {
                    lists,
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx,
                    my,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                let plan = search
                    .b_split(
                        &[search.in_list(0).unwrap(), search.in_list(1).unwrap()],
                        &mut Motions::new(),
                        layout,
                        [mv, back],
                        &search.border.direct(None).unwrap(),
                    )
                    .unwrap()
                    .unwrap();
                assert!(plan.inter.iter().eq(want.iter()));
                assert_eq!(
                    plan.luma.satd(&source, 0, 0, 16).unwrap(),
                    0,
                    "{layout:?} {order:?}"
                );
            }
        }
    }

    fn planes(sample_at: impl Fn(usize, usize) -> u8) -> Reference {
        let mut planes = [
            FramePlane::new(64, 48).unwrap(),
            FramePlane::new(32, 24).unwrap(),
            FramePlane::new(32, 24).unwrap(),
        ];
        for plane in &mut planes {
            let width = plane.width;
            for (p, sample) in plane.data.iter_mut().enumerate() {
                *sample = sample_at(p % width, p / width);
            }
        }
        Reference::of(&planes)
    }

    fn waves(phase: f64) -> Reference {
        planes(|x, y| {
            let (x, y) = (x as f64 * 0.31 + phase, y as f64 * 0.23 - phase);
            (128.0 + 60.0 * x.sin() + 50.0 * y.cos()) as u8
        })
    }

    /// The candidates of the macroblock at (1, 1) that were scored exactly,
    /// and the best of them.
    fn scored(lists: Refs<'_>, source: &Tile, csources: &[Tile; 2]) -> (usize, Inter) {
        let b_slice = !lists[1].is_empty();
        let decision = Decision {
            source,
            csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: !b_slice,
                b_slice,
                active: [1, b_slice.into()],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists,
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 1,
            my: 1,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let mut slots = Slots::seeded(None).unwrap();
        let (motions, refusal) = (&mut Motions::new(), &mut Error::Coefficient);
        EVALUATIONS.with(|count| count.set(0));
        if b_slice {
            search.b_candidates(&mut slots, motions, refusal)
        } else {
            search.candidates(&mut slots, motions, refusal)
        }
        .unwrap();
        let best = slots.best().unwrap().inter.clone().unwrap();
        (EVALUATIONS.with(|count| count.get()), best)
    }

    #[test]
    fn a_distant_second_finalist_is_scored_only_after_coded_chroma() {
        let past = waves(0.0);
        let mut halves = Inter::new(Layout::Vertical).unwrap();
        halves.parts[0].mv = Short::of(Mv { x: 12, y: 0 });
        halves.parts[1].mv = Short::of(Mv { x: -8, y: 4 });
        let mut source = Tile::empty();
        let mut csources = [Tile::empty(), Tile::empty()];
        let lists: Refs<'_> = [&[&past], &[]];
        predict_inter(
            lists,
            &halves,
            Some(&mut source),
            Some(&mut csources),
            (1, 1),
        )
        .unwrap();
        let (without, best) = scored(lists, &source, &csources);
        assert!(best.layout == Layout::Vertical);
        for tile in &mut csources {
            for sample in &mut tile.0 {
                *sample = sample.wrapping_add(40);
            }
        }
        let (with, best) = scored(lists, &source, &csources);
        assert!(best.layout == Layout::Vertical);
        assert_eq!((without, with), (3, 4));
    }

    #[test]
    fn a_close_second_finalist_is_scored() {
        let flat = planes(|_, _| 128);
        let mut source = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = if (x + y) % 2 == 0 { 188 } else { 68 };
            }
        }
        let mut csources = [Tile::empty(), Tile::empty()];
        for tile in &mut csources {
            tile.0.fill(128);
        }
        assert_eq!(scored([&[&flat], &[]], &source, &csources).0, 4);
    }

    #[test]
    fn the_direct_prediction_is_coded_only_while_its_satd_can_win() {
        let (past, future) = (waves(0.0), waves(2.0));
        let lists: Refs<'_> = [&[&past], &[&future]];
        let mut trials = [(0, false); 2];
        for (trial, mv) in trials.iter_mut().zip([Mv::default(), Mv { x: 24, y: 8 }]) {
            let moved = Inter::b(Layout::Whole, &[(motion::BI, mv, mv)]).unwrap();
            let mut source = Tile::empty();
            let mut csources = [Tile::empty(), Tile::empty()];
            predict_inter(
                lists,
                &moved,
                Some(&mut source),
                Some(&mut csources),
                (1, 1),
            )
            .unwrap();
            for (p, sample) in source.0.iter_mut().enumerate() {
                *sample = sample.wrapping_add((p * p % 23) as u8);
            }
            let (count, best) = scored(lists, &source, &csources);
            *trial = (count, best.direct && !best.skip);
        }
        assert_eq!(trials, [(4, true), (3, false)]);
    }

    #[test]
    fn an_even_change_of_brightness_does_not_leave_out_the_direct_prediction() {
        let noisy = planes(|x, y| (30 + 2 * x + (x * 7 + y * 13 + x * y * 5) % 17) as u8);
        let lists: Refs<'_> = [&[&noisy], &[&noisy]];
        let still = Inter::b(Layout::Whole, &[(motion::BI, Mv::default(), Mv::default())]).unwrap();
        let mut source = Tile::empty();
        let mut csources = [Tile::empty(), Tile::empty()];
        predict_inter(
            lists,
            &still,
            Some(&mut source),
            Some(&mut csources),
            (1, 1),
        )
        .unwrap();
        for sample in &mut source.0 {
            *sample += 40;
        }
        let (count, best) = scored(lists, &source, &csources);
        assert_eq!((count, best.direct, best.skip), (4, true, false));
    }

    #[test]
    fn diagonal_half_and_quarter_sample_motion_is_found_exactly() {
        let (width, height) = (64, 48);
        let mut reference = [
            FramePlane::new(width, height).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
        ];
        for plane in &mut reference {
            let width = plane.width;
            for (p, sample) in plane.data.iter_mut().enumerate() {
                let (x, y) = ((p % width) as f64, (p / width) as f64);
                *sample = (128.0 + 60.0 * (x * 0.31).sin() + 50.0 * (y * 0.23).cos()
                    - 15.0 * ((x + 2.0 * y) * 0.13).sin()) as u8;
            }
        }
        let (mx, my) = (1, 1);
        for target in [
            Mv { x: 6, y: 2 },
            Mv { x: -2, y: 6 },
            Mv { x: 5, y: -3 },
            Mv { x: -7, y: -1 },
        ] {
            let mut inter = Inter::new(Layout::Whole).unwrap();
            inter.set_first(target);
            let mut source = Tile::empty();
            let mut csources = [Tile::empty(), Tile::empty()];
            for (c, tile) in [&mut source].into_iter().chain(&mut csources).enumerate() {
                predict(
                    [&[&Reference::of(&reference)], &[]],
                    tile,
                    inter.first(),
                    mx,
                    my,
                    c,
                )
                .unwrap();
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx,
                my,
                previous: 0,
                colocated: None,
                hint: None,
            };
            let mut best = None;
            search
                .candidates_best(&mut best, &mut Error::Coefficient)
                .unwrap();
            let chosen = best.unwrap().inter.unwrap();
            assert_eq!(
                chosen.motion().unwrap(),
                inter.motion().unwrap(),
                "{target:?}"
            );
        }
    }

    #[test]
    fn batched_probes_match_one_probe_at_a_time() {
        compare_batched_probes((48, 48), (1, 1));
        // The columns and rows of the picture and of the macroblock differ.
        compare_batched_probes((48, 32), (2, 0));
    }

    fn compare_batched_probes((width, height): (usize, usize), (mx, my): (usize, usize)) {
        let mut reference = [
            FramePlane::new(width, height).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
        ];
        let mut seed = 0x2468_ace1u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for sample in &mut reference[0].data {
            *sample = (next() >> 24) as u8;
        }
        let mut source = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = (next() >> 24) as u8;
            }
        }
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(22, 1).unwrap(),
            qp: 22,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx,
            my,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let mut compared = 0;
        for (width, height) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
            let part = Part {
                width,
                height,
                ..Part::default()
            };
            for round in 0..64 {
                let predictor = Mv {
                    x: (next() % 33) as i32 - 16,
                    y: (next() % 33) as i32 - 16,
                };
                let mut batched = Table::new();
                let mut single = Table::new();
                for _ in 0..4 {
                    let len = 1 + next() as usize % 12;
                    let mvs: Vec<Mv> = (0..len)
                        .map(|_| match next() % 8 {
                            0 => Mv { x: 8192, y: 0 },
                            1 => predictor,
                            _ if round % 2 == 0 => Mv {
                                x: ((next() % 9) as i32 - 4) * 4,
                                y: ((next() % 9) as i32 - 4) * 4,
                            },
                            _ => Mv {
                                x: (next() % 33) as i32 - 16,
                                y: (next() % 33) as i32 - 16,
                            },
                        })
                        .collect();
                    search.probe(part, &mvs, predictor, &mut batched).unwrap();
                    for &mv in &mvs {
                        search.probe(part, &[mv], predictor, &mut single).unwrap();
                    }
                    assert_eq!(batched.len, single.len);
                    assert_eq!(batched.seen, single.seen);
                    assert_eq!(batched.ranked, single.ranked);
                    assert_eq!(batched.integer, single.integer);
                    compared += 1;
                }
                #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
                {
                    let vector = search.probing(part, predictor).unwrap();
                    assert_eq!(
                        vector.kernels.is_some(),
                        crate::simd::Avx2::detect().is_some()
                    );
                    let scalar = Probing {
                        kernels: None,
                        ..search.probing(part, predictor).unwrap()
                    };
                    // Planes that end after one block, so that the kernel
                    // refuses every batch.
                    let planes = &scalar.planes[..(part.height - 1) * scalar.stride + part.width];
                    let refused = Probing {
                        kernels: crate::simd::Avx2::detect().map(|simd| {
                            simd.probes(crate::simd::Area {
                                source: scalar.source,
                                source_stride: STRIDE,
                                planes,
                                stride: scalar.stride,
                                shape: (part.width, part.height),
                                starts: scalar.offsets.quarter,
                                origin: scalar.offsets.origin,
                                last: scalar.offsets.last,
                                predictor: [predictor.x, predictor.y],
                                rates: scalar.rates.rows().unwrap(),
                                weight: scalar.weight,
                            })
                            .unwrap()
                        }),
                        ..search.probing(part, predictor).unwrap()
                    };
                    for reach in [40, 9000] {
                        let mut mv = || Mv {
                            x: (next() % (2 * reach)) as i32 - reach as i32,
                            y: (next() % (2 * reach)) as i32 - reach as i32,
                        };
                        let mvs = [mv(), mv(), mv(), mv()];
                        assert_eq!(vector.keys(mvs), scalar.keys(mvs));
                        assert_eq!(refused.keys(mvs), scalar.keys(mvs));
                        if let Some(kernels) = &refused.kernels {
                            assert_eq!(
                                kernels.keys([mvs.map(|mv| mv.x), mvs.map(|mv| mv.y)]),
                                None
                            );
                        }
                        let (origin, mut a, mut b) = (mv(), Best::default(), Best::default());
                        let mut c = Best::default();
                        for step in [1, 2, 4] {
                            for batches in [&HEXAGON[..], &CROSS, &SQUARE] {
                                let want = scalar.ring(origin, step, batches, &mut b);
                                assert_eq!(vector.ring(origin, step, batches, &mut a), want);
                                assert_eq!(a.ranked, b.ranked);
                                assert_eq!(refused.ring(origin, step, batches, &mut c), want);
                                assert_eq!(c.ranked, b.ranked);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(compared, 7 * 64 * 4);
    }

    #[test]
    fn walks_find_the_best_of_a_search_that_scores_every_vector_once() {
        let mut seed = 0x1357_9bdfu32;
        let mut next = move |count: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) % count
        };
        let (mut moved, mut fractional, mut edges) = (0, 0, 0);
        for round in 0..60 {
            let mut reference = [
                FramePlane::new(64, 64).unwrap(),
                FramePlane::new(32, 32).unwrap(),
                FramePlane::new(32, 32).unwrap(),
            ];
            // Smooth texture, flat areas with many equal costs, or noise.
            let (fx, fy) = (3 + next(9) as i32, 3 + next(9) as i32);
            let sample = |x: i32, y: i32| match round % 3 {
                0 => (128 + (x * fx % 97 - 48) + (y * fy % 61 - 30)) as u8,
                1 => ((x / 8 + y / 8) % 3 * 60) as u8,
                _ => ((x * 7919 + y * 104_729) % 251) as u8,
            };
            for (p, value) in reference[0].data.iter_mut().enumerate() {
                *value = sample(p as i32 % 64, p as i32 / 64);
            }
            let (dx, dy) = (next(25) as i32 - 12, next(25) as i32 - 12);
            let mut source = Tile::empty();
            for y in 0..16 {
                for x in 0..16 {
                    let at = (x as i32 + 16 + dx, y as i32 + 16 + dy);
                    source.0[Tile::at(x, y)] = sample(at.0, at.1).wrapping_add(next(3) as u8);
                }
            }
            let csources = [Tile::empty(), Tile::empty()];
            let qp = [10, 22, 28, 40, 51][next(5) as usize];
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                qp,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx: 1,
                my: 1,
                previous: 0,
                colocated: None,
                hint: None,
            };
            for (width, height) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
                let part = Part {
                    width,
                    height,
                    ..Part::default()
                };
                for case in 0..24 {
                    let mut vector = |far: bool| match (far, next(4)) {
                        (true, 0) => Mv {
                            x: [-8192, -8190, 8189, 8191][next(4) as usize],
                            y: [-2048, -2045, 2044, 2047][next(4) as usize],
                        },
                        (_, 1) => Mv::default(),
                        _ => Mv {
                            x: next(97) as i32 - 48,
                            y: next(97) as i32 - 48,
                        },
                    };
                    let predictor = vector(case % 6 == 0);
                    let seeds: [Option<Mv>; 8] =
                        std::array::from_fn(|i| (i < case % 9).then(|| vector(case % 5 == 0)));
                    for pattern in [Pattern::Hexagon, Pattern::Refine] {
                        let walked = search.walk(part, predictor, &seeds, pattern).unwrap();
                        assert_eq!(
                            walked,
                            search
                                .reference_walk(part, predictor, &seeds, pattern)
                                .unwrap(),
                            "{round} {width}x{height} {predictor:?} {seeds:?}"
                        );
                        let best = walked[0].unwrap().mv();
                        moved += usize::from(best != predictor && best != Mv::default());
                        fractional += usize::from((best.x | best.y) & 3 != 0);
                        edges += usize::from(best.x.abs() > 8000);
                    }
                }
            }
        }
        assert!(
            moved > 5000 && fractional > 3000 && edges > 20,
            "{moved} {fractional} {edges}"
        );
    }

    /// Starts from any vector, macroblock and partition, over textures with
    /// long descents, equal costs and saturated costs.
    #[test]
    fn walks_from_any_vector_find_the_best_of_a_search_that_scores_every_vector_once() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: u64| {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n
        };
        let (mut edge, mut far, mut distinct, mut fractional) = (0, 0, 0, 0);
        for round in 0..120 {
            let (w, h) = [(16, 16), (64, 64), (256, 32), (32, 256)][next(4) as usize];
            let mut reference = [
                FramePlane::new(w, h).unwrap(),
                FramePlane::new(w / 2, h / 2).unwrap(),
                FramePlane::new(w / 2, h / 2).unwrap(),
            ];
            let (sx, sy) = (next(200) as i32 - 100, next(200) as i32 - 100);
            let kind = next(7);
            let seed = next(1 << 30) as i32;
            let sample = |x: i32, y: i32| -> u8 {
                match kind {
                    0 => 128,
                    1 => (128 + (x * sx + y * sy) / 40).clamp(0, 255) as u8,
                    2 => ((x / 8 + y / 8).rem_euclid(3) * 60) as u8,
                    3 => {
                        ((x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ seed) >> 7)
                            as u8
                    }
                    4 => {
                        if (x * x + y * y + seed % 97) % 5 < 2 {
                            0
                        } else {
                            255
                        }
                    }
                    5 => {
                        (((x - w as i32 / 3).pow(2) + (y - h as i32 / 2).pow(2)) / 9).min(255) as u8
                    }
                    _ => ((x % 4) * 40) as u8,
                }
            };
            for (p, value) in reference[0].data.iter_mut().enumerate() {
                *value = sample((p % w) as i32, (p / w) as i32);
            }
            let (mx, my) = (next(w as u64 / 16) as usize, next(h as u64 / 16) as usize);
            let (dx, dy) = (next(65) as i32 - 32, next(65) as i32 - 32);
            let noise = [0, 0, 2, 9][next(4) as usize];
            let mut source = Tile::empty();
            for y in 0..16 {
                for x in 0..16 {
                    let at = ((mx * 16 + x) as i32 + dx, (my * 16 + y) as i32 + dy);
                    source.0[Tile::at(x, y)] =
                        sample(at.0, at.1).wrapping_add(next(noise + 1) as u8);
                }
            }
            if round % 11 == 0 {
                source.0.fill(if round % 2 == 0 { 0 } else { 255 });
            }
            let csources = [Tile::empty(), Tile::empty()];
            let qp = 10 + next(42) as u8;
            let contexts = cabac::Contexts::new(qp, 1).unwrap();
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &contexts,
                qp,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let store = Reference::of(&reference);
            let list = [&store];
            let search = Search {
                lists: [&list, &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx,
                my,
                previous: 0,
                colocated: None,
                hint: None,
            };
            for (width, height) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
                for _ in 0..60 {
                    let part = Part {
                        x: next((16 / width) as u64) as usize * width,
                        y: next((16 / height) as u64) as usize * height,
                        width,
                        height,
                        ..Part::default()
                    };
                    let mut vector = || match next(8) {
                        0 => Mv {
                            x: next(16384) as i32 - 8192,
                            y: next(4096) as i32 - 2048,
                        },
                        1 => Mv {
                            x: [-8192 + next(12) as i32, 8191 - next(12) as i32][next(2) as usize],
                            y: [-2048 + next(12) as i32, 2047 - next(12) as i32][next(2) as usize],
                        },
                        2 => Mv {
                            x: [-8192 + next(9) as i32, 8191 - next(9) as i32][next(2) as usize],
                            y: next(9) as i32 - 4,
                        },
                        3 => Mv {
                            x: next(9) as i32 - 4,
                            y: [-2048 + next(9) as i32, 2047 - next(9) as i32][next(2) as usize],
                        },
                        4 => Mv::default(),
                        5 => Mv {
                            x: 4 * dx + next(9) as i32 - 4,
                            y: 4 * dy + next(9) as i32 - 4,
                        },
                        _ => Mv {
                            x: next(161) as i32 - 80,
                            y: next(161) as i32 - 80,
                        },
                    };
                    let predictor = vector();
                    let seeds: [Option<Mv>; 8] = std::array::from_fn(|_| {
                        let mv = vector();
                        (mv.x & 1 == 0).then_some(mv)
                    });
                    for pattern in [Pattern::Hexagon, Pattern::Refine] {
                        let walked = search.walk(part, predictor, &seeds, pattern);
                        let expected = search.reference_walk(part, predictor, &seeds, pattern);
                        assert_eq!(
                            walked, expected,
                            "{round} {width}x{height} {predictor:?} {seeds:?}"
                        );
                        let Ok(found) = walked else { continue };
                        let best = found[0].unwrap().mv();
                        edge += u32::from(best.x.abs() > 8180 || best.y.abs() > 2036);
                        far += u32::from(best.x.abs() > 100 || best.y.abs() > 100);
                        distinct += u32::from(found[1] != found[2] && found[0] != found[2]);
                        fractional += u32::from((best.x | best.y) & 3 != 0);
                    }
                }
            }
        }
        assert!(
            edge > 150 && far > 1500 && distinct > 1500 && fractional > 1500,
            "{edge} {far} {distinct} {fractional}"
        );
    }

    #[test]
    fn compact_search_bounds_probes_and_complete_inter_evaluations() {
        let reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        for previous in [0, 12, 15, 16] {
            let search = Search {
                lists: [&[&Reference::of(&reference)], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border::default(),
                mx: 0,
                my: 0,
                previous,
                colocated: None,
                hint: None,
            };
            PROBES.with(|count| count.set(0));
            EVALUATIONS.with(|count| count.set(0));
            let mut best = None;
            search
                .candidates_best(&mut best, &mut Error::Coefficient)
                .unwrap();
            assert!(PROBES.with(|count| count.get()) <= 9 * PART_PROBES);
            assert!(EVALUATIONS.with(|count| count.get()) <= 2 + FINALISTS);
            assert_eq!(best.is_some(), previous < 16);
            if let Some(best) = best {
                let inter = best.inter.unwrap();
                assert!(motion::admitted(previous, inter.len));
                assert!(matches!(
                    inter.layout,
                    Layout::Whole
                        | Layout::Horizontal
                        | Layout::Vertical
                        | Layout::Sub([0, 0, 0, 0])
                ));
            }
        }
        let zero = Tile([0; STRIDE * 18]);
        let zero_decision = Decision {
            source: &zero,
            ..decision
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &zero_decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let part = Inter::new(Layout::Whole).unwrap().first();
        for predictor in [
            Mv::default(),
            Mv { x: 3, y: -7 },
            Mv { x: -8192, y: -2048 },
            Mv { x: 8191, y: 2047 },
        ] {
            PROBES.with(|count| count.set(0));
            let selected = search
                .compact(&mut Motions::new(), part, predictor, &[], Pattern::Hexagon)
                .unwrap();
            assert_eq!(selected.2, predictor);
            assert!(PROBES.with(|count| count.get()) <= PART_PROBES);
            assert_eq!(
                search
                    .compact(&mut Motions::new(), part, predictor, &[], Pattern::Hexagon)
                    .unwrap(),
                selected
            );
        }
    }

    #[test]
    fn quiet_routes_match_fixed_division_and_coded_zero_levels() {
        let zero = |numerator: i64, divisor: i64, offset: i64| {
            12 * numerator.abs() + divisor * offset < 12 * divisor
        };
        let ac_zero = |block: &t::Forward, qp, offset, separate_dc| {
            block
                .coefficients()
                .iter()
                .enumerate()
                .skip(usize::from(separate_dc))
                .all(|(p, &value)| {
                    let weight =
                        (if p / 4 % 2 == 0 { 4 } else { 5 }) * (if p % 2 == 0 { 4 } else { 5 });
                    zero(
                        64 * i64::from(value),
                        weight * t::norm(qp, p).unwrap() * (1i64 << (qp / 6)),
                        offset,
                    )
                })
        };
        let mut reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for plane in &mut reference {
            plane.data.fill(128);
        }
        let base = Tile::empty();
        let cbases = [base.clone(), base.clone()];
        let available = IntraAvail {
            top: false,
            left: false,
            top_left: false,
            top_right: false,
        };
        let h = [[1, 1, 1, 1], [1, 1, -1, -1], [1, -1, -1, 1], [1, -1, 1, -1]];
        for qp in 0..=51 {
            for plane in 0..3 {
                for pattern in 0..6 {
                    for amplitude in 0..=32i32 {
                        let mut source = base.clone();
                        let mut csources = cbases.clone();
                        let n = if plane == 0 { 16 } else { 8 };
                        let changed = if plane == 0 {
                            &mut source
                        } else {
                            &mut csources[plane - 1]
                        };
                        for y in 0..n {
                            for x in 0..n {
                                let delta = match pattern {
                                    0 => amplitude,
                                    1 => {
                                        if (x / 4 + y / 4) % 2 == 0 {
                                            amplitude
                                        } else {
                                            -amplitude
                                        }
                                    }
                                    2 => {
                                        if x % 4 < 2 {
                                            amplitude
                                        } else {
                                            -amplitude
                                        }
                                    }
                                    3 => {
                                        if (x + y) % 2 == 0 {
                                            amplitude
                                        } else {
                                            -amplitude
                                        }
                                    }
                                    4 => {
                                        if x % 4 == 0 && y % 4 == 0 {
                                            amplitude
                                        } else {
                                            0
                                        }
                                    }
                                    _ => {
                                        if x < 4 && y < 4 {
                                            amplitude
                                        } else {
                                            0
                                        }
                                    }
                                };
                                changed.0[Tile::at(x, y)] = (128 + delta) as u8;
                            }
                        }
                        let mut inter_y = true;
                        let mut intra_four = true;
                        let mut intra_ac = true;
                        let mut sums = [0i64; 16];
                        for k in 0..16 {
                            let (x, y) = xy(k);
                            let block = base.forward(&source, x, y).unwrap();
                            sums[y / 4 * 4 + x / 4] = i64::from(block.dc());
                            inter_y &= ac_zero(&block, qp, 2, false);
                            intra_four &= ac_zero(&block, qp, 5, false);
                            intra_ac &= ac_zero(&block, qp, 5, true);
                        }
                        let step = t::norm(qp, 0).unwrap() << (qp / 6);
                        let mut intra_dc = true;
                        for row in &h {
                            for column in &h {
                                let mut dc = 0;
                                for y in 0..4 {
                                    for x in 0..4 {
                                        dc += row[y] * sums[y * 4 + x] * column[x];
                                    }
                                }
                                intra_dc &= zero(dc, step, 5);
                            }
                        }
                        let cqp = t::chroma_qp(qp);
                        let step = t::norm(cqp, 0).unwrap() << (cqp / 6);
                        let mut chroma_quiet = true;
                        for csource in &csources {
                            let mut sums = [0; 4];
                            for (k, sum) in sums.iter_mut().enumerate() {
                                let block = base.forward(csource, k % 2 * 4, k / 2 * 4).unwrap();
                                *sum = i64::from(block.dc());
                                chroma_quiet &= ac_zero(&block, cqp, 5, true);
                            }
                            let [a, b, c, d] = sums;
                            chroma_quiet &=
                                [a + b + c + d, a - b + c - d, a + b - c - d, a - b - c + d]
                                    .iter()
                                    .all(|&dc| zero(2 * dc, step, 5));
                        }
                        let decision = Decision {
                            source: &source,
                            csources: &csources,
                            context: MbContext {
                                top: None,
                                left: None,
                                p_slice: true,
                                b_slice: false,
                                active: [1, 0],
                                eight: false,
                            },
                            contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                            qp,
                            compact: false,
                            shifted: false,
                            pending_skip: 7,
                        };
                        let search = Search {
                            lists: [&[&Reference::of(&reference)], &[]],
                            index: 0,
                            distances: [1; REFERENCES],
                            list: 0,
                            decision: &decision,
                            border: Border::default(),
                            mx: 0,
                            my: 0,
                            previous: 0,
                            colocated: None,
                            hint: None,
                        };
                        let mut skip = Inter::new(Layout::Whole).unwrap();
                        skip.skip = true;
                        let skip = search.evaluated(skip).unwrap();
                        let quiet = search.quiet(&skip).unwrap();
                        assert_eq!(
                            quiet,
                            inter_y && chroma_quiet,
                            "QP {qp}, plane {plane}, pattern {pattern}, amplitude {amplitude}"
                        );
                        if quiet {
                            let coded = search
                                .evaluated(Inter::new(Layout::Whole).unwrap())
                                .unwrap();
                            assert!(coded.luma.levels.iter().flatten().all(|&v| v == 0));
                            assert!(
                                coded
                                    .chroma
                                    .levels
                                    .iter()
                                    .flatten()
                                    .flatten()
                                    .all(|&v| v == 0)
                            );
                            assert!(coded.chroma.dc.iter().flatten().all(|&v| v == 0));
                        }
                        if intra_four {
                            let coded = intra4(
                                &base,
                                &source,
                                available,
                                qp,
                                None,
                                None,
                                Trials::Shortlist,
                            )
                            .unwrap()
                            .1;
                            assert!(coded.levels.iter().flatten().all(|&v| v == 0));
                        }
                        if intra_ac && intra_dc {
                            let coded = intra16(&base, &source, available, 2, qp).unwrap();
                            assert!(coded.levels.iter().flatten().all(|&v| v == 0));
                            assert!(coded.dc.iter().all(|&v| v == 0));
                        }
                        if chroma_quiet {
                            let coded = chroma(&cbases, &csources, available, 0, cqp).unwrap();
                            assert!(coded.levels.iter().flatten().flatten().all(|&v| v == 0));
                            assert!(coded.dc.iter().flatten().all(|&v| v == 0));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn quiet_skip_avoids_search_only_when_every_component_quantizes_to_zero() {
        let reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        for qp in [10, 16, 28, 40, 51] {
            for changed in 0..7 {
                let mut source = Tile([0; STRIDE * 18]);
                let mut csources = [Tile([0; STRIDE * 18]), Tile([0; STRIDE * 18])];
                let (plane, value, size) = if changed < 4 {
                    (changed, 1, 1)
                } else {
                    (changed - 3, 255, 4)
                };
                for y in 0..size {
                    for x in 0..size {
                        let at = Tile::at(3 + x, 3 + y);
                        match plane {
                            0 => {}
                            1 => source.0[at] = value,
                            _ => csources[plane - 2].0[at] = value,
                        }
                    }
                }
                let decision = Decision {
                    source: &source,
                    csources: &csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice: true,
                        b_slice: false,
                        active: [1, 0],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                    qp,
                    compact: false,
                    shifted: false,
                    pending_skip: 7,
                };
                let search = Search {
                    lists: [&[&Reference::of(&reference)], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: 0,
                    my: 0,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                let mut best = None;
                SEARCHES.with(|count| count.set(0));
                let scope = search
                    .candidates_best(&mut best, &mut Error::Coefficient)
                    .unwrap();
                let count = SEARCHES.with(|count| count.get());
                assert_eq!(count == 0, changed < 4, "{qp} {changed}");
                assert_eq!(scope == IntraScope::None, changed < 4);
                if changed < 4 {
                    assert!(best.as_ref().unwrap().inter.as_ref().unwrap().skip);
                }
                if changed == 0 {
                    let best = best.unwrap();
                    assert_eq!(best.luma.tile.error(&source, 0, 0, 16).unwrap(), 0);
                    for (actual, expected) in best.chroma.tiles.iter().zip(&csources) {
                        assert_eq!(actual.error(expected, 0, 0, 8).unwrap(), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn direct_reference_regions_match_sampled_windows_at_every_phase_and_edge() {
        let mut reference = FramePlane::new(48, 48).unwrap();
        for (p, v) in reference.data.iter_mut().enumerate() {
            *v = ((p * 197 + p / 48 * 31) % 256) as u8;
        }
        let store = Reference::of(&[reference.clone(), reference.clone(), reference.clone()]);
        for chroma in [false, true] {
            let (scale, divisor, margin, extra) = if chroma { (2, 8, 0, 1) } else { (1, 4, 2, 5) };
            for size in [4, 8, 16] {
                for origin in [0, 1, 2] {
                    for base in [-64, -8, 0, 8, 64] {
                        for xf in 0..divisor {
                            for yf in 0..divisor {
                                let part = Part {
                                    width: size,
                                    height: size,
                                    mv: Mv {
                                        x: base + xf,
                                        y: -base + yf,
                                    },
                                    ..Part::default()
                                };
                                let mut actual = Tile::empty();
                                predict(
                                    [&[&store], &[]],
                                    &mut actual,
                                    part,
                                    origin,
                                    origin,
                                    usize::from(chroma),
                                )
                                .unwrap();
                                let (ix, iy) = (
                                    (origin * 16 / scale) as i32 + part.mv.x.div_euclid(divisor)
                                        - margin,
                                    (origin * 16 / scale) as i32 + part.mv.y.div_euclid(divisor)
                                        - margin,
                                );
                                let n = size / scale;
                                let mut window = [0; 21 * 21];
                                for y in 0..n + extra {
                                    for x in 0..n + extra {
                                        window[y * 21 + x] =
                                            reference.sample(ix + x as i32, iy + y as i32).unwrap();
                                    }
                                }
                                let mut expected = Tile::empty();
                                let src = Block::new(&window, 0, 21, n + extra, n + extra).unwrap();
                                let dst =
                                    BlockMut::new(&mut expected.0, Tile::at(0, 0), STRIDE, n, n)
                                        .unwrap();
                                if chroma {
                                    Scalar.chroma_mc(dst, src, xf as u8, yf as u8);
                                } else {
                                    Scalar.luma_mc(dst, src, xf as u8, yf as u8);
                                }
                                assert_eq!(actual.0, expected.0);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn plane_predictions_and_scores_match_clamped_interpolation_past_the_border() {
        let noise = |width: usize, height: usize, seed: u32| {
            let mut plane = FramePlane::new(width, height).unwrap();
            let mut state = seed;
            for v in &mut plane.data {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *v = (state >> 24) as u8;
            }
            plane
        };
        let planes = [noise(48, 32, 1), noise(24, 16, 2), noise(24, 16, 3)];
        let stale = [noise(48, 32, 4), noise(24, 16, 5), noise(24, 16, 6)];
        let fresh = Reference::of(&planes);
        let reused = Reference::build(Some(Reference::of(&stale)), &planes, 3);
        let mut source = Tile::empty();
        for (p, v) in source.0.iter_mut().enumerate() {
            *v = (p * 37 % 251) as u8;
        }
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let edges = |extent: i32| {
            [
                -300, -53, -52, -51, -36, -35, -34, -33, -32, -31, -22, -21, -20, -19, -18, -6, -3,
                -1, 0, 1,
            ]
            .into_iter()
            .chain(
                [
                    -17, -16, -5, -2, -1, 0, 1, 2, 3, 13, 14, 15, 16, 17, 18, 31, 32, 33, 300,
                ]
                .map(|d| extent + d),
            )
            .collect::<Vec<i32>>()
        };
        for reference in [&fresh, &reused] {
            for (width, height) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
                let part = Part {
                    x: 16 - width,
                    y: 16 - height,
                    width,
                    height,
                    ..Part::default()
                };
                let search = Search {
                    lists: [&[reference], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: 1,
                    my: 0,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                for ix in edges(48) {
                    for iy in edges(32).into_iter().step_by(3) {
                        for f in 0..16 {
                            let (xf, yf) = (f % 4, f / 4);
                            let mv = Mv {
                                x: (ix - (16 + part.x) as i32) * 4 + xf,
                                y: (iy - part.y as i32) * 4 + yf,
                            };
                            let mut window = [0; 21 * 21];
                            for y in 0..height + 5 {
                                for x in 0..width + 5 {
                                    window[y * 21 + x] = planes[0]
                                        .sample(ix - 2 + x as i32, iy - 2 + y as i32)
                                        .unwrap();
                                }
                            }
                            let mut expected = Tile::empty();
                            Scalar.luma_mc(
                                BlockMut::new(
                                    &mut expected.0,
                                    Tile::at(part.x, part.y),
                                    STRIDE,
                                    width,
                                    height,
                                )
                                .unwrap(),
                                Block::new(&window, 0, 21, width + 5, height + 5).unwrap(),
                                xf as u8,
                                yf as u8,
                            );
                            let mut actual = Tile::empty();
                            predict(
                                [&[reference], &[]],
                                &mut actual,
                                Part { mv, ..part },
                                1,
                                0,
                                0,
                            )
                            .unwrap();
                            assert_eq!(
                                actual.0, expected.0,
                                "{width}x{height} at ({ix}, {iy}) phase {f}"
                            );
                            let rate =
                                search.motion_rate(part, mv.difference(Mv::default()).unwrap());
                            let mut sad = 0;
                            for y in part.y..part.y + height {
                                for x in part.x..part.x + width {
                                    sad += u64::from(
                                        source.0[Tile::at(x, y)]
                                            .abs_diff(expected.0[Tile::at(x, y)]),
                                    );
                                }
                            }
                            assert_eq!(
                                search
                                    .score(part, mv, Mv::default(), &mut Table::new())
                                    .unwrap(),
                                Some((sad + search.motion_cost(rate).unwrap(), rate, mv))
                            );
                        }
                    }
                }
                for ix in edges(24) {
                    for iy in edges(16).into_iter().step_by(2) {
                        for f in 0..64 {
                            let (xf, yf) = (f % 8, f / 8);
                            let (x, y) = (part.x / 2, part.y / 2);
                            let (w, h) = (width / 2, height / 2);
                            let mv = Mv {
                                x: (ix - (8 + x) as i32) * 8 + xf,
                                y: (iy - y as i32) * 8 + yf,
                            };
                            for c in [1, 2] {
                                let mut window = [0; 21 * 21];
                                for j in 0..h + 1 {
                                    for i in 0..w + 1 {
                                        window[j * 21 + i] =
                                            planes[c].sample(ix + i as i32, iy + j as i32).unwrap();
                                    }
                                }
                                let mut expected = Tile::empty();
                                Scalar.chroma_mc(
                                    BlockMut::new(&mut expected.0, Tile::at(x, y), STRIDE, w, h)
                                        .unwrap(),
                                    Block::new(&window, 0, 21, w + 1, h + 1).unwrap(),
                                    xf as u8,
                                    yf as u8,
                                );
                                let mut actual = Tile::empty();
                                predict(
                                    [&[reference], &[]],
                                    &mut actual,
                                    Part { mv, ..part },
                                    1,
                                    0,
                                    c,
                                )
                                .unwrap();
                                assert_eq!(
                                    actual.0, expected.0,
                                    "chroma {c} {w}x{h} at ({ix}, {iy}) phase {f}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn integer_scores_match_sampled_sad_for_rectangles_and_outlying_seeds() {
        let mut reference = [
            FramePlane::new(48, 48).unwrap(),
            FramePlane::new(24, 24).unwrap(),
            FramePlane::new(24, 24).unwrap(),
        ];
        for (p, v) in reference[0].data.iter_mut().enumerate() {
            *v = ((p * 197 + p / 48 * 31) % 256) as u8;
        }
        let mut source = Tile::empty();
        for (p, v) in source.0.iter_mut().enumerate() {
            *v = (p % 256) as u8;
        }
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        for (width, height) in [(4, 4), (4, 8), (8, 4), (16, 8), (8, 16), (16, 16)] {
            let part = Part {
                width,
                height,
                ..Part::default()
            };
            for origin in [0, 1, 2] {
                let search = Search {
                    lists: [&[&Reference::of(&reference)], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: origin,
                    my: origin,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                for x in [-8192, -64, -4, 0, 4, 64, 8188] {
                    for y in [-2048, -64, -4, 0, 4, 64, 2044] {
                        let mv = Mv { x, y };
                        let predictor = Mv { x: -3, y: 7 };
                        let rate = search.motion_rate(part, mv.difference(predictor).unwrap());
                        let mut sad = 0u64;
                        for j in 0..height {
                            for i in 0..width {
                                let b = reference[0]
                                    .sample(
                                        (origin * 16 + i) as i32 + x / 4,
                                        (origin * 16 + j) as i32 + y / 4,
                                    )
                                    .unwrap();
                                sad += u64::from(source.0[Tile::at(i, j)].abs_diff(b));
                            }
                        }
                        assert_eq!(
                            search
                                .score(part, mv, predictor, &mut Table::new())
                                .unwrap(),
                            Some((sad + search.motion_cost(rate).unwrap(), rate, mv))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn row_cutoffs_preserve_complete_scores_rankings_and_integer_centres() {
        let mut rejected = 0;
        for textured in [false, true] {
            let mut reference = [
                FramePlane::new(32, 32).unwrap(),
                FramePlane::new(16, 16).unwrap(),
                FramePlane::new(16, 16).unwrap(),
            ];
            let mut source = Tile::empty();
            let csources = [Tile::empty(), Tile::empty()];
            if textured {
                for (p, value) in reference[0].data.iter_mut().enumerate() {
                    *value = ((p * 71 + p / 32 * 19) % 256) as u8;
                }
                for y in 0..16 {
                    for x in 0..16 {
                        source.0[Tile::at(x, y)] = ((x * 17 + y * 43) % 256) as u8;
                    }
                }
            }
            for qp in [10, 16, 28, 40, 51] {
                let decision = Decision {
                    source: &source,
                    csources: &csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice: true,
                        b_slice: false,
                        active: [1, 0],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                    qp,
                    compact: false,
                    shifted: false,
                    pending_skip: 0,
                };
                for origin in [0, 1] {
                    let search = Search {
                        lists: [&[&Reference::of(&reference)], &[]],
                        index: 0,
                        distances: [1; REFERENCES],
                        list: 0,
                        decision: &decision,
                        border: Border::default(),
                        mx: origin,
                        my: origin,
                        previous: 0,
                        colocated: None,
                        hint: None,
                    };
                    for (width, height) in
                        [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)]
                    {
                        let part = Part {
                            width,
                            height,
                            ..Part::default()
                        };
                        for predictor in
                            [Mv::default(), Mv { x: 3, y: -7 }, Mv { x: 8191, y: 2047 }]
                        {
                            let mut probes = vec![Mv::default(), predictor];
                            for x in [-8, -4, 0, 4, 8] {
                                for y in [-8, -4, 0, 4, 8] {
                                    probes.push(Mv { x, y });
                                }
                            }
                            for x in -3..=3 {
                                for y in -3..=3 {
                                    probes.push(Mv { x, y });
                                }
                            }
                            probes.extend([Mv { x: -8192, y: -2048 }, Mv { x: 8191, y: 2047 }]);
                            let mut actual = Table::new();
                            let mut expected = Table::new();
                            for &mv in probes.iter().chain(probes.iter().rev()) {
                                let complete = search
                                    .score(part, mv, predictor, &mut Table::new())
                                    .unwrap()
                                    .unwrap();
                                let bounded =
                                    search.score(part, mv, predictor, &mut actual).unwrap();
                                if !expected.seen.iter().flatten().any(|value| value.is(mv)) {
                                    expected.insert(probed(complete)).unwrap();
                                }
                                if let Some(value) = bounded {
                                    assert_eq!(value, complete);
                                } else {
                                    rejected += 1;
                                    assert!(complete.0 > expected.ranked[3].unwrap().score());
                                    assert!(complete.0 > expected.integer.unwrap().score());
                                }
                                assert_eq!(actual.ranked, expected.ranked);
                                assert_eq!(actual.integer, expected.integer);
                            }
                            assert_eq!(
                                actual.finalists(predictor).unwrap(),
                                expected.finalists(predictor).unwrap()
                            );
                        }
                    }
                }
            }
        }
        assert!(rejected > 0);
    }

    #[test]
    fn score_cutoffs_protect_integer_centres_and_equal_cost_ties() {
        let reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        let source = Tile([0; STRIDE * 18]);
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(10, 1).unwrap(),
            qp: 10,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let part = Inter::new(Layout::Whole).unwrap().first();
        let mut motions = Table::new();
        motions.insert(probed((200, 2, Mv::default()))).unwrap();
        for x in 1..=4 {
            motions
                .insert(probed((x as u64, 2, Mv { x, y: 1 })))
                .unwrap();
        }
        let candidate = search
            .score(part, Mv { x: 4, y: 0 }, Mv::default(), &mut motions)
            .unwrap()
            .unwrap();
        assert_eq!(motions.integer, Some(probed(candidate)));
        assert!(candidate.0 > motions.ranked[3].unwrap().score());

        let mv = Mv { x: -4, y: 0 };
        let rate = search.motion_rate(part, mv);
        let cost = search.motion_cost(rate).unwrap();
        let mut motions = Table::new();
        motions
            .insert(probed((cost / 2, 2, Mv::default())))
            .unwrap();
        for y in 1..=3 {
            motions
                .insert(probed((cost, rate, Mv { x: 3, y })))
                .unwrap();
        }
        assert_eq!(
            search.score(part, mv, Mv::default(), &mut motions).unwrap(),
            Some((cost, rate, mv))
        );
        assert!(motions.ranked.contains(&Some(probed((cost, rate, mv)))));

        let shifted = Decision {
            shifted: true,
            ..decision
        };
        let search = Search {
            decision: &shifted,
            ..search
        };
        let weight = t::absolute_rate_weight(10).unwrap();
        let probing = search.probing(part, Mv::default()).unwrap();
        assert_eq!(probing.weight, 3 * weight);
        assert_eq!(
            search.motion_cost(rate).unwrap(),
            satd_rate(3 * weight, rate)
        );
    }

    #[test]
    fn motion_bits_count_three_times_in_a_shifted_picture_alone() {
        use crate::lookahead::Brightness;
        let (width, height) = (96, 64);
        let encoder = Encoder::with_threads(
            crate::Settings {
                width,
                height,
                frame_rate: Default::default(),
                sample_aspect_ratio: Default::default(),
                colour: crate::Colour {
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    full_range: false,
                    chroma_location: 0,
                },
                rate_mode: crate::RateMode::FixedQp(28),
                deblocking: Deblocking::Enabled,
                gop: crate::Gop::Fixed { idr_interval: 250 },
            },
            crate::Limits::default(),
            1,
        )
        .unwrap();
        let mut planes = [
            FramePlane::new(width, height).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
            FramePlane::new(width / 2, height / 2).unwrap(),
        ];
        for plane in &mut planes {
            plane.data.fill(128);
        }
        for (at, sample) in planes[0].data.iter_mut().enumerate() {
            let noise = (at as u32 + 1).wrapping_mul(2_654_435_761) >> 24;
            *sample = (40 + at % width + at / width / 2 + noise as usize % 12) as u8;
        }
        let y: Vec<u8> = planes[0].data.iter().map(|sample| sample + 6).collect();
        let reference = Reference::of(&planes);
        let list = [&reference];
        let vectors = |b, compact, brightness| {
            let coded = picture(
                &encoder,
                Job {
                    input: Picture {
                        y: Plane::new(&y, width, width, height).unwrap(),
                        cb: Plane::new(&planes[1].data, width / 2, width / 2, height / 2).unwrap(),
                        cr: Plane::new(&planes[2].data, width / 2, width / 2, height / 2).unwrap(),
                    },
                    slice: syntax::Slice {
                        idr: false,
                        b,
                        reference: !b,
                        release: false,
                        keep: None,
                        dropped: None,
                        forget: false,
                        active: [1, u8::from(b)],
                        order: 1,
                        id: 0,
                        frame_num: 1,
                        qp: 28,
                        compact,
                        brightness,
                        eight: false,
                    },
                    refs: [&list, if b { &list } else { &[] }],
                    distances: [1; REFERENCES],
                    colocated: &[],
                    hints: &[],
                    spare: None,
                    reference: None,
                },
            )
            .unwrap();
            coded
                .motion
                .iter()
                .flat_map(|motion| motion.vectors.into_iter().chain(motion.back))
                .filter(|vector| *vector != Mv::default())
                .count()
        };
        for b in [false, true] {
            let different = vectors(b, false, Brightness::Different);
            assert_eq!(vectors(b, false, Brightness::Same), different);
            assert!(vectors(b, false, Brightness::Shifted) < different);
            // Coded for size, no picture spends bits on this.
            assert_eq!(
                vectors(b, true, Brightness::Shifted),
                vectors(b, true, Brightness::Different)
            );
        }
    }

    #[test]
    fn cheap_finalists_keep_protected_seeds_and_deterministic_ties() {
        let mut motions = Table::new();
        let predictor = Mv { x: 80, y: 0 };
        for (cost, mv) in [
            (100, Mv::default()),
            (90, predictor),
            (10, Mv { x: 4, y: 0 }),
            (10, Mv { x: 0, y: 4 }),
            (10, Mv { x: -4, y: 0 }),
            (10, Mv { x: 0, y: -4 }),
        ] {
            motions.insert(probed((cost, 2, mv))).unwrap();
        }
        assert_eq!(
            motions.ranked.map(|value| value.unwrap().mv()),
            [
                Mv { x: -4, y: 0 },
                Mv { x: 0, y: -4 },
                Mv { x: 0, y: 4 },
                Mv { x: 4, y: 0 },
            ]
        );
        let finalists = motions.finalists(predictor).unwrap();
        assert_eq!(finalists.iter().flatten().count(), 6);
        assert_eq!(finalists[4], Some(Mv::default()));
        assert_eq!(finalists[5], Some(predictor));
    }

    #[test]
    fn cheap_probes_are_bounded_distinct_and_preserve_motion_endpoints() {
        let reference = [
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(8, 8).unwrap(),
            FramePlane::new(8, 8).unwrap(),
        ];
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[&Reference::of(&reference)], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let part = Inter::new(Layout::Whole).unwrap().first();
        for predictor in [
            Mv::default(),
            Mv { x: 72, y: -80 },
            Mv { x: 3, y: -7 },
            Mv { x: -8192, y: -2048 },
            Mv { x: 8191, y: 2047 },
        ] {
            let motions = search.motions(part, predictor).unwrap();
            assert!(motions.len <= 99);
            let vectors: Vec<_> = motions
                .seen
                .iter()
                .flatten()
                .map(|value| value.mv())
                .collect();
            let distinct: std::collections::BTreeSet<_> = vectors.iter().copied().collect();
            assert_eq!(vectors.len(), distinct.len());
            assert!(vectors.iter().all(|mv| mv.valid()));
            let finalists = motions.finalists(predictor).unwrap();
            assert!(finalists.iter().flatten().count() <= 6);
            assert!(finalists.contains(&Some(Mv::default())));
            assert!(finalists.contains(&Some(predictor)));
            assert_eq!(
                motions.ranked,
                search.motions(part, predictor).unwrap().ranked
            );
        }
    }

    #[test]
    fn cached_finalists_match_complete_trials_for_all_partition_shapes() {
        let mut reference = [
            FramePlane::new(32, 32).unwrap(),
            FramePlane::new(16, 16).unwrap(),
            FramePlane::new(16, 16).unwrap(),
        ];
        for (c, plane) in reference.iter_mut().enumerate() {
            for (p, value) in plane.data.iter_mut().enumerate() {
                *value = ((p * 37 + p / 7 * 11 + c * 29) % 256) as u8;
            }
        }
        let mut source = Tile::empty();
        let mut csources = [Tile::empty(), Tile::empty()];
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = ((x * 13 + y * 43) % 256) as u8;
            }
        }
        for (c, tile) in csources.iter_mut().enumerate() {
            for y in 0..8 {
                for x in 0..8 {
                    tile.0[Tile::at(x, y)] = ((x * 41 + y * 17 + c * 67) % 256) as u8;
                }
            }
        }
        let context = MbContext {
            top: None,
            left: None,
            p_slice: true,
            b_slice: false,
            active: [1, 0],
            eight: false,
        };
        for qp in [10, 16, 28, 40, 51] {
            let decision = Decision {
                source: &source,
                csources: &csources,
                context,
                contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                qp,
                compact: false,
                shifted: false,
                pending_skip: 7,
            };
            for corner in [0, 1] {
                let search = Search {
                    lists: [&[&Reference::of(&reference)], &[]],
                    index: 0,
                    distances: [1; REFERENCES],
                    list: 0,
                    decision: &decision,
                    border: Border::default(),
                    mx: corner,
                    my: corner,
                    previous: 0,
                    colocated: None,
                    hint: None,
                };
                for layout in [
                    Layout::Whole,
                    Layout::Horizontal,
                    Layout::Vertical,
                    Layout::Sub([0; 4]),
                    Layout::Sub([1; 4]),
                    Layout::Sub([2; 4]),
                    Layout::Sub([3; 4]),
                    Layout::Sub([3, 2, 1, 0]),
                ] {
                    let mut base = Inter::new(layout).unwrap();
                    for (i, part) in base.parts.iter_mut().take(base.len).enumerate() {
                        part.mv = Short::of(Mv {
                            x: i as i32 % 7 - 3,
                            y: i as i32 % 5 - 2,
                        });
                    }
                    for index in 0..base.len {
                        let prepared = search.prepare(&base, index).unwrap();
                        for mv in [Mv::default(), Mv { x: -7, y: 5 }, Mv { x: 8191, y: -2048 }] {
                            let mut trial = base.clone();
                            trial.parts[index].mv = Short::of(mv);
                            let complete = search.evaluated(trial.clone());
                            let cached = search.evaluate_part(trial, index, &prepared);
                            match (complete, cached) {
                                (Ok(complete), Ok(cached)) => {
                                    assert!(complete.key == cached.key);
                                    assert_eq!(complete.luma.tile.0, cached.luma.tile.0);
                                    assert_eq!(complete.luma.levels, cached.luma.levels);
                                    assert_eq!(complete.chroma.dc, cached.chroma.dc);
                                    assert_eq!(complete.chroma.levels, cached.chroma.levels);
                                    for (a, b) in
                                        complete.chroma.tiles.iter().zip(&cached.chroma.tiles)
                                    {
                                        assert_eq!(a.0, b.0);
                                    }
                                    let mut a = Bits::new(4096);
                                    let mut b = Bits::new(4096);
                                    for (bits, candidate) in
                                        [(&mut a, &complete), (&mut b, &cached)]
                                    {
                                        macroblock(
                                            bits,
                                            &candidate.luma,
                                            &candidate.chroma,
                                            candidate.inter.as_ref(),
                                            context,
                                        )
                                        .unwrap();
                                    }
                                    assert_eq!(a.nal(0x41).unwrap(), b.nal(0x41).unwrap());
                                }
                                (Err(a), Err(b)) => assert_eq!(a, b),
                                _ => panic!("cached trial differs from complete evaluation"),
                            }
                        }
                    }
                }
            }
        }
    }

    fn settings(deblocking: Deblocking) -> Settings {
        Settings {
            frame_rate: Default::default(),
            sample_aspect_ratio: Default::default(),
            width: 16,
            height: 16,
            rate_mode: crate::RateMode::FixedQp(28),
            deblocking,
            gop: Gop::Fixed { idr_interval: 32 },
            colour: Colour {
                full_range: false,
                primaries: 1,
                transfer: 1,
                matrix: 1,
                chroma_location: 0,
            },
        }
    }

    struct Reader {
        bytes: Vec<u8>,
        bit: usize,
    }
    impl Reader {
        fn new(nal: &[u8]) -> Self {
            let mut bytes = Vec::new();
            let mut zeros = 0;
            for &b in &nal[1..] {
                if zeros == 2 && b == 3 {
                    zeros = 0;
                    continue;
                }
                bytes.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            }
            Self { bytes, bit: 0 }
        }
        fn u(&mut self, n: usize) -> u32 {
            let mut value = 0;
            for _ in 0..n {
                value = value * 2 + u32::from((self.bytes[self.bit / 8] >> (7 - self.bit % 8)) & 1);
                self.bit += 1;
            }
            value
        }
        fn ue(&mut self) -> u32 {
            let mut n = 0;
            while self.u(1) == 0 {
                n += 1;
                assert!(n < 32);
            }
            (1 << n) - 1 + self.u(n)
        }
        fn se(&mut self) -> i32 {
            let v = self.ue();
            if v % 2 == 0 {
                -(v as i32 / 2)
            } else {
                (v as i32 + 1) / 2
            }
        }
    }

    #[test]
    fn every_luma_and_chroma_phase_uses_euclidean_negative_coordinates() {
        let mut reference = FramePlane::new(16, 16).unwrap();
        for (p, v) in reference.data.iter_mut().enumerate() {
            *v = (32 + p % 16 * 4 + p / 16 * 8) as u8;
        }
        let store = Reference::of(&[reference.clone(), reference.clone(), reference.clone()]);
        for xf in 0..4 {
            for yf in 0..4 {
                let mut tile = Tile::empty();
                let part = Part {
                    x: 4,
                    y: 4,
                    width: 4,
                    height: 4,
                    mv: Mv {
                        x: -4 + xf,
                        y: -4 + yf,
                    },
                    ..Part::default()
                };
                predict([&[&store], &[]], &mut tile, part, 0, 0, 0).unwrap();
                for j in 0..4 {
                    for i in 0..4 {
                        assert_eq!(
                            tile.0[Tile::at(4 + i, 4 + j)],
                            (32 + (3 + i) * 4 + (3 + j) * 8 + xf as usize + yf as usize * 2) as u8
                        );
                    }
                }
            }
        }
        for (p, v) in reference.data.iter_mut().enumerate() {
            *v = (p % 16 * 8 + p / 16 * 8) as u8;
        }
        let store = Reference::of(&[reference.clone(), reference.clone(), reference.clone()]);
        for xf in 0..8 {
            for yf in 0..8 {
                let mut tile = Tile::empty();
                let part = Part {
                    x: 4,
                    y: 4,
                    width: 4,
                    height: 4,
                    mv: Mv {
                        x: -8 + xf,
                        y: -8 + yf,
                    },
                    ..Part::default()
                };
                predict([&[&store], &[]], &mut tile, part, 0, 0, 1).unwrap();
                for j in 0..2 {
                    for i in 0..2 {
                        assert_eq!(
                            tile.0[Tile::at(2 + i, 2 + j)],
                            ((1 + i) * 8 + (1 + j) * 8 + xf as usize + yf as usize) as u8
                        );
                    }
                }
            }
        }
        for chroma in [false, true] {
            for mv in [Mv { x: -8192, y: -2048 }, Mv { x: 8191, y: 2047 }] {
                let mut tile = Tile::empty();
                predict(
                    [&[&store], &[]],
                    &mut tile,
                    Part {
                        width: 16,
                        height: 16,
                        mv,
                        ..Part::default()
                    },
                    0,
                    0,
                    usize::from(chroma),
                )
                .unwrap();
                let n = if chroma { 8 } else { 16 };
                let corner = if mv.x < 0 {
                    reference.data[0]
                } else {
                    reference.data[255]
                };
                for y in 0..n {
                    for x in 0..n {
                        assert_eq!(tile.0[Tile::at(x, y)], corner);
                    }
                }
            }
        }
    }

    #[test]
    fn explicit_syntax_fixtures_decode_every_partition_and_subpartition() {
        crate::tests::main_profile();
        let export = std::env::var_os("H264_P_FIXTURE_DIR").map(std::path::PathBuf::from);
        if let Some(dir) = &export {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut manifest = String::from("layout\tqp\tdeblocking\n");
        let mut exported = 0;
        let layouts = [
            Layout::Whole,
            Layout::Horizontal,
            Layout::Vertical,
            Layout::Sub([0; 4]),
            Layout::Sub([1; 4]),
            Layout::Sub([2; 4]),
            Layout::Sub([3; 4]),
            Layout::Sub([0, 1, 2, 3]),
        ];
        for qp in [10, 16, 28, 40, 51] {
            for deblocking in [Deblocking::Disabled, Deblocking::Enabled] {
                for (layout_index, layout) in layouts.into_iter().enumerate() {
                    let mut s = settings(deblocking);
                    s.rate_mode = crate::RateMode::FixedQp(qp);
                    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
                    let y: Vec<_> = (0..256)
                        .map(|p| (32 + p % 16 * 5 + p / 16 * 3) as u8)
                        .collect();
                    let cb: Vec<_> = (0..64)
                        .map(|p| (64 + p % 8 * 9 + p / 8 * 5) as u8)
                        .collect();
                    let cr: Vec<_> = (0..64)
                        .map(|p| (192 - p % 8 * 7 - p / 8 * 3) as u8)
                        .collect();
                    let picture = Picture {
                        y: Plane::new(&y, 16, 16, 16).unwrap(),
                        cb: Plane::new(&cb, 8, 8, 8).unwrap(),
                        cr: Plane::new(&cr, 8, 8, 8).unwrap(),
                    };
                    let first = encoder.encode_one(picture).unwrap();
                    let reference = encoder.reference.as_ref().unwrap();
                    let planes = reference.planes();
                    let (_, source) = planes[0].tiles(picture.y, 0, 0, 16).unwrap();
                    let csources = [
                        planes[1].tiles(picture.cb, 0, 0, 8).unwrap().1,
                        planes[2].tiles(picture.cr, 0, 0, 8).unwrap().1,
                    ];
                    let context = MbContext {
                        top: None,
                        left: None,
                        p_slice: true,
                        b_slice: false,
                        active: [1, 0],
                        eight: false,
                    };
                    let decision = Decision {
                        source: &source,
                        csources: &csources,
                        context,
                        contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                        qp,
                        compact: false,
                        shifted: false,
                        pending_skip: 0,
                    };
                    let search = Search {
                        lists: [&[reference], &[]],
                        index: 0,
                        distances: [1; REFERENCES],
                        list: 0,
                        decision: &decision,
                        border: Border::default(),
                        mx: 0,
                        my: 0,
                        previous: 0,
                        colocated: None,
                        hint: None,
                    };
                    let mut inter = Inter::new(layout).unwrap();
                    for (i, p) in inter.parts.iter_mut().take(inter.len).enumerate() {
                        p.mv = Short::of(Mv {
                            x: (i % 3) as i32 * 4 - 3,
                            y: (i % 5) as i32 * 2 - 3,
                        });
                    }
                    let candidate = search.evaluated(inter).unwrap();
                    let mut writer = Bits::new(100_000);
                    writer.ue(0).unwrap();
                    let state = macroblock(
                        &mut writer,
                        &candidate.luma,
                        &candidate.chroma,
                        candidate.inter.as_ref(),
                        context,
                    )
                    .unwrap();
                    assert_eq!(writer.len, candidate.key.bits);
                    let rate = writer.nal(0x61).unwrap();
                    let mut reader = Reader::new(&rate);
                    assert_eq!(reader.ue(), 0);
                    let mut header = Bits::new(100_000);
                    let slice = syntax::Slice {
                        idr: false,
                        b: false,
                        reference: true,
                        release: false,
                        keep: None,
                        dropped: None,
                        forget: false,
                        active: [0; 2],
                        order: 1,
                        id: 0,
                        frame_num: 1,
                        qp,
                        compact: false,
                        brightness: Default::default(),
                        eight: false,
                    };
                    syntax::slice(&mut header, &encoder, slice, true).unwrap();
                    let mut engine = cabac::Engine::new(qp, 1, 100_000).unwrap();
                    let alone = cabac::Neighbours {
                        left: None,
                        top: None,
                        b: false,
                        active: [0; 2],
                    };
                    engine.skip(alone, false);
                    engine
                        .macroblock(
                            &candidate.luma,
                            &candidate.chroma,
                            candidate.inter.as_ref(),
                            alone,
                            context,
                            candidate.state.cabac.patterns(),
                        )
                        .unwrap();
                    engine.end_of_slice(true);
                    let (data, bins) = engine.finish().unwrap();
                    let nal = header.cabac_nal(0x61, &data, bins, 1).unwrap();
                    let code = reader.ue();
                    assert_eq!(code, layout.code());
                    let count = if code == 3 {
                        let mut count = 0;
                        let Layout::Sub(shapes) = layout else {
                            unreachable!()
                        };
                        for expected in shapes {
                            let shape = reader.ue();
                            assert_eq!(shape, u32::from(expected));
                            count += match shape {
                                0 => 1,
                                1 | 2 => 2,
                                3 => 4,
                                _ => unreachable!(),
                            };
                        }
                        count
                    } else if code == 0 {
                        1
                    } else {
                        2
                    };
                    let inter = candidate.inter.as_ref().unwrap();
                    assert_eq!(count, inter.len);
                    for d in inter.differences(0).take(count) {
                        assert_eq!(reader.se(), d.x);
                        assert_eq!(reader.se(), d.y);
                    }
                    let mut planes = [
                        FramePlane::new(16, 16).unwrap(),
                        FramePlane::new(8, 8).unwrap(),
                        FramePlane::new(8, 8).unwrap(),
                    ];
                    planes[0].commit(&candidate.luma.tile, 0, 0, 16).unwrap();
                    for (c, tile) in candidate.chroma.tiles.iter().enumerate() {
                        planes[c + 1].commit(tile, 0, 0, 8).unwrap();
                    }
                    let nonzero = state.counts[0]
                        .iter()
                        .enumerate()
                        .fold(0, |v, (p, &n)| v | if n != 0 { 1 << p } else { 0 });
                    if deblocking == Deblocking::Enabled {
                        for (c, plane) in planes.iter_mut().enumerate() {
                            deblock::picture(
                                &mut plane.data,
                                plane.width,
                                plane.height,
                                if c == 0 { qp } else { t::chroma_qp(qp) },
                                c != 0,
                                |_, _| {
                                    Ok(deblock::Record {
                                        motion: state.motion,
                                        nonzero,
                                    })
                                },
                            )
                            .unwrap();
                        }
                    }
                    let mut expected = vec![
                        first.reconstruction.clone(),
                        planes.iter().flat_map(|p| p.data.iter().copied()).collect(),
                    ];
                    let mut decoder = coreav_h264::Decoder::with_kernels(
                        coreav_h264::Scalar,
                        coreav_h264::Limits::default(),
                    )
                    .with_mode(coreav_h264::Mode::EveryPicture);
                    for n in &first.nals {
                        decoder.decode_nal(n).unwrap();
                    }
                    decoder.end_access_unit().unwrap();
                    decoder.decode_nal(&nal).unwrap();
                    decoder.end_access_unit().unwrap();
                    decoder.flush().unwrap();
                    let pictures = decoder.take_pictures();
                    assert_eq!(pictures.len(), 2);
                    for (picture, expected) in pictures.iter().zip(&expected) {
                        let (cb, cr) = picture.chroma();
                        let actual: Vec<_> = picture
                            .luma()
                            .rows()
                            .chain(cb.rows())
                            .chain(cr.rows())
                            .flatten()
                            .copied()
                            .collect();
                        assert_eq!(
                            &actual, expected,
                            "layout={layout:?} qp={qp} deblocking={deblocking:?}"
                        );
                    }
                    assert!(decoder.warnings().is_empty());
                    assert_eq!(decoder.warnings_dropped(), 0);
                    let enabled = u8::from(deblocking == Deblocking::Enabled);
                    if let Some(dir) = &export {
                        let name = format!("forced-{qp}-{enabled}-{layout_index}");
                        let mut stream = Vec::new();
                        for n in first.nals.iter().chain(std::iter::once(&nal)) {
                            stream.extend([0, 0, 0, 1]);
                            stream.extend(n);
                        }
                        std::fs::write(dir.join(format!("{name}.h264")), stream).unwrap();
                        let samples: Vec<u8> = expected.drain(..).flatten().collect();
                        std::fs::write(dir.join(format!("{name}.yuv")), samples).unwrap();
                    }
                    manifest.push_str(&format!("{layout_index}\t{qp}\t{enabled}\n"));
                    exported += 1;
                }
            }
        }
        assert_eq!(exported, 80);
        if let Some(dir) = &export {
            std::fs::write(dir.join("manifest.tsv"), manifest).unwrap();
        }
    }

    #[test]
    fn a_forbidden_cheaper_skip_cannot_defeat_the_zero_count_intra_fallback() {
        let mut encoder = Encoder::new(settings(Deblocking::Disabled), Limits::default()).unwrap();
        let y = [104; 256];
        let cb = [92; 64];
        let cr = [156; 64];
        let picture = Picture {
            y: Plane::new(&y, 16, 16, 16).unwrap(),
            cb: Plane::new(&cb, 8, 8, 8).unwrap(),
            cr: Plane::new(&cr, 8, 8, 8).unwrap(),
        };
        encoder.encode_one(picture).unwrap();
        let reference = encoder.reference.as_ref().unwrap();
        let planes = reference.planes();
        let (base, source) = planes[0].tiles(picture.y, 0, 0, 16).unwrap();
        let (cb, scb) = planes[1].tiles(picture.cb, 0, 0, 8).unwrap();
        let (cr, scr) = planes[2].tiles(picture.cr, 0, 0, 8).unwrap();
        let context = MbContext {
            top: None,
            left: None,
            p_slice: true,
            b_slice: false,
            active: [1, 0],
            eight: false,
        };
        let csources = [scb, scr];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context,
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let search = Search {
            lists: [&[reference], &[]],
            index: 0,
            distances: [1; REFERENCES],
            list: 0,
            decision: &decision,
            border: Border::default(),
            mx: 0,
            my: 0,
            previous: 0,
            colocated: None,
            hint: None,
        };
        let a = IntraAvail::default();
        let intra = decision
            .candidate(
                intra16(&base, &source, a, 2, 28).unwrap(),
                chroma(&[cb, cr], &csources, a, 0, 28).unwrap(),
                None,
                2,
            )
            .unwrap();
        let mut skip = Inter::new(Layout::Whole).unwrap();
        skip.skip = true;
        let cheap = search.evaluated(skip.clone()).unwrap();
        assert!(cheap.key < intra.key);
        let forbidden = Search {
            previous: 16,
            colocated: None,
            hint: None,
            ..search
        };
        assert!(matches!(forbidden.evaluated(skip), Err(Error::Syntax)));
        let mut best = Some(intra);
        forbidden
            .candidates_best(&mut best, &mut Error::Coefficient)
            .unwrap();
        assert!(best.unwrap().inter.is_none());
        let fine = Inter::new(Layout::Sub([3; 4])).unwrap();
        assert_eq!(fine.len, 16);
        assert!(search.evaluated(fine.clone()).is_ok());
        assert!(matches!(
            Search {
                previous: 1,
                colocated: None,
                hint: None,
                ..search
            }
            .evaluated(fine),
            Err(Error::Syntax)
        ));
    }

    #[test]
    fn predictor_seeds_outside_the_integer_square_and_fractional_limits_are_admitted_exactly() {
        let mut encoder = Encoder::new(settings(Deblocking::Disabled), Limits::default()).unwrap();
        let y = [128; 256];
        let c = [128; 64];
        let picture = Picture {
            y: Plane::new(&y, 16, 16, 16).unwrap(),
            cb: Plane::new(&c, 8, 8, 8).unwrap(),
            cr: Plane::new(&c, 8, 8, 8).unwrap(),
        };
        encoder.encode_one(picture).unwrap();
        let reference = encoder.reference.as_ref().unwrap();
        let planes = reference.planes();
        let source = planes[0].tiles(picture.y, 0, 0, 16).unwrap().1;
        let csources = [
            planes[1].tiles(picture.cb, 0, 0, 8).unwrap().1,
            planes[2].tiles(picture.cr, 0, 0, 8).unwrap().1,
        ];
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(28, 1).unwrap(),
            qp: 28,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        for mv in [Mv { x: -8192, y: -2048 }, Mv { x: 8191, y: 2047 }] {
            let mb = MotionMb {
                intra: false,
                vectors: [mv; 16],
                ..MotionMb::default()
            };
            let search = Search {
                lists: [&[reference], &[]],
                index: 0,
                distances: [1; REFERENCES],
                list: 0,
                decision: &decision,
                border: Border {
                    left: Some(&mb),
                    top: Some(&mb),
                    top_right: Some(&mb),
                    ..Border::default()
                },
                mx: 0,
                my: 0,
                previous: 0,
                colocated: None,
                hint: None,
            };
            let base = Inter::new(Layout::Whole).unwrap();
            let best = search
                .search_parts(base.clone(), 0, 1, &mut Error::Coefficient)
                .unwrap()
                .unwrap();
            assert_eq!(best.inter.unwrap().first().mv, mv);
            for dx in [-2, -1, 0, 1, 2] {
                for dy in [-2, -1, 0, 1, 2] {
                    let trial = Mv {
                        x: mv.x + dx,
                        y: mv.y + dy,
                    };
                    let mut best = None;
                    search
                        .trial(&base, 0, trial, &mut best, &mut Error::Coefficient)
                        .unwrap();
                    assert_eq!(best.is_some(), trial.valid());
                }
            }
            let skip = Inter {
                skip: true,
                parts: {
                    let mut p = base.parts;
                    p[0].mv = Short::of(mv);
                    p
                },
                ..base
            };
            assert!(search.evaluated(skip).is_ok());
        }
    }

    #[test]
    fn skip_prefix_costs_and_zero_residual_neighbours_match_the_emitted_syntax() {
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let dirty = Neighbour {
            counts: [[16; 16]; 3],
            ..Neighbour::default()
        };
        let context = MbContext {
            top: Some(&dirty),
            left: Some(&dirty),
            p_slice: true,
            b_slice: false,
            active: [1, 0],
            eight: false,
        };
        let luma = Luma {
            eight: false,
            mode: None,
            modes: [2; 16],
            levels: [[0; 16]; 16],
            dc: [0; 16],
            tile: source.clone(),
        };
        let chroma = Chroma {
            mode: 0,
            levels: [[[0; 16]; 4]; 2],
            dc: [[0; 4]; 2],
            tiles: csources.clone(),
        };
        for pending_skip in [0, 1, 2, 3, 7, 8, 20] {
            let decision = Decision {
                source: &source,
                csources: &csources,
                context,
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip,
            };
            for skip in [false, true] {
                let inter = Inter {
                    skip,
                    ..Inter::new(Layout::Whole).unwrap()
                };
                let candidate = decision
                    .candidate(luma.clone(), chroma.clone(), Some(inter), 0)
                    .unwrap();
                let mut writer = Bits::new(100);
                let run = pending_skip + u32::from(skip);
                writer.ue(run).unwrap();
                let prefix_bits = writer.len;
                assert_eq!(
                    prefix_bits,
                    (2 * (32 - (run + 1).leading_zeros()) - 1) as usize
                );
                let state = macroblock(
                    &mut writer,
                    &candidate.luma,
                    &candidate.chroma,
                    candidate.inter.as_ref(),
                    context,
                )
                .unwrap();
                assert_eq!(state.counts, [[0; 16]; 3]);
                assert!(!state.motion.intra);
                assert_eq!(writer.len, candidate.key.bits);
                if skip {
                    assert_eq!(writer.len, prefix_bits);
                }
            }
        }
    }

    #[test]
    fn oversized_macroblock_layers_are_rejected_before_cost_comparison_without_counting_skip_runs()
    {
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let context = MbContext {
            top: None,
            left: None,
            p_slice: true,
            b_slice: false,
            active: [1, 0],
            eight: false,
        };
        let decision = Decision {
            source: &source,
            csources: &csources,
            context,
            contexts: &cabac::Contexts::new(10, 1).unwrap(),
            qp: 10,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let prediction = Inter::new(Layout::Whole).unwrap();
        let mut luma = Luma {
            eight: false,
            mode: None,
            modes: [2; 16],
            levels: [[2047; 16]; 16],
            dc: [0; 16],
            tile: source.clone(),
        };
        let mut chroma = Chroma {
            mode: 0,
            levels: [[[2047; 16]; 4]; 2],
            dc: [[2047; 4]; 2],
            tiles: csources.clone(),
        };
        let layer_bits = |luma: &Luma, chroma: &Chroma| {
            let mut counter = Bits::new(usize::MAX);
            let result = macroblock(&mut counter, luma, chroma, Some(&prediction), context);
            if counter.len > 3200 {
                assert!(matches!(result, Err(Error::MacroblockLimit)));
            } else {
                result.unwrap();
            }
            counter.len
        };
        let oversized = layer_bits(&luma, &chroma);
        assert!(oversized > 3200);
        let oversized_rate = decision
            .rate(
                &luma,
                &chroma,
                Some(&prediction),
                patterns(&luma, &chroma, false),
            )
            .unwrap()
            .0;
        let mut alternative_luma = luma.clone();
        alternative_luma.levels = [[0; 16]; 16];
        alternative_luma.tile.0.fill(0);
        let mut alternative_chroma = chroma.clone();
        alternative_chroma.levels = [[[0; 16]; 4]; 2];
        alternative_chroma.dc = [[0; 4]; 2];
        for tile in &mut alternative_chroma.tiles {
            tile.0.fill(0);
        }
        let alternative = decision
            .candidate(
                alternative_luma,
                alternative_chroma,
                Some(prediction.clone()),
                0,
            )
            .unwrap();
        assert!(decision.cost(0, oversized_rate).unwrap() < alternative.key.cost);
        let mut best = Some(alternative);
        match decision.candidate(luma.clone(), chroma.clone(), Some(prediction.clone()), 0) {
            Ok(candidate) => consider(&mut best, candidate),
            Err(e) => assert_eq!(e, Error::MacroblockLimit),
        }
        assert!(best.unwrap().key.cost > decision.cost(0, oversized_rate).unwrap());
        for index in 0..392 {
            if index < 256 {
                luma.levels[index / 16][index % 16] = 0;
            } else if index < 384 {
                let c = index - 256;
                chroma.levels[c / 64][c % 64 / 16][c % 16] = 0;
            } else {
                chroma.dc[(index - 384) / 4][(index - 384) % 4] = 0;
            }
            if layer_bits(&luma, &chroma) <= 3200 {
                break;
            }
        }
        let payload = layer_bits(&luma, &chroma);
        assert!((3138..=3200).contains(&payload));
        let with_run = Decision {
            compact: false,
            shifted: false,
            pending_skip: u32::MAX - 1,
            ..decision
        };
        let accepted = with_run
            .candidate(luma, chroma, Some(prediction), 0)
            .unwrap();
        assert_eq!(accepted.key.bits, payload + 63);
        assert!(accepted.key.bits > 3200);
    }
}
