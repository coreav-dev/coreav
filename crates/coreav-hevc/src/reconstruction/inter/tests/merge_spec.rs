use super::*;
struct Pictures {
    pictures: Vec<RetainedPicture>,
    missing: Option<u64>,
}

impl crate::dpb::ReferenceProvider for Pictures {
    fn reference(&self, identity: ReferenceIdentity) -> Result<&RetainedPicture> {
        if self.missing == Some(identity.index) {
            return Err(Error::InvalidData("missing_picture"));
        }
        self.pictures
            .get(identity.index as usize)
            .ok_or(Error::InvalidData("picture_index"))
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Mvf {
    flag: [bool; 2],
    idx: [u8; 2],
    mv: [(i64, i64); 2],
}

fn mvf(motion: Motion) -> Mvf {
    let mut out = Mvf::default();
    for (x, value) in motion.lists().into_iter().enumerate() {
        if let Some(value) = value {
            out.flag[x] = true;
            out.idx[x] = value.index;
            out.mv[x] = (i64::from(value.vector.x), i64::from(value.vector.y));
        }
    }
    out
}

/// H.265 8.5.3.2.2 to 8.5.3.2.9 with 6.4.1 and 6.4.2, whole list first, then mergeIdx.
#[allow(clippy::too_many_arguments)]
fn specified(
    size: i64,
    ctb: u32,
    tile_split: Option<i64>,
    level: u32,
    cells: &[Cell],
    slice: u32,
    b_slice: bool,
    max: usize,
    lists: &[Vec<(i64, bool)>; 2],
    poc: i64,
    col: Option<(&RetainedPicture, bool)>,
    cu: (i64, i64, i64),
    orig: Pu,
    partition: Partition,
    orig_part: usize,
    merge_idx: usize,
) -> (Mvf, usize) {
    let (xc, yc, n) = cu;
    let (mut xp, mut yp, mut w, mut h, mut part) = (
        orig.x as i64,
        orig.y as i64,
        orig.width as i64,
        orig.height as i64,
        orig_part,
    );
    if level > 2 && n == 8 {
        (xp, yp, w, h, part) = (xc, yc, 8, 8, 0);
    }
    let single = level > 2 && n == 8;
    let zs = |x: i64, y: i64| -> i64 {
        let raster = (y >> ctb) * ((size + (1 << ctb) - 1) >> ctb) + (x >> ctb);
        let mut z = 0;
        for bit in 0..ctb - 2 {
            z |= ((x >> (2 + bit)) & 1) << (2 * bit);
            z |= ((y >> (2 + bit)) & 1) << (2 * bit + 1);
        }
        (raster << (2 * (ctb - 2))) + z
    };
    let cell = |x: i64, y: i64| cells[((y >> 2) * (size >> 2) + (x >> 2)) as usize];
    let available = |x: i64, y: i64| -> Option<Mvf> {
        let same = xc <= x && yc <= y && xc + n > x && yc + n > y;
        if !same {
            if x < 0 || y < 0 || x >= size || y >= size || zs(x, y) > zs(xp, yp) {
                return None;
            }
            if cell(x, y).slice() != slice {
                return None;
            }
            if tile_split.is_some_and(|at| (x < at) != (xp < at)) {
                return None;
            }
        } else if w << 1 == n && h << 1 == n && part == 1 && yc + h <= y && xc + w > x {
            return None;
        }
        cell(x, y).motion().map(mvf)
    };
    let region = |x: i64, y: i64| xp >> level == x >> level && yp >> level == y >> level;
    let tall = matches!(
        partition,
        Partition::Vertical | Partition::Left | Partition::Right
    );
    let flat = matches!(
        partition,
        Partition::Horizontal | Partition::Up | Partition::Down
    );
    let get = |x: i64, y: i64| if region(x, y) { None } else { available(x, y) };
    let a1 = if !single && part == 1 && tall {
        None
    } else {
        get(xp - 1, yp + h - 1)
    };
    let b1 = if !single && part == 1 && flat {
        None
    } else {
        get(xp + w - 1, yp - 1)
    };
    let b1_kept = b1.filter(|_| a1.is_none() || a1 != b1);
    let b0 = get(xp + w, yp - 1);
    let b0_kept = b0.filter(|_| b1.is_none() || b1 != b0);
    let a0 = get(xp - 1, yp + h);
    let a0_kept = a0.filter(|_| a1.is_none() || a1 != a0);
    let b2 = get(xp - 1, yp - 1);
    let four = [a1, b1_kept, b0_kept, a0_kept].iter().flatten().count() == 4;
    let b2_kept =
        b2.filter(|_| !(a1.is_some() && a1 == b2) && !(b1.is_some() && b1 == b2) && !four);
    let mut list: Vec<Mvf> = [a1, b1_kept, b0_kept, a0_kept, b2_kept]
        .into_iter()
        .flatten()
        .collect();
    let spatial = list.len();
    if let Some((picture, from_l0)) = col {
        let state = picture.reference.as_ref().unwrap();
        let backward = lists.iter().flatten().all(|&(p, _)| p - poc <= 0);
        let fetch = |x: usize, xcol: i64, ycol: i64| -> Option<(i64, i64)> {
            let (xcol, ycol) = ((xcol >> 4) << 4, (ycol >> 4) << 4);
            let found =
                picture.cells[((ycol >> 2) * (size >> 2) + (xcol >> 2)) as usize].motion()?;
            let [first, second] = found.lists();
            let value = match (first, second) {
                (None, Some(value)) => value,
                (Some(value), None) => value,
                (Some(a), Some(b)) => {
                    let n = if backward { x } else { usize::from(from_l0) };
                    [a, b][n]
                }
                _ => return None,
            };
            let source = state.references.entries[usize::from(value.reference)].unwrap();
            let (target_poc, target_long) = lists[x][0];
            if source.long_term != target_long {
                return None;
            }
            let mv = (i64::from(value.vector.x), i64::from(value.vector.y));
            let col_diff = i64::from(state.poc) - i64::from(source.poc);
            let cur_diff = poc - target_poc;
            if target_long || col_diff == cur_diff {
                return Some(mv);
            }
            let (td, tb) = (col_diff.clamp(-128, 127), cur_diff.clamp(-128, 127));
            let tx = (16384 + (td.abs() >> 1)) / td;
            let f = ((tb * tx + 32) >> 6).clamp(-4096, 4095);
            let s = |v: i64| ((f * v).signum() * (((f * v).abs() + 127) >> 8)).clamp(-32768, 32767);
            Some((s(mv.0), s(mv.1)))
        };
        let vector = |x: usize| {
            let (xb, yb) = (xp + w, yp + h);
            let mut found = None;
            if yp >> ctb == yb >> ctb && yb < size && xb < size {
                found = fetch(x, xb, yb);
            }
            found.or_else(|| fetch(x, xp + (w >> 1), yp + (h >> 1)))
        };
        let l0 = vector(0);
        let l1 = if b_slice { vector(1) } else { None };
        if l0.is_some() || l1.is_some() {
            list.push(Mvf {
                flag: [l0.is_some(), l1.is_some()],
                idx: [0, 0],
                mv: [l0.unwrap_or_default(), l1.unwrap_or_default()],
            });
        }
    }
    let original = list.len();
    if b_slice && original > 1 && original < max {
        const L0: [usize; 12] = [0, 1, 0, 2, 1, 2, 0, 3, 1, 3, 2, 3];
        const L1: [usize; 12] = [1, 0, 2, 0, 2, 1, 3, 0, 3, 1, 3, 2];
        let mut comb = 0;
        loop {
            let (a, b) = (list[L0[comb]], list[L1[comb]]);
            if a.flag[0] && b.flag[1] {
                let (pa, _) = lists[0][usize::from(a.idx[0])];
                let (pb, _) = lists[1][usize::from(b.idx[1])];
                if pa != pb || a.mv[0] != b.mv[1] {
                    list.push(Mvf {
                        flag: [true; 2],
                        idx: [a.idx[0], b.idx[1]],
                        mv: [a.mv[0], b.mv[1]],
                    });
                }
            }
            comb += 1;
            if comb == original * (original - 1) || list.len() == max {
                break;
            }
        }
    }
    let refs = if b_slice {
        lists[0].len().min(lists[1].len())
    } else {
        lists[0].len()
    };
    let mut zero = 0;
    while list.len() < max {
        let idx = if zero < refs { zero as u8 } else { 0 };
        list.push(Mvf {
            flag: [true, b_slice],
            idx: [idx, if b_slice { idx } else { 0 }],
            mv: [(0, 0); 2],
        });
        zero += 1;
    }
    let mut chosen = list[merge_idx];
    if chosen.flag == [true; 2] && orig.width + orig.height == 12 {
        chosen.flag[1] = false;
        chosen.idx[1] = 0;
        chosen.mv[1] = (0, 0);
    }
    (chosen, spatial)
}

#[test]
fn merge_equals_the_specification_on_random_pictures() -> Result<()> {
    let rounds: usize = 400;
    let mut state: u64 = 0x1234_5678_9abc_def1;
    let mut below = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) % n as u64) as usize
    };
    let size = 128usize;
    let (mut refused, mut saved) = (0usize, 0usize);
    let mut by_index = [[0usize; 5]; 2];
    let mut kinds = [0usize; 3];
    for _ in 0..rounds {
        let ctb = 4 + below(3) as u32;
        let tiles = if below(3) == 0 { 2 } else { 1 };
        let mut fixture = Fixture::new(8, 1)?;
        fixture.sps.width = 128;
        fixture.sps.height = 128;
        fixture.sps.visible_width = 128;
        fixture.sps.visible_height = 128;
        fixture.sps.ctb_log2 = ctb;
        fixture.sps.min_tb_log2 = 2;
        fixture.sps.ctu_count = (128 >> ctb) * (128 >> ctb);
        fixture.pps.tiles = tiles == 2;
        fixture.pps.tile_columns = tiles;
        fixture.pps.parallel_merge_log2 = 2 + below(ctb as usize - 1) as u32;
        fixture.layout = crate::ctu::Layout::new(&fixture.sps, &fixture.pps)?;
        let small = fixture.info;
        fixture.info.width = 128;
        fixture.info.height = 128;
        fixture.info.visible_width = 128;
        fixture.info.visible_height = 128;
        fixture.info.ctb_log2 = ctb;
        fixture.info.tiles = tiles == 2;
        let poc = 40i32;
        let low_delay = below(3) == 0;
        let mut references = References {
            before: 2,
            after: 2,
            long_term: 1,
            ..References::default()
        };
        let pocs = if low_delay {
            references.before = 4;
            references.after = 0;
            [39, 36, 30, -120, 7]
        } else {
            [36, 32, 41 + below(4) as i32, 60, 7]
        };
        for (i, value) in pocs.into_iter().enumerate() {
            references.entries[i] = Some(ReferenceIdentity {
                index: i as u64,
                poc: value,
                long_term: i == 4,
            });
        }
        let kind = below(2) as u32;
        let active = [
            1 + below(5) as u8,
            if kind == 0 { 1 + below(5) as u8 } else { 0 },
        ];
        let mut inter = controls(active);
        for (list, count) in active.into_iter().enumerate() {
            if count > 0 && below(2) == 0 {
                let mut entries = [0; 15];
                for entry in &mut entries {
                    *entry = below(5) as _;
                }
                inter.modifications[list] = Some(entries);
            }
        }
        inter.max_merge_candidates = 1 + below(5) as u8;
        let col_l0 = kind == 1 || below(2) == 0;
        inter.collocated = (below(4) != 0).then(|| crate::slice::Collocated {
            from_l0: col_l0,
            index: below(usize::from(active[usize::from(!col_l0)])) as u8,
        });
        let lists = Lists::new(&references, &inter, kind)?;
        let pool: Vec<Motion> = (0..2 + below(5))
            .map(|_| {
                let shape = if kind == 0 { below(3) } else { 0 };
                let mut one = |list: usize| {
                    let wide = below(5) == 0;
                    let mut v = || {
                        if wide {
                            [i16::MIN, i16::MAX, 9000, -9001][below(4)]
                        } else {
                            below(3) as i16 * 4 - 4
                        }
                    };
                    let value = vector(v(), v());
                    lists.get(list, below(usize::from(active[list])) as u8, value)
                };
                Ok(match shape {
                    0 => Motion::L0(one(0)?),
                    1 => Motion::L1(one(1)?),
                    _ => Motion::Bi([one(0)?, one(1)?]),
                })
            })
            .collect::<Result<_>>()?;
        let mut pictures = Vec::new();
        for i in 0..5u64 {
            let mut picture = RetainedPicture::for_test(i, small, None);
            picture.info = fixture.info;
            let own = pocs[i as usize];
            let mut held = References {
                before: 3,
                after: 0,
                long_term: 1,
                ..References::default()
            };
            for (slot, back) in [1, 5 + below(200) as i32, 3, 9].into_iter().enumerate() {
                held.entries[slot] = Some(ReferenceIdentity {
                    index: 100 + slot as u64,
                    poc: own - back,
                    long_term: slot == 3,
                });
            }
            if below(2) == 0 {
                held.before = 2;
                held.after = 1;
                held.entries[2] = Some(ReferenceIdentity {
                    index: 102,
                    poc: own + 4,
                    long_term: false,
                });
            }
            picture.reference = Some(ReferenceState {
                poc: own,
                references: held,
            });
            let blank = picture.cells[0];
            picture.cells = vec![blank; size * size / 16].into_boxed_slice();
            for cell in &mut picture.cells {
                if below(5) == 0 {
                    continue;
                }
                let shape = below(3);
                let mut one = || MotionReference {
                    reference: below(4) as u8,
                    index: below(4) as u8,
                    vector: vector(below(65536) as u16 as i16, below(400) as i16 - 200),
                };
                cell.set_mode(None);
                cell.set_motion(Some(match shape {
                    0 => Motion::L0(one()),
                    1 => Motion::L1(one()),
                    _ => Motion::Bi([one(), one()]),
                }));
            }
            pictures.push(picture);
        }
        let entry = |list: usize, index: u8| lists.get(list, index, ZERO).map(|v| v.reference);
        let collocated = match inter.collocated {
            Some(c) => Some((
                usize::from(entry(usize::from(!c.from_l0), c.index)?),
                c.from_l0,
            )),
            None => None,
        };
        let missing = collocated
            .filter(|_| below(4) == 0)
            .map(|(at, _)| at as u64);
        let provider = Pictures { pictures, missing };
        let mut expected_lists = [Vec::new(), Vec::new()];
        for list in 0..2 {
            for index in 0..active[list] {
                let id = identity(&references, entry(list, index)?)?;
                expected_lists[list].push((i64::from(id.poc), id.long_term));
            }
        }
        let input = fixture.input(kind, inter);
        let mut frame =
            crate::reconstruction::Frame::new_full(&input, poc, references, 0, 10_000_000, None)?;
        let other_slice = below(3) == 0;
        let boundary = below(fixture.sps.ctu_count as usize);
        let columns = 128usize >> ctb;
        for (i, cell) in frame.cells.iter_mut().enumerate() {
            let (x, y) = (i % 32 * 4, i / 32 * 4);
            let raster = (y >> ctb) * columns + (x >> ctb);
            cell.set_slice(if other_slice && raster < boundary {
                7
            } else {
                1
            });
            if below(6) == 0 {
                cell.set_mode(coreav_kernels_hevc::IntraMode::new(1).ok());
                cell.set_motion(None);
            } else {
                cell.set_mode(None);
                cell.set_motion(Some(pool[below(pool.len())]));
            }
        }
        let mut walker = syntax::Walker {
            rows: crate::reconstruction::rows::SampleRows::full(),
            frame: &mut frame,
            input: &input,
            location: fixture.layout.at_raster(0)?,
            slice: 1,
            dpb: Some(&provider),
            lists: Default::default(),
        };
        for _ in 0..120 {
            let log2 = 3 + below(ctb as usize - 2) as u32;
            let n = 1usize << log2;
            let (x, y) = (below(128 / n) * n, below(128 / n) * n);
            let raster = (y >> ctb) * columns + (x >> ctb);
            if other_slice && raster < boundary {
                continue;
            }
            walker.location = fixture.layout.at_raster(raster as u32)?;
            let partition = [
                Partition::Full,
                Partition::Horizontal,
                Partition::Vertical,
                Partition::Quad,
                Partition::Up,
                Partition::Down,
                Partition::Left,
                Partition::Right,
            ][if log2 == 3 { below(3) } else { below(8) }];
            let area = syntax::Area { x, y, log2 };
            let (units, count) = partition.units(area)?;
            let part = below(count);
            for index in 0..usize::from(inter.max_merge_candidates) {
                let actual = merge(&walker, units[part], area, partition, part, index as u8);
                let (want, spatial) = specified(
                    128,
                    ctb,
                    (tiles == 2).then_some(64),
                    fixture.pps.parallel_merge_log2,
                    &walker.frame.cells,
                    1,
                    kind == 0,
                    usize::from(inter.max_merge_candidates),
                    &expected_lists,
                    i64::from(poc),
                    collocated.map(|(at, from)| (&provider.pictures[at], from)),
                    (x as i64, y as i64, n as i64),
                    units[part],
                    partition,
                    part,
                    index,
                );
                let label = format!(
                    "ctb {ctb} level {} {partition:?} part {part} at {x},{y}+{n} index {index}",
                    fixture.pps.parallel_merge_log2
                );
                if missing.is_some() && index >= spatial {
                    assert!(actual.is_err(), "missing picture used: {label}");
                    refused += 1;
                    continue;
                }
                if missing.is_some() {
                    saved += 1;
                }
                let actual = actual.unwrap_or_else(|error| panic!("{error:?} {label}"));
                assert_eq!(mvf(actual.motion), want, "{label}");
                kinds[if index < spatial {
                    0
                } else if actual.temporal {
                    1
                } else {
                    2
                }] += 1;
                by_index[kind as usize][index] += 1;
            }
        }
    }
    assert!(by_index.iter().flatten().all(|count| *count > 1000));
    assert!(kinds.iter().all(|count| *count > 1000) && refused > 1000 && saved > 1000);
    Ok(())
}

#[test]
fn every_catalog_entry_keeps_its_own_picture() -> Result<()> {
    let fixture = Fixture::new(8, 1)?;
    let input = fixture.input(1, controls([1, 0]));
    let provider = Pictures {
        pictures: (0..16)
            .map(|index| RetainedPicture::for_test(index, fixture.info, None))
            .collect(),
        missing: None,
    };
    let mut frame =
        crate::reconstruction::Frame::new_full(&input, 2, catalog(), 0, 1_000_000, None)?;
    let walker = syntax::Walker {
        rows: crate::reconstruction::rows::SampleRows::full(),
        frame: &mut frame,
        input: &input,
        location: fixture.layout.at_raster(0)?,
        slice: 1,
        dpb: Some(&provider),
        lists: Default::default(),
    };
    let lists = Lists::new(&catalog(), &controls([1, 0]), 1)?;
    for entry in (0..16).chain(0..16) {
        let identity = ReferenceIdentity {
            index: u64::from(entry),
            poc: 0,
            long_term: false,
        };
        let Reference::Complete(found) = lists.picture(entry, identity, &walker)?.picture else {
            return Err(Error::InvalidData("test"));
        };
        assert!(core::ptr::eq(found, &provider.pictures[usize::from(entry)]));
    }
    Ok(())
}
