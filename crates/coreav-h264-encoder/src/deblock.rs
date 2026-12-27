#![forbid(unsafe_code)]

use crate::motion::{L0, L1, MotionMb, Mv};
use crate::{Error, Result};
use coreav_kernels_h264::{EdgeMut, EdgeParams, Kernels, Reach};

const ALPHA: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 17, 20,
    22, 25, 28, 32, 36, 40, 45, 50, 56, 63, 71, 80, 90, 101, 113, 127, 144, 162, 182, 203, 226,
    255, 255,
];
const BETA: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 6, 6, 7, 7, 8, 8,
    9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14, 15, 15, 16, 16, 17, 17, 18, 18,
];
const TC0_3: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3,
    3, 3, 4, 4, 4, 5, 6, 6, 7, 8, 9, 10, 11, 13, 14, 16, 18, 20, 23, 25,
];
const TC0_1: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 2, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5, 6, 6, 7, 8, 9, 10, 11, 13,
];
const TC0_2: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2,
    2, 2, 2, 3, 3, 3, 4, 4, 5, 5, 6, 7, 8, 8, 10, 11, 12, 13, 15, 17,
];

/// A macroblock's luma boundary strengths (clause 8.7.2.1): per direction
/// (vertical 0, horizontal 1) and edge 0 to 3, the four segments' bS in the
/// bytes of a word, segment 0 in the low byte. 4:2:0 chroma edges 0 and 4
/// take luma edges 0 and 2.
pub(crate) type Strengths = [[u32; 4]; 2];

#[derive(Clone, Copy)]
pub(crate) struct Side<'a> {
    pub(crate) motion: &'a MotionMb,
    pub(crate) nonzero: u16,
}

pub(crate) fn nonzero(counts: &[u8; 16]) -> u16 {
    counts
        .iter()
        .enumerate()
        .fold(0, |mask, (i, &count)| mask | (u16::from(count != 0) << i))
}

/// `nonzero` with every block of an 8x8 block set that has one set.
pub(crate) fn widened(nonzero: u16) -> u16 {
    let any = nonzero | nonzero >> 1 | nonzero >> 4 | nonzero >> 5;
    let any = any & 0x0505;
    any | any << 1 | any << 4 | any << 5
}

fn far(p: &Mv, q: &Mv) -> u16 {
    let apart = |d: i32| d.wrapping_add(3) as u32 > 6;
    u16::from(apart(q.x.wrapping_sub(p.x)) | apart(q.y.wrapping_sub(p.y)))
}

/// Whether blocks `i` of `q` and `j` of `p` predict from different
/// reference pictures, or from the same ones with vectors four quarter
/// samples or more apart. The lists of a B slice hold one picture each and
/// different pictures, and a list holds no picture twice, so the pictures
/// are the lists and reference indices.
fn moved(q: &MotionMb, i: usize, p: &MotionMb, j: usize) -> u16 {
    let (Some(&lists), Some(&others)) = (q.lists.get(i), p.lists.get(j)) else {
        return 1;
    };
    if lists != others {
        return 1;
    }
    for (list, (mine, theirs)) in q.refs.iter().zip(&p.refs).enumerate() {
        if lists >> list & 1 != 0 && mine.get(i) != theirs.get(j) {
            return 1;
        }
    }
    let pair = |a: &[Mv; 16], b: &[Mv; 16]| match (a.get(i), b.get(j)) {
        (Some(a), Some(b)) => far(b, a),
        _ => 1,
    };
    let mut apart = 0;
    if lists & L0 != 0 {
        apart |= pair(&q.vectors, &p.vectors);
    }
    if lists & L1 != 0 {
        apart |= pair(&q.back, &p.back);
    }
    apart
}

/// One direction's edges: bit `i` of a block mask is the boundary before
/// block `i`, from its left (`VERTICAL`) or upper neighbour block, which
/// lies in `p` for the blocks of edge 0. `flat` says every block of `q`
/// predicts alike.
fn direction<const VERTICAL: bool>(q: Side<'_>, p: Option<Side<'_>>, flat: bool) -> [u32; 4] {
    let (step, inside, across) = if VERTICAL {
        (1, 0xeeee_u16, 3)
    } else {
        (4, 0xfff0, 12)
    };
    let external = if p.is_some() { 0x0404_0404 } else { 0 };
    if q.motion.intra {
        return [external, 0x0303_0303, 0x0303_0303, 0x0303_0303];
    }
    let present = if p.is_some() { !inside } else { 0 };
    let nz = q.nonzero;
    let coef =
        ((nz | nz << step) & inside) | ((nz | p.map_or(0, |p| p.nonzero) >> across) & present);
    let others = p.map_or(q.motion, |p| p.motion);
    let mut apart = 0;
    for i in 0..16 {
        apart |= if inside >> i & 1 != 0 {
            if flat {
                continue;
            }
            moved(q.motion, i, q.motion, (i + 16 - step) % 16)
        } else {
            moved(q.motion, i, others, (i + across) % 16)
        } << i;
    }
    let moved = apart & (inside | present) & !coef;
    let lines = |mask: u16, e: u32| {
        let mask = u32::from(mask);
        if VERTICAL {
            let column = (mask >> e) & 0x1111;
            (column | column >> 3 | column >> 6 | column >> 9) & 0xf
        } else {
            (mask >> (4 * e)) & 0xf
        }
    };
    let spread = |m: u32| (m | m << 7 | m << 14 | m << 21) & 0x0101_0101;
    let mut words = [0; 4];
    for (e, word) in (0..).zip(&mut words) {
        *word = spread(lines(coef, e)) << 1 | spread(lines(moved, e));
    }
    if p.is_some_and(|p| p.motion.intra) {
        if let Some(first) = words.first_mut() {
            *first = external;
        }
    }
    words
}

/// The strengths of macroblock `q` against the neighbours its edges 0 are
/// filtered against, with one reference picture in each list: bS 4 or 3
/// where either block is intra, else 2 where either holds a coefficient,
/// else 1 where they predict from different pictures or their vectors are
/// far apart.
pub(crate) fn strengths(q: Side<'_>, left: Option<Side<'_>>, top: Option<Side<'_>>) -> Strengths {
    let flat = uniform(q.motion);
    [
        direction::<true>(q, left, flat),
        direction::<false>(q, top, flat),
    ]
}

/// Whether every block of `m` predicts alike, so no edge inside it moves.
fn uniform(m: &MotionMb) -> bool {
    fn alike<T: PartialEq>(values: &[T; 16]) -> bool {
        values.iter().all(|value| values.first() == Some(value))
    }
    let [first, second] = &m.refs;
    alike(&m.lists) && alike(first) && alike(second) && alike(&m.vectors) && alike(&m.back)
}

pub(crate) fn rows<S: std::borrow::Borrow<Strengths>>(
    data: &mut [u8],
    width: usize,
    qp: u8,
    chroma: bool,
    rows: std::ops::Range<usize>,
    strengths: impl Fn(usize, usize) -> Result<S>,
) -> Result<()> {
    let index = usize::from(qp);
    let mut tc0 = [0; 8];
    *tc0.get_mut(3).ok_or(Error::Internal)? = *TC0_3.get(index).ok_or(Error::Internal)?;
    *tc0.get_mut(1).ok_or(Error::Internal)? = *TC0_1.get(index).ok_or(Error::Internal)?;
    *tc0.get_mut(2).ok_or(Error::Internal)? = *TC0_2.get(index).ok_or(Error::Internal)?;
    let mut params = EdgeParams {
        alpha: *ALPHA.get(index).ok_or(Error::Internal)?,
        beta: *BETA.get(index).ok_or(Error::Internal)?,
        tc0,
        bs: [0; 4],
    };
    let pixels = crate::kernels::pixels();
    let (n, reach, step) = if chroma {
        (8, Reach::Chroma, 2)
    } else {
        (16, Reach::Luma, 1)
    };
    for my in rows {
        let y = my * n;
        for mx in 0..width / n {
            let x = mx * n;
            let mb = strengths(mx, my)?;
            for (vertical, edges) in [true, false].into_iter().zip(mb.borrow()) {
                for (e, &word) in edges.iter().enumerate().step_by(step) {
                    if word == 0 {
                        continue;
                    }
                    params.bs = word.to_le_bytes();
                    let offset = e * 4 / step;
                    let (q0, across, along) = if vertical {
                        (y * width + x + offset, 1, width)
                    } else {
                        ((y + offset) * width + x, width, 1)
                    };
                    let edge = EdgeMut::new(data, q0, across, along, n, reach)
                        .map_err(|_| Error::Internal)?;
                    pixels.filter_edge(edge, &params);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Record {
    pub(crate) motion: MotionMb,
    pub(crate) nonzero: u16,
}

#[cfg(test)]
impl Record {
    fn side(&self) -> Side<'_> {
        Side {
            motion: &self.motion,
            nonzero: self.nonzero,
        }
    }
}

#[cfg(test)]
pub(crate) fn intra(
    data: &mut [u8],
    width: usize,
    height: usize,
    qp: u8,
    chroma: bool,
) -> Result<()> {
    picture(
        data,
        width,
        height,
        qp,
        chroma,
        |_, _| Ok(Record::default()),
    )
}

#[cfg(test)]
pub(crate) fn picture(
    data: &mut [u8],
    width: usize,
    height: usize,
    qp: u8,
    chroma: bool,
    record: impl Fn(usize, usize) -> Result<Record>,
) -> Result<()> {
    let n = if chroma { 8 } else { 16 };
    rows(data, width, qp, chroma, 0..height / n, |mx, my| {
        from_records(&record, mx, my)
    })
}

#[cfg(test)]
fn from_records(
    record: &impl Fn(usize, usize) -> Result<Record>,
    mx: usize,
    my: usize,
) -> Result<Strengths> {
    let q = record(mx, my)?;
    let left = if mx != 0 {
        Some(record(mx - 1, my)?)
    } else {
        None
    };
    let top = if my != 0 {
        Some(record(mx, my - 1)?)
    } else {
        None
    };
    Ok(strengths(
        q.side(),
        left.as_ref().map(Record::side),
        top.as_ref().map(Record::side),
    ))
}

#[cfg(test)]
fn row(
    data: &mut [u8],
    width: usize,
    qp: u8,
    chroma: bool,
    my: usize,
    record: impl Fn(usize, usize) -> Result<Record>,
) -> Result<()> {
    rows(data, width, qp, chroma, my..my + 1, |mx, y| {
        from_records(&record, mx, y)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oriented(row: &[u8], side: usize, vertical: bool) -> Vec<u8> {
        (0..side * side)
            .map(|p| row[if vertical { p % side } else { p / side }])
            .collect()
    }

    #[test]
    fn incremental_rows_match_whole_picture_with_mixed_edges() {
        for chroma in [false, true] {
            let n = if chroma { 8 } else { 16 };
            for (columns, rows) in [(1, 1), (1, 5), (5, 1), (5, 4)] {
                let width = columns * n;
                let height = rows * n;
                let raw: Vec<_> = (0..width * height)
                    .map(|p| 100 + ((p % width / 4 + p / width / 4) % 5) as u8 * 2)
                    .collect();
                let record = |mx, my| {
                    let mut record = Record::default();
                    if (mx + my) % 3 != 0 {
                        record.motion.intra = false;
                        record.nonzero = if mx % 2 == 0 { 0x55aa } else { 0 };
                        for (p, mv) in record.motion.vectors.iter_mut().enumerate() {
                            mv.x = (p % 4) as i32 * 4;
                            mv.y = (p / 4) as i32 * 4;
                        }
                    }
                    Ok(record)
                };
                for qp in [10, 22, 28, 40, 51] {
                    let mut expected = raw.clone();
                    picture(&mut expected, width, height, qp, chroma, record).unwrap();
                    let mut incremental = vec![0; raw.len()];
                    for my in 0..rows {
                        let start = my * n * width;
                        let end = start + n * width;
                        incremental[start..end].copy_from_slice(&raw[start..end]);
                        row(&mut incremental, width, qp, chroma, my, |mx, y| {
                            assert!(y <= my);
                            record(mx, y)
                        })
                        .unwrap();
                        assert!(incremental[end..].iter().all(|&p| p == 0));
                    }
                    assert_eq!(incremental, expected);
                }
            }
        }
    }

    #[test]
    fn strong_macroblock_edges_have_hand_derived_samples_at_every_qp() {
        for chroma in [false, true] {
            let n = if chroma { 8 } else { 16 };
            let side = n * 2;
            let input: Vec<_> = (0..side).map(|p| if p < n { 100 } else { 102 }).collect();
            for qp in 10..=51 {
                let mut expected = input.clone();
                if qp >= 16 {
                    expected[n - 1] = 101;
                    if !chroma {
                        expected[n - 2] = 101;
                        expected[n] = 101;
                    }
                }
                for vertical in [true, false] {
                    let mut data = oriented(&input, side, vertical);
                    intra(&mut data, side, side, qp, chroma).unwrap();
                    assert_eq!(
                        data,
                        oriented(&expected, side, vertical),
                        "qp={qp} chroma={chroma} vertical={vertical}"
                    );
                }
            }
        }
    }

    #[test]
    fn normal_internal_edges_apply_the_specified_clipping_and_order() {
        let mut input = [108; 16];
        input[..4].fill(100);
        let mut expected = input;
        expected[2..7].copy_from_slice(&[102, 103, 105, 106, 107]);
        for vertical in [true, false] {
            let mut data = oriented(&input, 16, vertical);
            intra(&mut data, 16, 16, 28, false).unwrap();
            assert_eq!(data, oriented(&expected, 16, vertical));
        }
    }

    #[test]
    fn threshold_equality_does_not_filter_and_picture_boundaries_are_untouched() {
        for chroma in [false, true] {
            let n = if chroma { 8 } else { 16 };
            let side = n * 2;
            for (qp, &alpha) in ALPHA.iter().enumerate().skip(10) {
                let row: Vec<_> = (0..side).map(|p| if p < n { 0 } else { alpha }).collect();
                for vertical in [true, false] {
                    let mut data = oriented(&row, side, vertical);
                    let before = data.clone();
                    intra(&mut data, side, side, qp as u8, chroma).unwrap();
                    assert_eq!(data, before, "alpha equality qp={qp}");
                }
            }
            let row: Vec<_> = (0..n)
                .map(|p| {
                    if p < 3 {
                        93
                    } else if p == 3 {
                        100
                    } else {
                        102
                    }
                })
                .collect();
            for vertical in [true, false] {
                let mut data = oriented(&row, n, vertical);
                let before = data.clone();
                intra(&mut data, n, n, 28, chroma).unwrap();
                assert_eq!(data, before, "beta equality chroma={chroma}");
            }
        }
    }

    fn segment(p: &Record, q: &Record, pi: usize, qi: usize, external: bool) -> u32 {
        if p.motion.intra || q.motion.intra {
            return if external { 4 } else { 3 };
        }
        if (p.nonzero & (1 << pi)) != 0 || (q.nonzero & (1 << qi)) != 0 {
            return 2;
        }
        let (p, q) = (p.motion.vectors[pi], q.motion.vectors[qi]);
        u32::from((p.x - q.x).abs() >= 4 || (p.y - q.y).abs() >= 4)
    }

    #[test]
    fn macroblock_strengths_match_the_segment_by_segment_derivation() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n) as i32
        };
        let record = |next: &mut dyn FnMut(u64) -> i32| {
            let mut r = Record::default();
            r.motion.intra = next(5) == 0;
            r.nonzero = if next(3) == 0 {
                0
            } else {
                next(1 << 16) as u16
            };
            let shape = next(4);
            let base = [next(17) - 8, next(17) - 8];
            for (i, mv) in r.motion.vectors.iter_mut().enumerate() {
                let part = match shape {
                    0 => 0,
                    1 => i / 8,
                    2 => i % 4 / 2,
                    _ => i,
                };
                *mv = if part == 0 || next(4) == 0 {
                    Mv {
                        x: base[0],
                        y: base[1],
                    }
                } else {
                    Mv {
                        x: base[0] + next(9) - 4,
                        y: base[1] + next(9) - 4,
                    }
                };
            }
            r
        };
        for _ in 0..20_000 {
            let (q, left, top) = (record(&mut next), record(&mut next), record(&mut next));
            let has = [next(2) == 0, next(2) == 0];
            let got = strengths(
                q.side(),
                has[0].then(|| left.side()),
                has[1].then(|| top.side()),
            );
            for (dir, ((p, has), words)) in [(&left, has[0]), (&top, has[1])]
                .into_iter()
                .zip(got)
                .enumerate()
            {
                for (edge, word) in words.into_iter().enumerate() {
                    for s in 0..4 {
                        let (qi, pi) = if dir == 0 {
                            (s * 4 + edge, s * 4 + if edge == 0 { 3 } else { edge - 1 })
                        } else {
                            (edge * 4 + s, (if edge == 0 { 3 } else { edge - 1 }) * 4 + s)
                        };
                        let expected = match (edge, has) {
                            (0, false) => 0,
                            (0, true) => segment(p, &q, pi, qi, true),
                            _ => segment(&q, &q, pi, qi, false),
                        };
                        assert_eq!(
                            word >> (8 * s) & 0xff,
                            expected,
                            "dir={dir} edge={edge} s={s}"
                        );
                    }
                }
            }
        }
    }

    /// Blocks that agree in all but one field of one block, which the check
    /// for a macroblock that predicts alike must not skip.
    #[test]
    fn a_block_that_differs_in_one_field_sets_the_edges_around_it() {
        let mut state = 0x1357_9bdf_2468_ace1_u64;
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) % n
        };
        let moved = |m: &MotionMb, i: usize, j: usize| {
            let uses = |list: usize| m.lists[i] >> list & 1 != 0;
            let far = |v: &[Mv; 16]| (v[i].x - v[j].x).abs() >= 4 || (v[i].y - v[j].y).abs() >= 4;
            m.lists[i] != m.lists[j]
                || (0..2).any(|list| uses(list) && m.refs[list][i] != m.refs[list][j])
                || uses(0) && far(&m.vectors)
                || uses(1) && far(&m.back)
        };
        let mut set = [0u32; 5];
        for _ in 0..50_000 {
            let mut vector = || Mv {
                x: below(9) as i32 - 4,
                y: below(9) as i32 - 4,
            };
            let (first, second) = (vector(), vector());
            let lists = 1 + below(3) as u8;
            let mut motion = MotionMb {
                intra: false,
                vectors: [first; 16],
                back: [second; 16],
                lists: [lists; 16],
                refs: [[below(4) as u8; 16], [below(2) as u8; 16]],
            };
            let (block, field) = (below(16) as usize, below(5) as usize);
            match field {
                0 => motion.vectors[block].x += 4,
                1 => motion.back[block].y -= 4,
                2 => motion.lists[block] = 1 + (lists + below(2) as u8) % 3,
                3 => motion.refs[0][block] ^= 1,
                _ => motion.refs[1][block] ^= 1,
            }
            let nonzero = if below(2) == 0 {
                0
            } else {
                (below(1 << 16) & below(1 << 16)) as u16
            };
            let side = Side {
                motion: &motion,
                nonzero,
            };
            let got = strengths(side, None, None);
            for (direction, words) in got.into_iter().enumerate() {
                assert_eq!(words[0], 0);
                for (edge, word) in words.into_iter().enumerate().skip(1) {
                    for segment in 0..4 {
                        let (i, j) = if direction == 0 {
                            (segment * 4 + edge, segment * 4 + edge - 1)
                        } else {
                            (edge * 4 + segment, edge * 4 + segment - 4)
                        };
                        let expected = if nonzero >> i & 1 != 0 || nonzero >> j & 1 != 0 {
                            2
                        } else {
                            u32::from(moved(&motion, i, j))
                        };
                        assert_eq!(
                            word >> (8 * segment) & 0xff,
                            expected,
                            "{motion:?} {nonzero:#x} direction {direction} edge {edge}"
                        );
                    }
                }
            }
            set[field] += u32::from(nonzero == 0 && got != [[0; 4]; 2]);
        }
        assert!(set.iter().all(|&n| n > 1_000), "{set:?}");
    }

    #[test]
    fn inter_strengths_follow_intra_then_coefficients_then_component_differences() {
        let edge0 = |p: &Record, q: &Record| strengths(q.side(), Some(p.side()), None)[0][0] & 0xff;
        let mut p = Record {
            motion: MotionMb {
                intra: false,
                ..MotionMb::default()
            },
            nonzero: 0,
        };
        let mut q = p;
        assert_eq!(edge0(&p, &q), 0);
        for delta in [-4, 4] {
            q.motion.vectors[0].x = delta;
            assert_eq!(edge0(&p, &q), 1);
            q.motion.vectors[0].x = 0;
            q.motion.vectors[0].y = delta;
            assert_eq!(edge0(&p, &q), 1);
            q.motion.vectors[0].y = 0;
        }
        q.motion.vectors[0].x = 3;
        q.motion.vectors[0].y = -3;
        assert_eq!(edge0(&p, &q), 0);
        p.nonzero = 1 << 3;
        assert_eq!(edge0(&p, &q), 2);
        p.nonzero = 0;
        q.nonzero = 1;
        assert_eq!(edge0(&p, &q), 2);
        p.motion.intra = true;
        assert_eq!(edge0(&p, &q), 4);
        assert_eq!(strengths(p.side(), None, None)[0][1] & 0xff, 3);
        assert_eq!(TC0_1[33], 2);
        assert_eq!(TC0_2[33], 2);
        assert_eq!(TC0_3[33], 3);
        assert_eq!([TC0_1[51], TC0_2[51], TC0_3[51]], [13, 17, 25]);
    }
}
