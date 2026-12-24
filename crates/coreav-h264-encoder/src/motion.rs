#![forbid(unsafe_code)]

use crate::{Error, Result, bits::Sink};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Mv {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

impl Mv {
    pub(crate) fn valid(self) -> bool {
        (-8192..=8191).contains(&self.x) && (-2048..=2047).contains(&self.y)
    }

    pub(crate) fn difference(self, predictor: Self) -> Result<Self> {
        let d = Self {
            x: self.x.wrapping_sub(predictor.x),
            y: self.y.wrapping_sub(predictor.y),
        };
        if !self.valid() || !(-32768..=32767).contains(&d.x) || !(-32768..=32767).contains(&d.y) {
            return Err(Error::Syntax);
        }
        Ok(d)
    }

    pub(crate) fn write(self, w: &mut impl Sink) -> Result<()> {
        if !(-32768..=32767).contains(&self.x) || !(-32768..=32767).contains(&self.y) {
            return Err(Error::Syntax);
        }
        w.se(self.x)?;
        w.se(self.y)
    }
}

/// Prediction from reference picture list 0.
pub(crate) const L0: u8 = 1;
/// Prediction from reference picture list 1.
pub(crate) const L1: u8 = 2;
/// Bi-prediction from both lists.
pub(crate) const BI: u8 = L0 | L1;

/// The motion of a macroblock's 4x4 blocks in raster order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MotionMb {
    pub(crate) intra: bool,
    /// The list 0 vector of each block, zero where the block does not use
    /// list 0.
    pub(crate) vectors: [Mv; 16],
    /// The list 1 vector of each block, zero where the block does not use
    /// list 1.
    pub(crate) back: [Mv; 16],
    /// The lists each block of an inter macroblock predicts from.
    pub(crate) lists: [u8; 16],
    /// The reference index of each block in each list, zero where the
    /// block does not use the list.
    pub(crate) refs: [[u8; 16]; 2],
}
impl Default for MotionMb {
    fn default() -> Self {
        Self {
            intra: true,
            vectors: [Mv::default(); 16],
            back: [Mv::default(); 16],
            lists: [L0; 16],
            refs: [[0; 16]; 2],
        }
    }
}

impl MotionMb {
    fn list(&self, list: usize) -> &[Mv; 16] {
        if list == 0 { &self.vectors } else { &self.back }
    }
}

/// The neighbouring macroblocks' motion, read for the vectors of `list`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Border<'a> {
    pub(crate) left: Option<&'a MotionMb>,
    pub(crate) top: Option<&'a MotionMb>,
    pub(crate) top_right: Option<&'a MotionMb>,
    pub(crate) top_left: Option<&'a MotionMb>,
    pub(crate) list: usize,
}

/// A partition and its motion: the lists it predicts from and its
/// reference index and vector in each.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Part {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) mv: Mv,
    pub(crate) back: Mv,
    pub(crate) lists: u8,
    pub(crate) refs: [u8; 2],
}

impl Default for Part {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            mv: Mv::default(),
            back: Mv::default(),
            lists: L0,
            refs: [0; 2],
        }
    }
}

impl Part {
    /// The vector of `list`.
    pub(crate) fn vector(&self, list: usize) -> Mv {
        if list == 0 { self.mv } else { self.back }
    }

    /// The reference index of `list`.
    pub(crate) fn reference(&self, list: usize) -> u8 {
        if list == 0 {
            self.refs[0]
        } else {
            self.refs[1]
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Layout {
    Whole,
    Horizontal,
    Vertical,
    Sub([u8; 4]),
}
impl Layout {
    pub(crate) fn parts(self, parts: &mut [Part; 16]) -> Result<usize> {
        let mut len = 0;
        let (groups, w, h) = match self {
            Self::Whole => (1, 16, 16),
            Self::Horizontal => (2, 16, 8),
            Self::Vertical => (2, 8, 16),
            Self::Sub(_) => (4, 8, 8),
        };
        for g in 0..groups {
            let (sw, sh) = if let Self::Sub(shapes) = self {
                match shapes.get(g).ok_or(Error::Internal)? {
                    0 => (8, 8),
                    1 => (8, 4),
                    2 => (4, 8),
                    3 => (4, 4),
                    _ => return Err(Error::Internal),
                }
            } else {
                (w, h)
            };
            for s in 0..(w / sw) * (h / sh) {
                *parts.get_mut(len).ok_or(Error::Internal)? = Part {
                    x: g % (16 / w) * w + s % (w / sw) * sw,
                    y: g / (16 / w) * h + s / (w / sw) * sh,
                    width: sw,
                    height: sh,
                    ..Part::default()
                };
                len += 1;
            }
        }
        Ok(len)
    }
    pub(crate) fn code(self) -> u32 {
        match self {
            Self::Whole => 0,
            Self::Horizontal => 1,
            Self::Vertical => 2,
            Self::Sub(_) => 3,
        }
    }
}

/// The 4x4 blocks of the macroblock being predicted, in raster order: None
/// before their partition is coded, then their motion in the list being
/// predicted.
pub(crate) type Grid = [Option<Sample>; 16];

/// The motion of a block in the list being predicted: its vector and
/// reference index, zero and -1 when it does not predict from the list
/// (clause 8.4.1.3.2). The members have one width because the block is
/// copied right after it is written.
#[derive(Clone, Copy)]
pub(crate) struct Sample {
    mv: Mv,
    reference: i32,
}

impl Sample {
    const NONE: Self = Self {
        mv: Mv { x: 0, y: 0 },
        reference: -1,
    };

    fn predicts(self) -> bool {
        self.reference >= 0
    }
}

impl Border<'_> {
    /// The block that covers a sample, or None when it is not available.
    #[inline]
    fn sample(self, grid: &Grid, x: i32, y: i32) -> Option<Sample> {
        let mb = match (x, y) {
            (0..=15, 0..=15) => return *grid.get((y / 4 * 4 + x / 4) as usize)?,
            (-1, -1) => self.top_left,
            (-1, 0..=15) => self.left,
            (0..=15, -1) => self.top,
            (16..=31, -1) => self.top_right,
            _ => None,
        }?;
        let block = (y.rem_euclid(16) / 4 * 4 + x.rem_euclid(16) / 4) as usize;
        if mb.intra || mb.lists.get(block)? >> self.list & 1 == 0 {
            return Some(Sample::NONE);
        }
        Some(Sample {
            mv: *mb.list(self.list).get(block)?,
            reference: (*mb.refs.get(self.list)?.get(block)?).into(),
        })
    }

    #[inline]
    fn neighbours(self, grid: &Grid, part: Part) -> [Option<Sample>; 3] {
        crate::kernels::run(
            #[inline(always)]
            move || -> [Option<Sample>; 3] {
                let (x, y) = (part.x as i32, part.y as i32);
                [
                    self.sample(grid, x - 1, y),
                    self.sample(grid, x, y - 1),
                    self.sample(grid, x + part.width as i32, y - 1)
                        .or_else(|| self.sample(grid, x - 1, y - 1)),
                ]
            },
        )
    }

    /// The motion vector predictor of `part` in the list of this border
    /// for the part's reference index in it (clause 8.4.1.3).
    pub(crate) fn predictor(self, grid: &Grid, part: Part, layout: Layout) -> Result<Mv> {
        crate::kernels::run(
            #[inline(always)]
            move || -> Result<Mv> {
                let target = i32::from(*part.refs.get(self.list).ok_or(Error::Internal)?);
                let [a, mut b, mut c] = self.neighbours(grid, part);
                let preferred = match layout {
                    Layout::Horizontal if part.y == 0 => b,
                    Layout::Horizontal => a,
                    Layout::Vertical if part.x == 0 => a,
                    Layout::Vertical => c,
                    _ => None,
                };
                if let Some(p) = preferred.filter(|p| p.reference == target) {
                    return Ok(p.mv);
                }
                if b.is_none() && c.is_none() {
                    b = a;
                    c = a;
                }
                let matching = [a, b, c].map(|sample| sample.unwrap_or(Sample::NONE));
                if matching.iter().filter(|p| p.reference == target).count() == 1 {
                    return matching
                        .iter()
                        .find(|p| p.reference == target)
                        .map(|p| p.mv)
                        .ok_or(Error::Internal);
                }
                let [a, b, c] = matching;
                fn median(a: i32, b: i32, c: i32) -> i32 {
                    a.max(b.min(c)).min(b.max(c))
                }
                Ok(Mv {
                    x: median(a.mv.x, b.mv.x, c.mv.x),
                    y: median(a.mv.y, b.mv.y, c.mv.y),
                })
            },
        )
    }

    pub(crate) fn neighbour_vectors(self, grid: &Grid, part: Part) -> Result<[Option<Mv>; 3]> {
        Ok(self.neighbours(grid, part).map(|sample| {
            sample
                .filter(|sample| sample.predicts())
                .map(|sample| sample.mv)
        }))
    }

    pub(crate) fn skip(self) -> Result<Mv> {
        let part = Part {
            width: 16,
            height: 16,
            ..Part::default()
        };
        let [a, b, _] = self.neighbours(&[None; 16], part);
        let still = |p: Option<Sample>| p.is_none_or(|p| p.reference == 0 && p.mv == Mv::default());
        if still(a) || still(b) {
            return Ok(Mv::default());
        }
        self.predictor(&[None; 16], part, Layout::Whole)
    }
}

/// The motion of each 8x8 quadrant of a B_Skip or B_Direct_16x16
/// macroblock: spatial direct prediction (clause 8.4.1.2.2) with
/// direct_8x8_inference_flag, one reference picture per list and the
/// co-located macroblock `colocated` of the first list 1 picture, a
/// short-term reference picture. A co-located block's list 0 motion is
/// used when it predicts from list 0, otherwise its list 1 motion (clause
/// 8.4.1.2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Direct {
    pub(crate) quadrants: [(u8, Mv, Mv); 4],
}

impl Border<'_> {
    pub(crate) fn direct(self, colocated: Option<&MotionMb>) -> Result<Direct> {
        let whole = Part {
            width: 16,
            height: 16,
            ..Part::default()
        };
        let mut lists = 0;
        let mut vectors = [Mv::default(); 2];
        for (list, vector) in vectors.iter_mut().enumerate() {
            let border = Border { list, ..self };
            if border
                .neighbours(&[None; 16], whole)
                .iter()
                .flatten()
                .any(|sample| sample.predicts())
            {
                lists |= 1 << list;
                *vector = border.predictor(&[None; 16], whole, Layout::Whole)?;
            }
        }
        let zero = lists == 0;
        if zero {
            lists = BI;
        }
        let mut quadrants = [(lists, Mv::default(), Mv::default()); 4];
        for ((_, forward, backward), corner) in quadrants.iter_mut().zip([0, 3, 12, 15]) {
            let still = colocated.is_some_and(|mb| {
                let list = match mb.lists.get(corner) {
                    Some(&l) if l & L0 != 0 => 0,
                    Some(_) => 1,
                    None => return false,
                };
                let first = mb.refs.get(list).and_then(|refs| refs.get(corner)) == Some(&0);
                !mb.intra
                    && first
                    && mb
                        .list(list)
                        .get(corner)
                        .is_some_and(|mv| (-1..=1).contains(&mv.x) && (-1..=1).contains(&mv.y))
            });
            if !zero && !still {
                [*forward, *backward] = vectors;
            }
        }
        Ok(Direct { quadrants })
    }
}

pub(crate) fn commit(grid: &mut Grid, part: Part) -> Result<()> {
    occupy(grid, part, Some((part.mv, part.refs[0])))
}

/// Marks the blocks of `part` coded, with the vector and reference index
/// `motion` of the list being predicted or None when `part` does not
/// predict from it.
pub(crate) fn occupy(grid: &mut Grid, part: Part, motion: Option<(Mv, u8)>) -> Result<()> {
    let sample = motion.map_or(Sample::NONE, |(mv, reference)| Sample {
        mv,
        reference: reference.into(),
    });
    for y in (part.y..part.y + part.height).step_by(4) {
        for x in (part.x..part.x + part.width).step_by(4) {
            *grid.get_mut(y / 4 * 4 + x / 4).ok_or(Error::Internal)? = Some(sample);
        }
    }
    Ok(())
}

pub(crate) fn admitted(previous: u8, current: usize) -> bool {
    usize::from(previous) + current <= 16
}

pub(crate) fn row_previous(previous: u8, first: bool, last: bool) -> u8 {
    if first || last {
        previous.max(8)
    } else {
        previous
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::bits::Bits;

    fn mb(x: i32, y: i32) -> MotionMb {
        MotionMb {
            intra: false,
            vectors: [Mv { x, y }; 16],
            ..MotionMb::default()
        }
    }

    #[test]
    fn derived_and_difference_limits_are_separate_quarter_sample_domains() {
        for (x, y) in [(-8192, -2048), (8191, 2047)] {
            let mv = Mv { x, y };
            assert!(mv.valid());
            assert!(
                mv.difference(Mv {
                    x: -x - 1,
                    y: -y - 1
                })
                .is_ok()
            );
        }
        for (x, y) in [(-8193, 0), (8192, 0), (0, -2049), (0, 2048)] {
            assert!(!Mv { x, y }.valid());
            assert!(Mv { x, y }.difference(Mv::default()).is_err());
        }
        for value in [-32768, 32767] {
            assert!(
                Mv { x: value, y: value }
                    .write(&mut Bits::new(usize::MAX))
                    .is_ok()
            );
        }
        for value in [-32769, 32768] {
            assert_eq!(
                Mv { x: value, y: 0 }.write(&mut Bits::new(usize::MAX)),
                Err(Error::Syntax)
            );
        }
        assert!(Mv::default().difference(Mv { x: 32769, y: 0 }).is_err());
    }

    #[test]
    fn predictor_obeys_directional_choices_substitution_and_intra_availability() {
        let (a, b, c, d) = (mb(4, 40), mb(12, 8), mb(20, 24), mb(28, 32));
        let border = Border {
            left: Some(&a),
            top: Some(&b),
            top_right: Some(&c),
            top_left: Some(&d),
            list: 0,
        };
        let part = Part {
            width: 16,
            height: 16,
            ..Part::default()
        };
        assert_eq!(
            border.predictor(&[None; 16], part, Layout::Whole).unwrap(),
            Mv { x: 12, y: 24 }
        );
        let horizontal = Part { height: 8, ..part };
        assert_eq!(
            border
                .predictor(&[None; 16], horizontal, Layout::Horizontal)
                .unwrap(),
            b.vectors[0]
        );
        let vertical = Part { width: 8, ..part };
        assert_eq!(
            border
                .predictor(&[None; 16], vertical, Layout::Vertical)
                .unwrap(),
            a.vectors[0]
        );
        let vertical_right = Part { x: 8, ..vertical };
        assert_eq!(
            border
                .predictor(&[None; 16], vertical_right, Layout::Vertical)
                .unwrap(),
            c.vectors[0]
        );
        let bottom = Part { y: 8, ..horizontal };
        let mut grid = [None; 16];
        commit(
            &mut grid,
            Part {
                mv: Mv { x: 44, y: 16 },
                ..horizontal
            },
        )
        .unwrap();
        assert_eq!(
            border.predictor(&grid, bottom, Layout::Horizontal).unwrap(),
            a.vectors[0]
        );
        let only_left = Border {
            left: Some(&a),
            ..Border::default()
        };
        assert_eq!(
            only_left
                .predictor(&[None; 16], part, Layout::Whole)
                .unwrap(),
            a.vectors[0]
        );
        let intra = MotionMb::default();
        let intra_top = Border {
            left: Some(&a),
            top: Some(&intra),
            ..Border::default()
        };
        assert_eq!(
            intra_top
                .predictor(&[None; 16], part, Layout::Whole)
                .unwrap(),
            a.vectors[0]
        );
        let no_c = Border {
            top_right: None,
            ..border
        };
        assert_eq!(
            no_c.predictor(&[None; 16], part, Layout::Whole).unwrap(),
            Mv { x: 12, y: 32 }
        );
        let intra_c = Border {
            top_right: Some(&intra),
            ..border
        };
        assert_eq!(
            intra_c.predictor(&[None; 16], part, Layout::Whole).unwrap(),
            Mv { x: 4, y: 8 }
        );
    }

    #[test]
    fn subpartition_predictors_only_see_preceding_partitions() {
        for shape in 0..4 {
            let layout = Layout::Sub([shape; 4]);
            let mut parts = [Part::default(); 16];
            let len = layout.parts(&mut parts).unwrap();
            let mut grid = [None; 16];
            for (i, part) in parts.iter_mut().take(len).enumerate() {
                let predictor = Border::default().predictor(&grid, *part, layout).unwrap();
                assert!(predictor.valid());
                part.mv = Mv {
                    x: 4 * (i as i32 + 1),
                    y: 0,
                };
                commit(&mut grid, *part).unwrap();
            }
            assert!(grid.iter().all(Option::is_some));
            assert_eq!(len, [4, 8, 8, 16][usize::from(shape)]);
        }
        let mut grid = [None; 16];
        let part = Part {
            x: 4,
            y: 12,
            width: 4,
            height: 4,
            ..Part::default()
        };
        grid[8] = Some(Sample {
            mv: Mv { x: 7, y: 9 },
            reference: 0,
        });
        grid[9] = Some(Sample {
            mv: Mv { x: 1, y: 2 },
            reference: 0,
        });
        grid[12] = Some(Sample {
            mv: Mv { x: 4, y: 5 },
            reference: 0,
        });
        assert_eq!(
            Border::default()
                .predictor(&grid, part, Layout::Sub([3; 4]))
                .unwrap(),
            Mv { x: 4, y: 5 }
        );
    }

    #[test]
    fn skip_is_normatively_derived_including_unavailable_and_zero_neighbours() {
        let a = mb(12, 16);
        let b = mb(20, 8);
        let border = Border {
            left: Some(&a),
            top: Some(&b),
            ..Border::default()
        };
        assert_eq!(border.skip().unwrap(), Mv { x: 12, y: 8 });
        assert_eq!(
            Border {
                top: None,
                ..border
            }
            .skip()
            .unwrap(),
            Mv::default()
        );
        let zero = mb(0, 0);
        assert_eq!(
            Border {
                left: Some(&zero),
                ..border
            }
            .skip()
            .unwrap(),
            Mv::default()
        );
        let intra = MotionMb::default();
        assert_eq!(
            Border {
                left: Some(&intra),
                ..border
            }
            .skip()
            .unwrap(),
            b.vectors[0]
        );
        for mv in [
            Mv { x: -8192, y: -2048 },
            Mv { x: 8191, y: 2047 },
            Mv { x: 8192, y: 0 },
        ] {
            let n = MotionMb {
                intra: false,
                vectors: [mv; 16],
                ..MotionMb::default()
            };
            let skip = Border {
                left: Some(&n),
                top: Some(&n),
                top_right: Some(&n),
                ..Border::default()
            }
            .skip()
            .unwrap();
            assert_eq!(skip, mv);
            assert_eq!(skip.valid(), mv.valid());
        }
    }

    #[test]
    fn consecutive_partition_counts_accept_sixteen_and_reject_seventeen() {
        assert!(admitted(15, 1));
        assert!(admitted(0, 16));
        assert!(!admitted(16, 1));
        assert!(!admitted(1, 16));
        assert!(admitted(16, 0));
        for shape in 0..4 {
            let count = Layout::Sub([shape; 4])
                .parts(&mut [Part::default(); 16])
                .unwrap();
            assert!(admitted((16 - count) as u8, count));
            assert!(!admitted((17 - count) as u8, count));
        }
    }

    #[test]
    fn row_endpoints_split_the_pair_budget_without_losing_the_carried_limit() {
        for previous in 0..=16 {
            for current in 0..=16 {
                for (first, last) in [(false, true), (true, false), (true, true)] {
                    assert_eq!(
                        admitted(row_previous(previous, first, last), current),
                        current <= 8 && usize::from(previous) + current <= 16,
                    );
                }
                assert_eq!(
                    admitted(row_previous(previous, false, false), current),
                    admitted(previous, current)
                );
            }
        }
        for last in 0..=8 {
            for first in 0..=8 {
                assert!(admitted(last, first));
            }
        }
    }
}
