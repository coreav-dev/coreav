use super::{Cell, Frame, Memory, Motion, MotionReference, ReclaimMemory, rows::SampleRows};
use crate::{Error, PictureInfo, Result, dpb::References};
use core::ops::Range;
use coreav_kernels_hevc::{
    self as kernels, BitDepth, BoundaryStrength, EdgeAxis, EdgeSegment, SaoBand, SaoEdge,
};

fn transform_boundary(
    cell: Cell,
    position: [usize; 2],
    ctb_log2: u32,
    horizontal: bool,
) -> Result<bool> {
    let size = 1usize
        .checked_shl(
            ctb_log2
                .checked_sub(u32::from(cell.depth()))
                .ok_or(Error::InvalidData("filter_cu_depth"))?,
        )
        .ok_or(Error::InvalidData("filter_cu_depth"))?;
    let coordinate = if horizontal { position[1] } else { position[0] };
    Ok(cell.transform_edges() & (1 << usize::from(horizontal)) != 0 || coordinate % size == 0)
}

fn nearby(first: MotionReference, second: MotionReference) -> bool {
    (i32::from(first.vector.x) - i32::from(second.vector.x)).abs() < 4
        && (i32::from(first.vector.y) - i32::from(second.vector.y)).abs() < 4
}

fn strength(
    p: Cell,
    q: Cell,
    references: Option<&References>,
    transform: bool,
) -> Result<BoundaryStrength> {
    if !p.has_motion() || !q.has_motion() {
        return Ok(BoundaryStrength::Two);
    }
    if transform && (p.luma_residual() || q.luma_residual()) {
        return Ok(BoundaryStrength::One);
    }
    let (Some(pmotion), Some(qmotion)) = (p.motion(), q.motion()) else {
        return Ok(BoundaryStrength::Two);
    };
    let references = references.ok_or(Error::InvalidData("filter_reference_catalog"))?;
    let same = |first: MotionReference, second: MotionReference| -> Result<bool> {
        let first = references
            .entries
            .get(usize::from(first.reference))
            .copied()
            .flatten()
            .ok_or(Error::InvalidData("filter_reference_catalog"))?;
        let second = references
            .entries
            .get(usize::from(second.reference))
            .copied()
            .flatten()
            .ok_or(Error::InvalidData("filter_reference_catalog"))?;
        Ok(first.index == second.index)
    };
    let equivalent = match (pmotion, qmotion) {
        (Motion::L0(p) | Motion::L1(p), Motion::L0(q) | Motion::L1(q)) => {
            same(p, q)? && nearby(p, q)
        }
        (Motion::Bi([p0, p1]), Motion::Bi([q0, q1])) => {
            same(p0, q0)? && same(p1, q1)? && nearby(p0, q0) && nearby(p1, q1)
                || same(p0, q1)? && same(p1, q0)? && nearby(p0, q1) && nearby(p1, q0)
        }
        _ => false,
    };
    Ok(if equivalent {
        BoundaryStrength::Zero
    } else {
        BoundaryStrength::One
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct Sao {
    pub kind: u8,
    pub offsets: [i16; 4],
    pub class: u8,
    pub band: u8,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Ctu {
    pub seen: bool,
    pub order: u32,
    pub tile: u32,
    pub slice: u32,
    pub across_tiles: bool,
    pub across_slices: bool,
    pub deblock_disabled: bool,
    pub offsets: [i32; 2],
    pub chroma_offsets: [i32; 2],
    pub sao: [Sao; 3],
}

const MAX_BANDS: usize = 16;
const STACK_BYTES: usize = 2 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    deblock_edges: [u64; 3],
    deblock_changed_samples: [u64; 3],
    sao_blocks: [u64; 3],
    sao_changed_samples: [u64; 3],
    boundary_strengths: [u64; 3],
    boundary_changed_samples: [[u64; 3]; 3],
}

fn add<const N: usize>(target: &mut [u64; N], source: [u64; N]) {
    for (target, source) in target.iter_mut().zip(source) {
        *target += source;
    }
}

impl Counts {
    fn add(&mut self, other: Self) {
        add(&mut self.deblock_edges, other.deblock_edges);
        add(
            &mut self.deblock_changed_samples,
            other.deblock_changed_samples,
        );
        add(&mut self.sao_blocks, other.sao_blocks);
        add(&mut self.sao_changed_samples, other.sao_changed_samples);
        add(&mut self.boundary_strengths, other.boundary_strengths);
        for (target, source) in self
            .boundary_changed_samples
            .iter_mut()
            .zip(other.boundary_changed_samples)
        {
            add(target, source);
        }
    }
}

#[derive(Clone, Copy)]
struct Filter<'a> {
    info: PictureInfo,
    depth: BitDepth,
    cells: &'a [Cell],
    ctus: &'a [Ctu],
    references: Option<&'a References>,
    deadline: Option<std::time::Instant>,
    cell_origin: usize,
}

/// Working lines for SAO over a picture filtered one CTU row at a time.
#[derive(Default)]
struct SaoRows {
    /// The strongest SAO kind each component uses anywhere in the picture.
    used: [u8; 3],
    /// Deblocked samples of the current row and one line on each side.
    source: Vec<u16>,
    /// The last deblocked line above the current row.
    above: [Vec<u16>; 3],
}

fn rows(origin: usize) -> SampleRows<'static> {
    SampleRows {
        origin,
        above: None,
        above_y: 0,
    }
}

struct Band<'p> {
    origin: usize,
    edges: Range<usize>,
    planes: [&'p mut [u16]; 3],
}

type Span = (Range<usize>, Range<usize>);
type Slot = std::sync::Mutex<Option<(Counts, Result<()>)>>;

fn split_rows<'p>(
    plane: &'p mut [u16],
    width: usize,
    scale: usize,
    spans: &[Span],
) -> Result<[Option<&'p mut [u16]>; MAX_BANDS]> {
    let mut parts: [Option<&'p mut [u16]>; MAX_BANDS] = Default::default();
    let mut rest = plane;
    for (part, (samples, _)) in parts.iter_mut().zip(spans) {
        let length = samples
            .len()
            .checked_div(scale)
            .and_then(|rows| rows.checked_mul(width))
            .ok_or(Error::InvalidData("filter_band"))?;
        let (head, tail) = rest
            .split_at_mut_checked(length)
            .ok_or(Error::InvalidData("filter_band"))?;
        *part = Some(head);
        rest = tail;
    }
    Ok(parts)
}

fn split_bands<'p>(
    planes: &'p mut [Vec<u16>; 3],
    width: usize,
    spans: &[Span],
) -> Result<[Option<Band<'p>>; MAX_BANDS]> {
    let [y, cb, cr] = planes.each_mut();
    let luma = split_rows(y, width, 1, spans)?;
    let cb = split_rows(cb, width / 2, 2, spans)?;
    let cr = split_rows(cr, width / 2, 2, spans)?;
    let mut bands: [Option<Band<'p>>; MAX_BANDS] = Default::default();
    for ((((band, (samples, edges)), y), cb), cr) in
        bands.iter_mut().zip(spans).zip(luma).zip(cb).zip(cr)
    {
        if let (Some(y), Some(cb), Some(cr)) = (y, cb, cr) {
            *band = Some(Band {
                origin: samples.start,
                edges: edges.clone(),
                planes: [y, cb, cr],
            });
        }
    }
    Ok(bands)
}

fn in_bands<B: Send>(
    items: [Option<B>; MAX_BANDS],
    work: impl Fn(B, &mut Counts) -> Result<()> + Sync,
) -> (Counts, Result<()>) {
    let count = items.iter().take_while(|item| item.is_some()).count();
    let slots = items.map(std::sync::Mutex::new);
    let results: [Slot; MAX_BANDS] = core::array::from_fn(|_| std::sync::Mutex::new(None));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run = || {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (Some(slot), Some(result)) = (slots.get(index), results.get(index)) else {
                return;
            };
            let Some(item) = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            else {
                return;
            };
            let mut counts = Counts::default();
            let outcome = super::caught(|| work(item, &mut counts));
            *result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((counts, outcome));
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..count {
            let _ = std::thread::Builder::new()
                .stack_size(STACK_BYTES)
                .spawn_scoped(scope, run);
        }
        run();
    });
    let mut total = Counts::default();
    let mut first = Ok(());
    for result in results.into_iter().take(count) {
        let (counts, outcome) = result
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or((Counts::default(), Err(Error::Internal("filter_band"))));
        total.add(counts);
        if first.is_ok() {
            first = outcome;
        }
    }
    (total, first)
}

impl<'a> Filter<'a> {
    fn check_deadline(&self) -> Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(Error::Limit("decode_deadline"));
        }
        Ok(())
    }

    fn filter_ctu(&self, x: usize, y: usize) -> Result<&'a Ctu> {
        let columns = self.info.width.div_ceil(1 << self.info.ctb_log2) as usize;
        self.ctus
            .get((y >> self.info.ctb_log2) * columns + (x >> self.info.ctb_log2))
            .filter(|c| c.seen)
            .ok_or(Error::InvalidData("filter_ctu_address"))
    }

    fn across(&self, a: [usize; 2], b: [usize; 2]) -> Result<bool> {
        let log2 = self.info.ctb_log2;
        let same = a[0] >> log2 == b[0] >> log2 && a[1] >> log2 == b[1] >> log2;
        let a = self.filter_ctu(a[0], a[1])?;
        if same {
            return Ok(true);
        }
        let b = self.filter_ctu(b[0], b[1])?;
        if a.tile != b.tile && !a.across_tiles {
            return Ok(false);
        }
        Ok(a.slice == b.slice
            || if a.order > b.order {
                a.across_slices
            } else {
                b.across_slices
            })
    }

    fn cell_row(&self, y: usize) -> Result<&'a [Cell]> {
        let columns = self.info.width as usize / 4;
        let first = rows(self.cell_origin).cell_at(self.info, 0, y)?;
        self.cells
            .get(first..first + columns)
            .ok_or(Error::InvalidData("intra_cell_address"))
    }

    fn deblock(
        &self,
        planes: &mut [&mut [u16]; 3],
        sample_origin: usize,
        horizontal: bool,
        rows: Range<usize>,
        counts: &mut Counts,
    ) -> Result<()> {
        let height = self.info.height as usize;
        if rows.start > rows.end || rows.end > height || rows.start % 8 != 0 || rows.end % 8 != 0 {
            return Err(Error::InvalidData("filter_row_range"));
        }
        let (lines, step) = if horizontal {
            (rows.start + 8..(rows.end + 1).min(height), 8)
        } else {
            (rows, 4)
        };
        let ctus = (self.info.width as usize).div_ceil(1 << self.info.ctb_log2);
        for y in lines.step_by(step) {
            if y % 8 == 0 {
                self.check_deadline()?;
            }
            let near = self.cell_row(y)?;
            let far = if horizontal {
                self.cell_row(y - 4)?
            } else {
                near
            };
            for column in 0..ctus {
                self.deblock_ctu(
                    planes,
                    sample_origin,
                    horizontal,
                    [column, y],
                    [far, near],
                    counts,
                )?;
            }
        }
        Ok(())
    }

    /// Filters the boundaries of one CTU column at luma row `y`: every vertical boundary
    /// over four lines, or the one horizontal boundary above `y`.
    fn deblock_ctu(
        &self,
        planes: &mut [&mut [u16]; 3],
        sample_origin: usize,
        horizontal: bool,
        [column, y]: [usize; 2],
        [far, near]: [&[Cell]; 2],
        counts: &mut Counts,
    ) -> Result<()> {
        let log2 = self.info.ctb_log2;
        let width = self.info.width as usize;
        let left = column << log2;
        let right = (left + (1 << log2)).min(width);
        let ctu = self.filter_ctu(left, y)?;
        if ctu.deblock_disabled {
            return Ok(());
        }
        let missing = Error::InvalidData("intra_cell_address");
        let (first, axis, chroma_row) = if horizontal {
            (left, EdgeAxis::Horizontal, y % 16 == 0)
        } else {
            (left.max(8), EdgeAxis::Vertical, y % 8 == 0)
        };
        let near_cells = near.get(first / 4..right / 4).ok_or(missing)?;
        let far_cells = if horizontal {
            far.get(first / 4..right / 4)
        } else {
            far.get(first / 4 - 1..right / 4 - 1)
        }
        .ok_or(missing)?;
        let pitch = if horizontal { 1 } else { 2 };
        let mut coded = 0u32;
        for (index, cells) in near_cells.chunks_exact(pitch).enumerate() {
            let edges = cells.first().map_or(0, |cell| cell.edges());
            coded |= u32::from(edges >> u8::from(horizontal) & 1) << index;
        }
        if coded == 0 {
            return Ok(());
        }
        {
            let mut repeated = core::hint::black_box(coded);
            let mut spare = Counts::default();
            let mut luma = [EdgeSegment::SKIP; 16];
            let mut chroma = [[EdgeSegment::SKIP; 8]; 2];
            let (mut any_luma, mut any_chroma) = (false, false);
            let mut across = None;
            while repeated != 0 {
                let index = repeated.trailing_zeros() as usize;
                repeated &= repeated - 1;
                let (Some(p), Some(q), Some(segment)) = (
                    far_cells.get(index * pitch),
                    near_cells.get(index * pitch),
                    luma.get_mut(index),
                ) else {
                    return Err(missing);
                };
                let x = first + index * 4 * pitch;
                let position = [x, y];
                if (if horizontal { y } else { x }) % (1 << log2) == 0 {
                    let permitted = match across {
                        Some(permitted) => permitted,
                        None => {
                            let neighbour = if horizontal { [x, y - 1] } else { [x - 1, y] };
                            *across.insert(self.across(position, neighbour)?)
                        }
                    };
                    if !permitted {
                        continue;
                    }
                }
                let residual = p.luma_residual() || q.luma_residual();
                let transform = residual && transform_boundary(*q, position, log2, horizontal)?;
                let strength = strength(*p, *q, self.references, transform)?;
                *spare
                    .boundary_strengths
                    .get_mut(usize::from(strength.value()))
                    .ok_or(Error::InvalidData("filter_boundary_strength"))? += 1;
                if strength == BoundaryStrength::Zero {
                    continue;
                }
                let qp = (i32::from(q.qp()) + i32::from(p.qp()) + 1) >> 1;
                let protected = [p.protected(), q.protected()];
                *segment = EdgeSegment::luma(self.depth, qp, ctu.offsets, strength, protected)?;
                any_luma = true;
                spare.deblock_edges[0] += 1;
                if !chroma_row || strength != BoundaryStrength::Two {
                    continue;
                }
                let slot = if horizontal {
                    (x % 8 == 0).then_some(index / 2)
                } else {
                    (x % 16 == 0).then_some((x - left) / 16)
                };
                let Some(slot) = slot else {
                    continue;
                };
                for (segments, offset) in chroma.iter_mut().zip(ctu.chroma_offsets) {
                    *segments
                        .get_mut(slot)
                        .ok_or(Error::InvalidData("filter_component"))? =
                        EdgeSegment::chroma(self.depth, qp + offset, ctu.offsets[1], protected)?;
                }
                any_chroma = true;
                spare.deblock_edges[1] += 1;
                spare.deblock_edges[2] += 1;
            }
            core::hint::black_box((&luma, &chroma, any_luma, any_chroma, &spare.deblock_edges));
        }
        let mut luma = [EdgeSegment::SKIP; 16];
        let mut chroma = [[EdgeSegment::SKIP; 8]; 2];
        let (mut any_luma, mut any_chroma) = (false, false);
        let mut across = None;
        while coded != 0 {
            let index = coded.trailing_zeros() as usize;
            coded &= coded - 1;
            let (Some(p), Some(q), Some(segment)) = (
                far_cells.get(index * pitch),
                near_cells.get(index * pitch),
                luma.get_mut(index),
            ) else {
                return Err(missing);
            };
            let x = first + index * 4 * pitch;
            let position = [x, y];
            if (if horizontal { y } else { x }) % (1 << log2) == 0 {
                let permitted = match across {
                    Some(permitted) => permitted,
                    None => {
                        let neighbour = if horizontal { [x, y - 1] } else { [x - 1, y] };
                        *across.insert(self.across(position, neighbour)?)
                    }
                };
                if !permitted {
                    continue;
                }
            }
            let residual = p.luma_residual() || q.luma_residual();
            let transform = residual && transform_boundary(*q, position, log2, horizontal)?;
            let strength = strength(*p, *q, self.references, transform)?;
            *counts
                .boundary_strengths
                .get_mut(usize::from(strength.value()))
                .ok_or(Error::InvalidData("filter_boundary_strength"))? += 1;
            if strength == BoundaryStrength::Zero {
                continue;
            }
            let qp = (i32::from(q.qp()) + i32::from(p.qp()) + 1) >> 1;
            let protected = [p.protected(), q.protected()];
            *segment = EdgeSegment::luma(self.depth, qp, ctu.offsets, strength, protected)?;
            any_luma = true;
            counts.deblock_edges[0] += 1;
            if !chroma_row || strength != BoundaryStrength::Two {
                continue;
            }
            let slot = if horizontal {
                (x % 8 == 0).then_some(index / 2)
            } else {
                (x % 16 == 0).then_some((x - left) / 16)
            };
            let Some(slot) = slot else {
                continue;
            };
            for (segments, offset) in chroma.iter_mut().zip(ctu.chroma_offsets) {
                *segments
                    .get_mut(slot)
                    .ok_or(Error::InvalidData("filter_component"))? =
                    EdgeSegment::chroma(self.depth, qp + offset, ctu.offsets[1], protected)?;
            }
            any_chroma = true;
            counts.deblock_edges[1] += 1;
            counts.deblock_edges[2] += 1;
        }
        let missing = Error::InvalidData("deblock_sample");
        let [plane, cb, cr] = planes;
        if any_luma {
            let origin = self::rows(sample_origin).offset(0, width)?;
            let start = if horizontal {
                (y - 4) * width + left
            } else {
                y * width + first - 4
            };
            let window = start
                .checked_sub(origin)
                .and_then(|start| plane.get_mut(start..))
                .ok_or(missing)?;
            let segments = luma
                .get(..near_cells.len().div_ceil(pitch))
                .ok_or(missing)?;
            let changed = kernels::deblock_luma_run(self.depth, window, width, axis, segments)?;
            for (strength, changed) in changed.into_iter().enumerate() {
                count_changed(counts, 0, strength, changed)?;
            }
        }
        if any_chroma {
            let width = width / 2;
            let origin = self::rows(sample_origin).offset(1, width)?;
            let skipped = usize::from(!horizontal && left == 0);
            let start = if horizontal {
                (y / 2 - 2) * width + left / 2
            } else {
                y / 2 * width + left / 2 + skipped * 8 - 2
            };
            let count = if horizontal {
                (right - left) / 8
            } else {
                (right - left).div_ceil(16)
            };
            for (component, (plane, segments)) in
                [&mut *cb, &mut *cr].into_iter().zip(&chroma).enumerate()
            {
                let window = start
                    .checked_sub(origin)
                    .and_then(|start| plane.get_mut(start..))
                    .ok_or(missing)?;
                let segments = segments.get(skipped..count).ok_or(missing)?;
                let changed =
                    kernels::deblock_chroma_run(self.depth, window, width, axis, segments)?;
                count_changed(counts, component + 1, 2, changed)?;
            }
        }
        Ok(())
    }

    /// Applies SAO to whole CTU rows of one component. `source` holds its deblocked samples
    /// from sample `source_start`, one line beyond `rows` where the picture has one.
    #[expect(
        clippy::too_many_arguments,
        reason = "separate source and output windows of one SAO band"
    )]
    fn sao(
        &self,
        component: usize,
        source: Option<&[u16]>,
        source_start: usize,
        output: &mut [u16],
        output_origin: usize,
        rows: Range<usize>,
        counts: &mut Counts,
    ) -> Result<()> {
        let ctb = 1usize << self.info.ctb_log2;
        if rows.start > rows.end
            || rows.end > self.info.height as usize
            || rows.start % ctb != 0
            || rows.end != self.info.height as usize && rows.end % ctb != 0
        {
            return Err(Error::InvalidData("filter_row_range"));
        }
        let scale = if component == 0 { 1 } else { 2 };
        let width = self.info.width as usize / scale;
        let height = self.info.height as usize / scale;
        let side = ctb / scale;
        let origin = self::rows(output_origin).offset(component, width)?;
        for cy in (rows.start / scale..rows.end / scale).step_by(side) {
            self.check_deadline()?;
            for cx in (0..width).step_by(side) {
                let sao = *self
                    .filter_ctu(cx * scale, cy * scale)?
                    .sao
                    .get(component)
                    .ok_or(Error::InvalidData("sao_component"))?;
                if sao.kind == 0 {
                    continue;
                }
                *counts
                    .sao_blocks
                    .get_mut(component)
                    .ok_or(Error::InvalidData("sao_component"))? += 1;
                let block = [cx, cy, (cx + side).min(width), (cy + side).min(height)];
                let mut changed = 0;
                if sao.kind == 1 {
                    let band = SaoBand::new(self.depth, sao.offsets, sao.band)?;
                    self.unprotected(block, scale, |[x0, y0, x1, y1]| {
                        let window = (y0 * width + x0)
                            .checked_sub(origin)
                            .and_then(|start| output.get_mut(start..))
                            .ok_or(Error::InvalidData("sao_sample"))?;
                        changed += band.apply_rows(window, width, [x1 - x0, y1 - y0])?;
                        Ok(())
                    })?;
                } else {
                    let edge = SaoEdge::new(self.depth, sao.offsets)?;
                    let source = source.ok_or(Error::InvalidData("sao_source"))?;
                    let (direction, neighbour) = match sao.class {
                        0 => ([1, 0], 1),
                        1 => ([0, 1], width),
                        2 => ([1, 1], width + 1),
                        3 => ([-1, 1], width - 1),
                        _ => return Err(Error::InvalidData("sao_class")),
                    };
                    self.available(block, [width, height], scale, direction, |run| {
                        self.unprotected(run, scale, |[x0, y0, x1, y1]| {
                            let first = y0 * width + x0;
                            let window = first
                                .checked_sub(origin)
                                .and_then(|start| output.get_mut(start..))
                                .ok_or(Error::InvalidData("sao_sample"))?;
                            let start = first
                                .checked_sub(source_start)
                                .ok_or(Error::InvalidData("sao_sample"))?;
                            changed += edge.apply_rows(
                                source,
                                start,
                                neighbour,
                                window,
                                width,
                                [x1 - x0, y1 - y0],
                            )?;
                            Ok(())
                        })
                    })?;
                }
                *counts
                    .sao_changed_samples
                    .get_mut(component)
                    .ok_or(Error::InvalidData("sao_component"))? += changed;
            }
        }
        Ok(())
    }

    /// Filters one CTU row at a time: its vertical boundaries, then the horizontal
    /// boundaries and SAO of the row above, whose last lines they complete.
    fn filter_rows(
        &self,
        planes: &mut [&mut [u16]; 3],
        sao: &mut SaoRows,
        counts: &mut Counts,
    ) -> Result<()> {
        let height = self.info.height as usize;
        let ctb = 1usize << self.info.ctb_log2;
        for start in (0..height).step_by(ctb) {
            let end = (start + ctb).min(height);
            self.deblock(planes, 0, false, start..end, counts)?;
            if start != 0 {
                self.finish_row(planes, start - ctb..start, sao, counts)?;
            }
            if end == height {
                self.finish_row(planes, start..end, sao, counts)?;
            }
        }
        Ok(())
    }

    fn finish_row(
        &self,
        planes: &mut [&mut [u16]; 3],
        rows: Range<usize>,
        sao: &mut SaoRows,
        counts: &mut Counts,
    ) -> Result<()> {
        self.deblock(planes, 0, true, rows.clone(), counts)?;
        for (component, plane) in planes.iter_mut().enumerate() {
            if sao.used.get(component).is_none_or(|&kind| kind == 0) {
                continue;
            }
            let start = self.sao_source(component, plane, &rows, sao)?;
            let source = Some(sao.source.as_slice());
            self.sao(component, source, start, plane, 0, rows.clone(), counts)?;
        }
        Ok(())
    }

    /// Copies the deblocked lines that SAO reads for `rows` and keeps the last of them
    /// for the next row. Returns the component sample at which the copy starts.
    fn sao_source(
        &self,
        component: usize,
        plane: &[u16],
        rows: &Range<usize>,
        SaoRows { source, above, .. }: &mut SaoRows,
    ) -> Result<usize> {
        let missing = Error::Internal("sao_source");
        let above = above.get_mut(component).ok_or(missing)?;
        let scale = if component == 0 { 1 } else { 2 };
        let width = self.info.width as usize / scale;
        let start = rows.start / scale * width;
        let end = rows.end / scale * width;
        let kept = if start == 0 { 0 } else { width };
        let edges = |ctu: &Ctu| ctu.sao.get(component).is_some_and(|sao| sao.kind > 1);
        if self.row_ctus(rows.start)?.iter().any(edges) {
            let lines = plane
                .get(start..(end + width).min(plane.len()))
                .ok_or(missing)?;
            let (first, rest) = source.split_at_mut_checked(kept).ok_or(missing)?;
            first.copy_from_slice(above.get(..kept).ok_or(missing)?);
            rest.get_mut(..lines.len())
                .ok_or(missing)?
                .copy_from_slice(lines);
        }
        if end < plane.len() && !above.is_empty() {
            above.copy_from_slice(plane.get(end - width..end).ok_or(missing)?);
        }
        Ok(start - kept)
    }

    fn row_ctus(&self, y: usize) -> Result<&'a [Ctu]> {
        let columns = (self.info.width as usize).div_ceil(1 << self.info.ctb_log2);
        let first = (y >> self.info.ctb_log2) * columns;
        self.ctus
            .get(first..first + columns)
            .ok_or(Error::InvalidData("filter_ctu_address"))
    }

    /// Visits the widest rectangles of one block whose samples have both edge neighbours.
    /// Neighbour availability is constant over the block's corners, sides and interior.
    fn available(
        &self,
        [cx, cy, ex, ey]: [usize; 4],
        [width, height]: [usize; 2],
        scale: usize,
        [dx, dy]: [isize; 2],
        mut visit: impl FnMut([usize; 4]) -> Result<()>,
    ) -> Result<()> {
        for [y0, y1] in [[cy, cy + 1], [cy + 1, ey - 1], [ey - 1, ey]] {
            if y0 >= y1 {
                continue;
            }
            let mut run = cx..cx;
            for [x0, x1] in [[cx, cx + 1], [cx + 1, ex - 1], [ex - 1, ex]] {
                if x0 >= x1 {
                    continue;
                }
                let mut available = true;
                for sign in [-1, 1] {
                    let neighbour = x0
                        .checked_add_signed(sign * dx)
                        .zip(y0.checked_add_signed(sign * dy))
                        .filter(|&(x, y)| x < width && y < height);
                    available = match neighbour {
                        Some((x, y)) => {
                            self.across([x0 * scale, y0 * scale], [x * scale, y * scale])?
                        }
                        None => false,
                    };
                    if !available {
                        break;
                    }
                }
                if available && run.end == x0 {
                    run.end = x1;
                    continue;
                }
                if !run.is_empty() {
                    visit([run.start, y0, run.end, y1])?;
                }
                run = if available { x0..x1 } else { x1..x1 };
            }
            if !run.is_empty() {
                visit([run.start, y0, run.end, y1])?;
            }
        }
        Ok(())
    }

    /// Visits the parts of one rectangle outside lossless and PCM-protected cells.
    fn unprotected(
        &self,
        [x0, y0, x1, y1]: [usize; 4],
        scale: usize,
        mut visit: impl FnMut([usize; 4]) -> Result<()>,
    ) -> Result<()> {
        let side = 4 / scale;
        let cells = |y: usize| {
            self.cell_row(y * scale)?
                .get(x0 / side..x1.div_ceil(side))
                .ok_or(Error::InvalidData("intra_cell_address"))
        };
        let mut protected = false;
        for y in (y0 / side * side..y1).step_by(side) {
            protected |= cells(y)?
                .iter()
                .fold(false, |any, cell| any | cell.protected());
        }
        if !protected {
            return visit([x0, y0, x1, y1]);
        }
        for y in (y0 / side * side..y1).step_by(side) {
            let mut start = None;
            for (index, cell) in cells(y)?.iter().enumerate() {
                let x = ((x0 / side + index) * side).max(x0);
                match (start, cell.protected()) {
                    (None, false) => start = Some(x),
                    (Some(first), true) => {
                        visit([first, y.max(y0), x, (y + side).min(y1)])?;
                        start = None;
                    }
                    _ => {}
                }
            }
            if let Some(first) = start {
                visit([first, y.max(y0), x1, (y + side).min(y1)])?;
            }
        }
        Ok(())
    }
}

fn count_changed(
    counts: &mut Counts,
    component: usize,
    strength: usize,
    changed: u64,
) -> Result<()> {
    *counts
        .deblock_changed_samples
        .get_mut(component)
        .ok_or(Error::InvalidData("filter_component"))? += changed;
    *counts
        .boundary_changed_samples
        .get_mut(strength)
        .and_then(|row| row.get_mut(component))
        .ok_or(Error::InvalidData("filter_component"))? += changed;
    Ok(())
}

impl Frame {
    pub(crate) fn finalize(&mut self, fixed: usize, limit: usize) -> Result<usize> {
        self.finalize_threads(fixed, limit, None, 1)
    }

    pub(crate) fn finalize_reclaiming(
        &mut self,
        fixed: usize,
        limit: usize,
        reclaim: Option<&mut dyn ReclaimMemory>,
    ) -> Result<usize> {
        self.finalize_threads(fixed, limit, reclaim, 1)
    }

    fn filter_view(&self, cell_origin: usize) -> Filter<'_> {
        Filter {
            info: self.info,
            depth: self.depth,
            cells: &self.cells,
            ctus: &self.filter_ctus,
            references: self.reference.as_ref().map(|state| &state.references),
            deadline: self.deadline,
            cell_origin,
        }
    }

    fn filter_parts(&mut self, cell_origin: usize) -> (Filter<'_>, &mut [Vec<u16>; 3]) {
        let Self {
            info,
            depth,
            cells,
            filter_ctus,
            reference,
            deadline,
            planes,
            ..
        } = self;
        (
            Filter {
                info: *info,
                depth: *depth,
                cells,
                ctus: filter_ctus,
                references: reference.as_ref().map(|state| &state.references),
                deadline: *deadline,
                cell_origin,
            },
            planes,
        )
    }

    fn add_counts(&mut self, counts: Counts) {
        add(&mut self.stats.deblock_edges, counts.deblock_edges);
        add(
            &mut self.stats.deblock_changed_samples,
            counts.deblock_changed_samples,
        );
        add(&mut self.stats.sao_blocks, counts.sao_blocks);
        add(
            &mut self.stats.sao_changed_samples,
            counts.sao_changed_samples,
        );
        add(
            &mut self.inter_stats.boundary_strengths,
            counts.boundary_strengths,
        );
        for (target, source) in self
            .inter_stats
            .boundary_changed_samples
            .iter_mut()
            .zip(counts.boundary_changed_samples)
        {
            add(target, source);
        }
    }

    fn filter_bands(&self, fixed: usize, limit: usize, threads: usize) -> usize {
        let ctb = 1usize << self.info.ctb_log2;
        let count = threads
            .min(MAX_BANDS)
            .min((self.info.height as usize).div_ceil(ctb));
        if count < 2 || cfg!(target_family = "wasm") {
            return 1;
        }
        let copy = (0..3)
            .filter(|&component| {
                self.filter_ctus
                    .iter()
                    .any(|ctu| ctu.sao.get(component).is_some_and(|s| s.kind > 1))
            })
            .filter_map(|component| self.planes.get(component).map(Vec::len))
            .max()
            .unwrap_or(0);
        let fits = (|| {
            let mut memory = Memory::new(fixed, limit)?;
            memory.charge(self.heap_bytes()?)?;
            memory.charge((count - 1) * STACK_BYTES)?;
            memory.charge(copy * core::mem::size_of::<u16>())
        })()
        .is_ok();
        if fits { count } else { 1 }
    }

    pub(crate) fn finalize_threads(
        &mut self,
        fixed: usize,
        limit: usize,
        mut reclaim: Option<&mut dyn ReclaimMemory>,
        threads: usize,
    ) -> Result<usize> {
        if !self.complete() || self.filter_ctus.iter().any(|c| !c.seen) {
            return Err(Error::InvalidData("selected_picture_incomplete"));
        }
        if self.filtered {
            return Ok(0);
        }
        let bands = self.filter_bands(fixed, limit, threads);
        if bands == 1 {
            let peak = self.filter_rows(fixed, limit, reclaim)?;
            self.filtered = true;
            return Ok(peak);
        }
        let fixed = fixed
            .checked_add((bands - 1) * STACK_BYTES)
            .ok_or(Error::Limit("reconstruction_memory"))?;
        let ctb = 1usize << self.info.ctb_log2;
        let height = self.info.height as usize;
        let ctu_rows = height.div_ceil(ctb);
        let start = |index: usize| index * ctu_rows / bands * ctb;
        let end = |index: usize| {
            if index + 1 < bands {
                start(index + 1)
            } else {
                height
            }
        };
        let mut vertical: [Span; MAX_BANDS] = core::array::from_fn(|_| (0..0, 0..0));
        let mut horizontal: [Span; MAX_BANDS] = core::array::from_fn(|_| (0..0, 0..0));
        for (index, (vertical, horizontal)) in vertical
            .iter_mut()
            .zip(&mut horizontal)
            .enumerate()
            .take(bands)
        {
            let shifted = |index: usize| if index == 0 { 0 } else { start(index) + 4 };
            *vertical = (start(index)..end(index), start(index)..end(index));
            *horizontal = (
                shifted(index)..if index + 1 < bands {
                    shifted(index + 1)
                } else {
                    height
                },
                start(index)..end(index),
            );
        }
        let width = self.info.width as usize;
        for (spans, horizontal) in [(&vertical, false), (&horizontal, true)] {
            let spans = spans.get(..bands).ok_or(Error::Internal("filter_band"))?;
            let (counts, result) = {
                let (filter, planes) = self.filter_parts(0);
                in_bands(split_bands(planes, width, spans)?, |mut band, counts| {
                    filter.deblock(
                        &mut band.planes,
                        band.origin,
                        horizontal,
                        band.edges.clone(),
                        counts,
                    )
                })
            };
            self.add_counts(counts);
            result?;
        }
        let mut peak = 0;
        for component in 0..3 {
            if !self
                .filter_ctus
                .iter()
                .any(|ctu| ctu.sao.get(component).is_some_and(|s| s.kind != 0))
            {
                continue;
            }
            let source = if self
                .filter_ctus
                .iter()
                .any(|ctu| ctu.sao.get(component).is_some_and(|s| s.kind > 1))
            {
                let mut memory = Memory::with_reclaim(
                    fixed,
                    limit,
                    match &mut reclaim {
                        Some(reclaim) => Some(&mut **reclaim),
                        None => None,
                    },
                )?;
                memory.charge(self.heap_bytes()?)?;
                let plane = self
                    .planes
                    .get(component)
                    .ok_or(Error::InvalidData("filter_component"))?;
                let mut source = memory.allocate(plane.len(), 0u16)?;
                source.copy_from_slice(plane);
                peak = peak.max(memory.peak());
                Some(source)
            } else {
                None
            };
            let mut output = core::mem::take(
                self.planes
                    .get_mut(component)
                    .ok_or(Error::InvalidData("sao_component"))?,
            );
            let (counts, result) = {
                let scale = if component == 0 { 1 } else { 2 };
                let width = width / scale;
                let filter = self.filter_view(0);
                let spans = vertical
                    .get(..bands)
                    .ok_or(Error::Internal("filter_band"))?;
                let parts = split_rows(&mut output, width, scale, spans)?;
                let mut items: [Option<(Span, &mut [u16])>; MAX_BANDS] = Default::default();
                for ((item, part), span) in items.iter_mut().zip(parts).zip(spans) {
                    *item = part.map(|part| (span.clone(), part));
                }
                let source = source.as_deref();
                in_bands(items, |((samples, band), output), counts| {
                    filter.sao(component, source, 0, output, samples.start, band, counts)
                })
            };
            *self
                .planes
                .get_mut(component)
                .ok_or(Error::InvalidData("sao_component"))? = output;
            self.add_counts(counts);
            result?;
        }
        peak = peak.max(fixed.saturating_add(self.heap_bytes()?));
        self.filtered = true;
        Ok(peak)
    }

    fn filter_rows(
        &mut self,
        fixed: usize,
        limit: usize,
        reclaim: Option<&mut dyn ReclaimMemory>,
    ) -> Result<usize> {
        let width = self.info.width as usize;
        let height = self.info.height as usize;
        let ctb = 1usize << self.info.ctb_log2;
        let mut sao = SaoRows::default();
        for ctu in &self.filter_ctus {
            for (sao, used) in ctu.sao.iter().zip(&mut sao.used) {
                *used = (*used).max(sao.kind);
            }
        }
        let mut peak = 0;
        if sao.used.iter().any(|&kind| kind > 1) {
            let mut memory = Memory::with_reclaim(fixed, limit, reclaim)?;
            memory.charge(self.heap_bytes()?)?;
            let scale = if sao.used[0] > 1 { 1 } else { 2 };
            let lines = (ctb / scale + 2).min(height / scale);
            sao.source = memory.allocate(lines * (width / scale), 0)?;
            for (component, line) in sao.above.iter_mut().enumerate() {
                if height > ctb && sao.used.get(component).is_some_and(|&kind| kind > 1) {
                    *line = memory.allocate(width / if component == 0 { 1 } else { 2 }, 0)?;
                }
            }
            peak = memory.peak();
        }
        let mut counts = Counts::default();
        let result = {
            let (filter, planes) = self.filter_parts(0);
            let mut planes = planes.each_mut().map(Vec::as_mut_slice);
            filter.filter_rows(&mut planes, &mut sao, &mut counts)
        };
        self.add_counts(counts);
        result?;
        Ok(peak)
    }

    #[cfg(test)]
    fn filter_ctu(&self, x: usize, y: usize) -> Result<Ctu> {
        self.filter_view(0).filter_ctu(x, y).copied()
    }

    #[cfg(test)]
    fn across(&self, a: [usize; 2], b: [usize; 2]) -> Result<bool> {
        self.filter_view(0).across(a, b)
    }

    pub(super) fn deblock_rows(
        &mut self,
        horizontal: bool,
        rows: Range<usize>,
        storage: SampleRows<'_>,
    ) -> Result<()> {
        let mut counts = Counts::default();
        let result = {
            let (filter, planes) = self.filter_parts(storage.origin);
            let mut planes = planes.each_mut().map(Vec::as_mut_slice);
            filter.deblock(&mut planes, storage.origin, horizontal, rows, &mut counts)
        };
        self.add_counts(counts);
        result
    }

    #[cfg(test)]
    fn sao_component(&mut self, component: usize, source: Option<&[u16]>) -> Result<()> {
        let mut output = core::mem::take(
            self.planes
                .get_mut(component)
                .ok_or(Error::InvalidData("sao_component"))?,
        );
        let height = self.info.height as usize;
        let result = self.sao_rows(component, source, &mut output, 0..height, rows(0));
        *self
            .planes
            .get_mut(component)
            .ok_or(Error::InvalidData("sao_component"))? = output;
        result
    }

    pub(super) fn sao_rows(
        &mut self,
        component: usize,
        source: Option<&[u16]>,
        output: &mut [u16],
        rows: Range<usize>,
        storage: SampleRows<'_>,
    ) -> Result<()> {
        let mut counts = Counts::default();
        let width = self.info.width as usize / if component == 0 { 1 } else { 2 };
        let result = self.filter_view(storage.origin).sao(
            component,
            source,
            storage.offset(component, width)?,
            output,
            storage.origin,
            rows,
            &mut counts,
        );
        self.add_counts(counts);
        result
    }
}

#[cfg(test)]
#[path = "filter_two_pass.rs"]
mod two_pass;

#[cfg(test)]
mod tests {
    use super::super::{ReferenceState, RetainedPicture, Scratch, syntax};
    use super::*;
    use crate::{
        InterStats, IntraStats, PictureInfo, cabac::Initialization, dpb::ReferenceIdentity,
    };
    use coreav_kernels_hevc::MotionVector;

    fn reference(catalog: u8, index: u8, x: i16, y: i16) -> MotionReference {
        MotionReference {
            reference: catalog,
            index,
            vector: MotionVector { x, y },
        }
    }

    fn cell(motion: Option<Motion>) -> Cell {
        Cell::from(super::super::cell::Fields {
            mode: None,
            motion,
            skipped: false,
            luma_residual: false,
            depth: 1,
            reconstructed: 7,
            qp: 30,
            slice: 1,
            edges: 0,
            transform_edges: 0,
            protected: false,
        })
    }

    fn references() -> References {
        let mut result = References::default();
        for (slot, (index, poc, long_term)) in
            result
                .entries
                .iter_mut()
                .zip([(11, 0, false), (12, 1, false), (11, 0, true)])
        {
            *slot = Some(ReferenceIdentity {
                index,
                poc,
                long_term,
            });
        }
        result.before = 3;
        result
    }

    fn sao_frame(bits: u32) -> Result<Frame> {
        let info = PictureInfo {
            width: 40,
            height: 40,
            visible_width: 40,
            visible_height: 40,
            bit_depth: bits,
            profile_idc: if bits == 8 { 1 } else { 2 },
            ctb_log2: 4,
            tiles: true,
            wpp: false,
            conformance_window: [0; 4],
            vui: crate::Vui::default(),
        };
        let retained = RetainedPicture::for_test(0, info, None);
        Ok(Frame {
            test_hook: None,
            workers: 1,
            deadline: None,
            index: 0,
            info,
            depth: kernels::BitDepth::new(bits as u8)?,
            planes: retained
                .planes
                .map(super::super::ReferencePlane::into_samples),
            cells: retained.cells,
            filter_ctus: vec![
                Ctu {
                    seen: true,
                    deblock_disabled: true,
                    ..Ctu::default()
                };
                9
            ],
            filtered: false,
            next_ctu: 9,
            segment_closed: true,
            contexts: syntax::Contexts::new(30, Initialization::I),
            wpp: None,
            qp: syntax::Qp::new(30),
            stats: IntraStats::default(),
            inter_stats: InterStats::default(),
            reference: None,
            hash_seen: false,
            scratch: Scratch {
                coefficients: Vec::new(),
                residual: Vec::new(),
                output: Vec::new(),
                scaling: crate::scaling::Factors::new(Vec::new()),
                predictors: [Vec::new(), Vec::new()],
                inter_output: Vec::new(),
            },
        })
    }

    fn band_fixture(ctb: usize, height: usize, bits: u32, kind: u8, class: u8) -> Result<Frame> {
        let mut frame = sao_frame(bits)?;
        let width = 2 * ctb + 8;
        frame.info.width = width as u32;
        frame.info.height = height as u32;
        frame.info.visible_width = width as u32;
        frame.info.visible_height = height as u32;
        frame.info.ctb_log2 = ctb.trailing_zeros();
        frame.info.tiles = false;
        let retained = super::super::raster::tests::TestSink::new(frame.info).picture;
        frame.planes = retained
            .planes
            .map(super::super::ReferencePlane::into_samples);
        frame.cells = retained.cells;
        let count = width.div_ceil(ctb) * height.div_ceil(ctb);
        frame.next_ctu = count as u32;
        frame.filter_ctus.resize(count, Ctu::default());
        let scale = 1 << (bits - 8);
        for (component, plane) in frame.planes.iter_mut().enumerate() {
            let width = width / if component == 0 { 1 } else { 2 };
            for (index, sample) in plane.iter_mut().enumerate() {
                let (x, y) = (index % width, index / width);
                *sample = (80
                    + ((x / 8 + y / 8) % 2) as u16 * 6
                    + if class == 0 { 0 } else { ((x + y) % 5) as u16 })
                    * scale;
            }
        }
        for (index, cell) in frame.cells.iter_mut().enumerate() {
            cell.set_edges(3);
            cell.set_qp(30);
            cell.set_protected(index % 19 == 0);
        }
        for (index, ctu) in frame.filter_ctus.iter_mut().enumerate() {
            ctu.seen = true;
            ctu.order = index as u32;
            ctu.deblock_disabled = index % 7 == 0;
            ctu.slice = (index / 3) as u32;
            ctu.across_slices = index % 3 != 0;
            ctu.sao = [Sao {
                kind,
                class,
                band: 10,
                offsets: [2, 1, -1, -2],
            }; 3];
        }
        Ok(frame)
    }

    #[test]
    fn private_filter_bands_match_whole_picture_samples_and_counts() -> Result<()> {
        for ctb in [16usize, 32, 64] {
            for height in [8, ctb, ctb + 8, 3 * ctb + 8] {
                for bits in [8, 10] {
                    for kind in [1, 2] {
                        for class in 0..4 {
                            let prepare = || band_fixture(ctb, height, bits, kind, class);
                            let mut expected = prepare()?;
                            if ctb == 16 && height == 8 && bits == 8 && kind == 1 && class == 0 {
                                let mut strong = prepare()?;
                                let before = strong.planes[0][4 * 40 + 21];
                                strong.deblock_rows(
                                    false,
                                    0..8,
                                    super::super::rows::SampleRows::full(),
                                )?;
                                assert_ne!(strong.planes[0][4 * 40 + 21], before);
                            }
                            expected.finalize(0, usize::MAX)?;
                            let actual = super::super::raster::tests::filter_fixture(prepare()?)?;
                            assert_eq!(
                                actual.planes, expected.planes,
                                "ctb={ctb} height={height} bits={bits} kind={kind} class={class}"
                            );
                            assert_eq!(actual.stats, expected.stats);
                            assert_eq!(actual.inter_stats, expected.inter_stats);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn parallel_filter_bands_match_whole_picture_samples_counts_and_memory_fallback() -> Result<()>
    {
        for ctb in [16usize, 32, 64] {
            for height in [ctb, ctb + 8, 3 * ctb + 8, 5 * ctb] {
                for bits in [8, 10] {
                    for (kind, class) in [(1, 0), (2, 0), (2, 1), (2, 2), (2, 3)] {
                        let label = format!(
                            "ctb={ctb} height={height} bits={bits} kind={kind} class={class}"
                        );
                        let mut expected = band_fixture(ctb, height, bits, kind, class)?;
                        expected.finalize(0, usize::MAX)?;
                        assert_ne!(expected.stats.deblock_changed_samples, [0; 3], "{label}");
                        assert_ne!(expected.stats.sao_changed_samples, [0; 3], "{label}");
                        for threads in [2, 3, 4, 8, 16] {
                            let mut actual = band_fixture(ctb, height, bits, kind, class)?;
                            let bands = actual.filter_bands(0, usize::MAX, threads);
                            assert_eq!(bands, threads.min(height.div_ceil(ctb)), "{label}");
                            let peak = actual.finalize_threads(0, usize::MAX, None, threads)?;
                            assert_eq!(actual.planes, expected.planes, "{label} threads={threads}");
                            assert_eq!(actual.stats, expected.stats, "{label} threads={threads}");
                            assert_eq!(actual.inter_stats, expected.inter_stats, "{label}");
                            if bands > 1 {
                                assert!(peak >= (bands - 1) * STACK_BYTES + actual.heap_bytes()?);
                            }
                        }
                        let fixture = band_fixture(ctb, height, bits, kind, class)?;
                        let copy = if kind > 1 {
                            fixture.planes[0].len() * 2
                        } else {
                            0
                        };
                        let needed = fixture.heap_bytes()? + STACK_BYTES + copy;
                        assert_eq!(
                            fixture.filter_bands(0, needed, 2),
                            height.div_ceil(ctb).min(2)
                        );
                        assert_eq!(fixture.filter_bands(0, needed - 1, 2), 1);
                        let mut fallback = fixture;
                        fallback.finalize_threads(0, needed - 1, None, 2)?;
                        assert_eq!(fallback.planes, expected.planes, "{label}");
                        assert_eq!(fallback.stats, expected.stats, "{label}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sao_rectangles_match_sample_decisions_at_every_block_corner() -> Result<()> {
        for bits in [8, 10] {
            for pattern in 0..32 {
                for direction in 0..4 {
                    let mut frame = sao_frame(bits)?;
                    for (i, cell) in frame.cells.iter_mut().enumerate() {
                        cell.set_protected((i + pattern) % 7 == 0);
                    }
                    for (i, ctu) in frame.filter_ctus.iter_mut().enumerate() {
                        ctu.order = (8 - i) as u32;
                        ctu.tile = (i % 2) as u32;
                        ctu.slice = (i % 3) as u32;
                        ctu.across_tiles = pattern & 1 != 0;
                        ctu.across_slices = (pattern >> (i % 4)) & 2 != 0;
                        ctu.sao = [Sao {
                            kind: match (i + pattern) % 3 {
                                0 => 0,
                                1 => 1,
                                _ => 2,
                            },
                            offsets: [3, 1, -2, -3],
                            class: direction,
                            band: ((i + pattern) % 32) as u8,
                        }; 3];
                    }
                    for component in 0..3 {
                        let scale = if component == 0 { 1 } else { 2 };
                        let width = 40 / scale;
                        let height = 40 / scale;
                        let plane = frame
                            .planes
                            .get_mut(component)
                            .ok_or(Error::InvalidData("fixture_plane"))?;
                        for (i, value) in plane.iter_mut().enumerate() {
                            *value = ((i * 71 + i / width * 19 + pattern * 23) & ((1 << bits) - 1))
                                as u16;
                        }
                        let source = plane.clone();
                        let mut expected = source.clone();
                        for y in 0..height {
                            for x in 0..width {
                                let sao = frame
                                    .filter_ctu(x * scale, y * scale)?
                                    .sao
                                    .get(component)
                                    .copied()
                                    .ok_or(Error::InvalidData("fixture_sao"))?;
                                if sao.kind == 0 || frame.cell(x * scale, y * scale)?.protected() {
                                    continue;
                                }
                                let class = if sao.kind == 1 {
                                    kernels::SaoClass::Band(sao.band)
                                } else {
                                    let [dx, dy] = match sao.class {
                                        0 => [1, 0],
                                        1 => [0, 1],
                                        2 => [1, 1],
                                        _ => [-1, 1],
                                    };
                                    let mut neighbours = [0; 2];
                                    let mut available = true;
                                    for (value, sign) in neighbours.iter_mut().zip([-1, 1]) {
                                        let (Some(nx), Some(ny)) = (
                                            x.checked_add_signed(sign * dx),
                                            y.checked_add_signed(sign * dy),
                                        ) else {
                                            available = false;
                                            break;
                                        };
                                        if nx >= width
                                            || ny >= height
                                            || !frame.across(
                                                [x * scale, y * scale],
                                                [nx * scale, ny * scale],
                                            )?
                                        {
                                            available = false;
                                            break;
                                        }
                                        *value = *source
                                            .get(ny * width + nx)
                                            .ok_or(Error::InvalidData("fixture_sample"))?;
                                    }
                                    if !available {
                                        continue;
                                    }
                                    kernels::SaoClass::Edge(neighbours)
                                };
                                let sample = *source
                                    .get(y * width + x)
                                    .ok_or(Error::InvalidData("fixture_sample"))?;
                                *expected
                                    .get_mut(y * width + x)
                                    .ok_or(Error::InvalidData("fixture_sample"))? =
                                    kernels::sao_sample(frame.depth, sample, sao.offsets, class)?;
                            }
                        }
                        frame.sao_component(component, Some(&source))?;
                        assert_eq!(
                            frame.planes.get(component),
                            Some(&expected),
                            "{bits}/{pattern}/{direction}/{component}"
                        );
                        assert_eq!(
                            frame.stats.sao_changed_samples.get(component).copied(),
                            Some(
                                source.iter().zip(&expected).filter(|(a, b)| a != b).count() as u64
                            )
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn band_only_finalize_needs_no_extra_component_allocation() -> Result<()> {
        let mut frame = sao_frame(8)?;
        for plane in &mut frame.planes {
            plane.fill(0);
        }
        for cell in &mut frame.cells {
            cell.set_reconstructed(7);
        }
        for ctu in &mut frame.filter_ctus {
            ctu.sao = [Sao {
                kind: 1,
                offsets: [1; 4],
                ..Sao::default()
            }; 3];
        }
        let live = frame.heap_bytes()?;
        assert_eq!(frame.finalize(0, live)?, 0);
        assert!(frame.planes.iter().flatten().all(|&sample| sample == 1));
        Ok(())
    }

    #[test]
    fn strength_uses_picture_identity_vector_count_and_the_four_quarter_sample_threshold()
    -> Result<()> {
        let references = references();
        let p = cell(Some(Motion::L0(reference(0, 0, 0, 0))));
        for (motion, expected) in [
            (Motion::L1(reference(2, 5, 3, -3)), BoundaryStrength::Zero),
            (Motion::L0(reference(0, 0, 4, 0)), BoundaryStrength::One),
            (Motion::L0(reference(0, 0, 0, -4)), BoundaryStrength::One),
            (Motion::L0(reference(1, 0, 0, 0)), BoundaryStrength::One),
            (
                Motion::Bi([reference(0, 0, 0, 0); 2]),
                BoundaryStrength::One,
            ),
        ] {
            assert_eq!(
                strength(p, cell(Some(motion)), Some(&references), false)?,
                expected
            );
        }
        assert_eq!(
            strength(
                cell(Some(Motion::L0(reference(0, 0, i16::MIN, 0)))),
                cell(Some(Motion::L0(reference(0, 0, i16::MAX, 0)))),
                Some(&references),
                false
            )?,
            BoundaryStrength::One
        );
        assert_eq!(strength(p, cell(None), None, false)?, BoundaryStrength::Two);
        assert_eq!(strength(cell(None), p, None, false)?, BoundaryStrength::Two);
        assert_eq!(
            strength(p, p, None, false),
            Err(Error::InvalidData("filter_reference_catalog"))
        );
        Ok(())
    }

    #[test]
    fn bipred_strength_accepts_equivalent_permutations_including_a_shared_picture() -> Result<()> {
        let references = references();
        for (p, q, expected) in [
            (
                [reference(0, 0, 0, 0), reference(1, 0, 8, 0)],
                [reference(1, 4, 8, 0), reference(0, 2, 0, 0)],
                BoundaryStrength::Zero,
            ),
            (
                [reference(0, 0, 0, 0), reference(0, 0, 8, 0)],
                [reference(0, 1, 8, 0), reference(0, 3, 0, 0)],
                BoundaryStrength::Zero,
            ),
            (
                [reference(0, 0, 0, 0), reference(0, 0, 8, 0)],
                [reference(0, 0, 4, 0), reference(0, 0, 4, 0)],
                BoundaryStrength::One,
            ),
            (
                [reference(0, 0, 0, 0), reference(0, 0, 8, 0)],
                [reference(0, 0, 3, 0), reference(0, 0, 7, 0)],
                BoundaryStrength::Zero,
            ),
        ] {
            assert_eq!(
                strength(
                    cell(Some(Motion::Bi(p))),
                    cell(Some(Motion::Bi(q))),
                    Some(&references),
                    false
                )?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn only_transform_edges_get_residual_strength_and_no_root_cu_borders_are_inferred() -> Result<()>
    {
        let references = references();
        let p = cell(Some(Motion::L0(reference(0, 0, 0, 0))));
        let mut q = p;
        q.set_luma_residual(true);
        assert_eq!(
            strength(p, q, Some(&references), false)?,
            BoundaryStrength::Zero
        );
        assert_eq!(
            strength(p, q, Some(&references), true)?,
            BoundaryStrength::One
        );
        assert!(!transform_boundary(q, [8, 4], 5, false)?);
        assert!(transform_boundary(q, [16, 4], 5, false)?);
        assert!(transform_boundary(q, [4, 16], 5, true)?);
        q.set_transform_edges(1);
        assert!(transform_boundary(q, [8, 4], 5, false)?);
        assert!(!transform_boundary(q, [8, 4], 5, true)?);
        Ok(())
    }

    #[test]
    fn an_edge_beside_an_intra_block_is_strongest_even_with_residual() -> Result<()> {
        let references = references();
        let intra = cell(None);
        let mut inter = cell(Some(Motion::L0(reference(0, 0, 0, 0))));
        inter.set_luma_residual(true);
        for (p, q) in [(intra, inter), (inter, intra), (intra, intra)] {
            assert_eq!(
                strength(p, q, Some(&references), true)?,
                BoundaryStrength::Two
            );
        }
        Ok(())
    }

    #[test]
    fn actual_inter_strength_one_filters_luma_but_never_chroma_at_both_depths() -> Result<()> {
        for bits in [8, 10] {
            let info = PictureInfo {
                width: 32,
                height: 16,
                visible_width: 32,
                visible_height: 16,
                bit_depth: bits,
                profile_idc: if bits == 8 { 1 } else { 2 },
                ctb_log2: 5,
                tiles: false,
                wpp: false,
                conformance_window: [0; 4],
                vui: crate::Vui::default(),
            };
            let retained = RetainedPicture::for_test(0, info, None);
            let mut frame = Frame {
                test_hook: None,
                workers: 1,
                deadline: None,
                index: 0,
                info,
                depth: kernels::BitDepth::new(bits as u8)?,
                planes: retained
                    .planes
                    .map(super::super::ReferencePlane::into_samples),
                cells: retained.cells,
                filter_ctus: vec![Ctu {
                    seen: true,
                    slice: 1,
                    across_tiles: true,
                    across_slices: true,
                    ..Ctu::default()
                }],
                filtered: false,
                next_ctu: 1,
                segment_closed: true,
                contexts: syntax::Contexts::new(30, Initialization::P),
                wpp: None,
                qp: syntax::Qp::new(30),
                stats: IntraStats::default(),
                inter_stats: InterStats::default(),
                reference: Some(ReferenceState {
                    poc: 2,
                    references: references(),
                }),
                hash_seen: false,
                scratch: Scratch {
                    coefficients: Vec::new(),
                    residual: Vec::new(),
                    output: Vec::new(),
                    scaling: crate::scaling::Factors::new(Vec::new()),
                    predictors: [Vec::new(), Vec::new()],
                    inter_output: Vec::new(),
                },
            };
            let scale = 1u16 << (bits - 8);
            for (index, value) in frame.cells.iter_mut().enumerate() {
                let x = index % 8 * 4;
                let y = index / 8 * 4;
                *value = cell(Some(Motion::L0(reference(
                    0,
                    0,
                    if x < 16 { 0 } else { 4 },
                    0,
                ))));
                value.set_edges(u8::from(x % 16 == 0) | (u8::from(y == 0) << 1));
            }
            for (component, plane) in frame.planes.iter_mut().enumerate() {
                let width = if component == 0 { 32 } else { 16 };
                for (index, value) in plane.iter_mut().enumerate() {
                    *value = if index % width < width / 2 {
                        100 * scale
                    } else {
                        140 * scale
                    };
                }
            }
            frame.finalize(0, usize::MAX)?;
            assert_eq!(frame.stats.deblock_edges, [4, 0, 0]);
            assert_eq!(frame.inter_stats.boundary_strengths, [0, 4, 0]);
            let luma = frame
                .planes
                .first()
                .ok_or(Error::InvalidData("fixture_plane"))?;
            for row in luma.chunks_exact(32) {
                assert_eq!(row.get(15), Some(&(102 * scale)));
                assert_eq!(row.get(16), Some(&(138 * scale)));
            }
            for plane in frame.planes.iter().skip(1) {
                for row in plane.chunks_exact(16) {
                    assert!(row.iter().take(8).all(|v| *v == 100 * scale));
                    assert!(row.iter().skip(8).all(|v| *v == 140 * scale));
                }
            }
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "one edge scenario")]
    fn expected_edge(
        before: &[Vec<u16>; 3],
        depth: BitDepth,
        horizontal: bool,
        edge: usize,
        origin: usize,
        [width, height]: [usize; 2],
        protected: [bool; 2],
        admitted: bool,
    ) -> Result<([Vec<u16>; 3], [u64; 3])> {
        let mut planes = before.clone();
        let mut segments = [0; 3];
        if !admitted {
            return Ok((planes, segments));
        }
        for (component, plane) in planes.iter_mut().enumerate() {
            let scale = if component == 0 { 1 } else { 2 };
            if component != 0 && edge % 16 != 0 {
                continue;
            }
            let [w, h, e] = [width / scale, height / scale, edge / scale];
            let along = if horizontal { 0..w } else { origin / scale..h };
            let taps = if component == 0 { 8 } else { 4 };
            for start in along.step_by(4) {
                let address = |line: usize, tap: usize| {
                    let [x, y] = if horizontal {
                        [start + line, e + tap - taps / 2]
                    } else {
                        [e + tap - taps / 2, start + line]
                    };
                    (y - origin / scale) * w + x
                };
                if component == 0 {
                    let lines: [[u16; 8]; 4] = core::array::from_fn(|line| {
                        core::array::from_fn(|tap| plane[address(line, tap)])
                    });
                    let result = kernels::deblock_luma(depth, lines, 44, [0, 0], protected)?;
                    for (line, values) in result.iter().enumerate() {
                        for (tap, &value) in values.iter().enumerate() {
                            plane[address(line, tap)] = value;
                        }
                    }
                } else {
                    let lines: [[u16; 4]; 4] = core::array::from_fn(|line| {
                        core::array::from_fn(|tap| plane[address(line, tap)])
                    });
                    let result = kernels::deblock_chroma(depth, lines, 44, 0, protected)?;
                    for (line, values) in result.iter().enumerate() {
                        for (tap, &value) in values.iter().enumerate() {
                            plane[address(line, tap)] = value;
                        }
                    }
                }
                segments[component] += 1;
            }
        }
        Ok((planes, segments))
    }

    #[test]
    fn single_pass_deblocking_matches_kernel_lines_permissions_and_protection() -> Result<()> {
        let mut checked = 0;
        for bits in [8, 10] {
            for horizontal in [false, true] {
                for edge in [8, 16, 32] {
                    let boundaries: &[(bool, bool, bool)] = if edge == 8 {
                        &[(false, false, true)]
                    } else {
                        &[
                            (false, false, true),
                            (true, false, true),
                            (true, false, false),
                            (false, true, true),
                            (false, true, false),
                        ]
                    };
                    for &(tile, slice, across) in boundaries {
                        for protected in
                            [[false, false], [true, false], [false, true], [true, true]]
                        {
                            for origin in [0, 8] {
                                if horizontal && origin == edge {
                                    continue;
                                }
                                let mut frame = band_fixture(16, 40, bits, 0, 0)?;
                                frame.info.tiles = tile;
                                let w = frame.info.width as usize;
                                let h = frame.info.height as usize;
                                let columns = w.div_ceil(16);
                                for (index, ctu) in frame.filter_ctus.iter_mut().enumerate() {
                                    let coordinate = if horizontal {
                                        index / columns
                                    } else {
                                        index % columns
                                    } * 16;
                                    let side = u32::from(coordinate >= edge);
                                    *ctu = Ctu {
                                        seen: true,
                                        order: index as u32,
                                        tile: if tile { side } else { 0 },
                                        slice: if slice { side } else { 0 },
                                        across_tiles: across,
                                        across_slices: across,
                                        ..Ctu::default()
                                    };
                                }
                                for (index, cell) in frame.cells.iter_mut().enumerate() {
                                    let position = [index % (w / 4) * 4, index / (w / 4) * 4];
                                    let coordinate = position[usize::from(horizontal)];
                                    cell.set_edges(if coordinate == edge {
                                        1 << u8::from(horizontal)
                                    } else {
                                        0
                                    });
                                    cell.set_qp(44);
                                    cell.set_protected(protected[usize::from(coordinate >= edge)]);
                                }
                                for (component, plane) in frame.planes.iter_mut().enumerate() {
                                    let scale = if component == 0 { 1 } else { 2 };
                                    let pw = w / scale;
                                    for (index, value) in plane.iter_mut().enumerate() {
                                        let position = [index % pw, index / pw];
                                        let coordinate = position[usize::from(horizontal)] * scale;
                                        let along = position[usize::from(!horizontal)];
                                        *value = (80
                                            + component as u16 * 23
                                            + ((along / 2) % 5) as u16
                                            + u16::from(coordinate >= edge) * 6)
                                            << (bits - 8);
                                    }
                                }
                                let before: [Vec<u16>; 3] = core::array::from_fn(|component| {
                                    let scale = if component == 0 { 1 } else { 2 };
                                    frame.planes[component][origin / scale * (w / scale)..].to_vec()
                                });
                                let admitted = across || !tile && !slice;
                                let (expected, segments) = expected_edge(
                                    &before,
                                    frame.depth,
                                    horizontal,
                                    edge,
                                    origin,
                                    [w, h],
                                    protected,
                                    admitted,
                                )?;
                                let mut actual = before.clone();
                                let mut counts = Counts::default();
                                frame.filter_view(0).deblock(
                                    &mut actual.each_mut().map(Vec::as_mut_slice),
                                    origin,
                                    horizontal,
                                    origin..h,
                                    &mut counts,
                                )?;
                                let case = format!(
                                    "{bits} {horizontal} {edge} {tile} {slice} {across} {protected:?} {origin}"
                                );
                                assert_eq!(actual, expected, "{case}");
                                assert_eq!(counts.deblock_edges, segments, "{case}");
                                assert_eq!(
                                    counts.boundary_strengths,
                                    [0, 0, segments[0]],
                                    "{case}"
                                );
                                for component in 0..3 {
                                    let scale = if component == 0 { 1 } else { 2 };
                                    let pw = w / scale;
                                    let mut changes = [0u64; 2];
                                    for (index, (&after, &original)) in
                                        actual[component].iter().zip(&before[component]).enumerate()
                                    {
                                        if after == original {
                                            continue;
                                        }
                                        let coordinate = if horizontal {
                                            (index / pw) * scale + origin
                                        } else {
                                            index % pw * scale
                                        };
                                        let side = usize::from(coordinate >= edge);
                                        assert!(!protected[side], "{case}");
                                        changes[side] += 1;
                                    }
                                    let total = changes.iter().sum::<u64>();
                                    assert_eq!(
                                        counts.deblock_changed_samples[component], total,
                                        "{case}"
                                    );
                                    assert_eq!(
                                        counts.boundary_changed_samples[2][component], total,
                                        "{case}"
                                    );
                                    assert_eq!(
                                        changes.map(|count| count > 0),
                                        protected.map(|side| segments[component] > 0 && !side),
                                        "{case}"
                                    );
                                }
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 344);
        Ok(())
    }

    struct DiffRng(u64);
    impl DiffRng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    fn diff_frame(
        rng: &mut DiffRng,
        ctb: usize,
        width: usize,
        height: usize,
        bits: u32,
    ) -> Result<Frame> {
        let mut frame = sao_frame(bits)?;
        frame.info.width = width as u32;
        frame.info.height = height as u32;
        frame.info.visible_width = width as u32;
        frame.info.visible_height = height as u32;
        frame.info.ctb_log2 = ctb.trailing_zeros();
        frame.info.tiles = rng.chance(50);
        let retained = super::super::raster::tests::TestSink::new(frame.info).picture;
        frame.planes = retained
            .planes
            .map(super::super::ReferencePlane::into_samples);
        frame.cells = retained.cells;
        frame.reference = Some(ReferenceState {
            poc: 2,
            references: references(),
        });
        let ctu_columns = width.div_ceil(ctb);
        let ctu_rows = height.div_ceil(ctb);
        let count = ctu_columns * ctu_rows;
        frame.next_ctu = count as u32;
        frame.filter_ctus = vec![Ctu::default(); count];
        let column_split = 1 + rng.below(ctu_columns as u64) as usize;
        let row_split = 1 + rng.below(ctu_rows as u64) as usize;
        let mut slice = 0u32;
        let shared = rng.chance(30);
        let template = rng.below(13) as i32 - 6;
        for (index, ctu) in frame.filter_ctus.iter_mut().enumerate() {
            let [cx, cy] = [index % ctu_columns, index / ctu_columns];
            if rng.chance(25) {
                slice += 1;
            }
            let mut offset = || {
                if shared {
                    template
                } else {
                    rng.below(13) as i32 - 6
                }
            };
            *ctu = Ctu {
                seen: true,
                order: index as u32,
                tile: if frame.info.tiles {
                    u32::from(cx >= column_split) + 2 * u32::from(cy >= row_split)
                } else {
                    0
                },
                slice,
                across_tiles: false,
                across_slices: false,
                deblock_disabled: false,
                offsets: [offset(), offset()],
                chroma_offsets: [2 * offset(), 2 * offset()],
                ..Ctu::default()
            };
            ctu.across_tiles = rng.chance(50);
            ctu.across_slices = rng.chance(50);
            ctu.deblock_disabled = rng.chance(12);
        }
        let columns = width / 4;
        let qp_base = rng.below(52) as i8;
        for (index, value) in frame.cells.iter_mut().enumerate() {
            let x = index % columns * 4;
            let y = index / columns * 4;
            let ctu = frame.filter_ctus[(y / ctb) * ctu_columns + x / ctb];
            let reference_of = |rng: &mut DiffRng| {
                reference(
                    rng.below(2) as u8,
                    rng.below(3) as u8,
                    rng.below(9) as i16 - 4,
                    rng.below(9) as i16 - 4,
                )
            };
            let motion = match rng.below(5) {
                0 | 1 => None,
                2 => Some(Motion::L0(reference_of(rng))),
                3 => Some(Motion::L1(reference_of(rng))),
                _ => Some(Motion::Bi([reference_of(rng), reference_of(rng)])),
            };
            *value = cell(motion);
            value.set_slice(ctu.slice);
            value.set_luma_residual(rng.chance(40));
            let grid = rng.below(3);
            let vertical = x % 8 == 0 && (grid == 0 || x % ctb == 0 || rng.chance(40));
            let horizontal = y % 8 == 0 && (grid == 0 || y % ctb == 0 || rng.chance(40));
            let edges = u8::from(vertical) | (u8::from(horizontal) << 1);
            value.set_edges(edges);
            value.set_transform_edges(edges & rng.below(4) as u8);
            value.set_qp(if rng.chance(50) {
                qp_base
            } else {
                rng.below(52 + 12 * u64::from(bits == 10)) as i8 - 12 * i8::from(bits == 10)
            });
            value.set_protected(rng.chance(8));
        }
        let max = (1u64 << bits) - 1;
        for (component, plane) in frame.planes.iter_mut().enumerate() {
            let w = width / if component == 0 { 1 } else { 2 };
            let flat = rng.chance(30);
            let mut block = [0u64; 64];
            for value in block.iter_mut() {
                *value = rng.below(max + 1);
            }
            for (index, sample) in plane.iter_mut().enumerate() {
                let (x, y) = (index % w, index / w);
                let base = block[(x / 4 + y / 4 * 5) % 64];
                let noise = if flat {
                    rng.below(3)
                } else {
                    rng.below(1 + max / 8)
                };
                *sample = (base / 4 + max / 3 + noise).min(max) as u16;
                if rng.chance(2) {
                    *sample = rng.below(max + 1) as u16;
                }
            }
        }
        Ok(frame)
    }

    #[test]
    fn single_pass_matches_two_pass_deblocking_on_random_frames() -> Result<()> {
        let mut rng = DiffRng(0x2545_f491_4f6c_dd1d);
        let iterations: usize = std::env::var("DEBLOCK_DIFF_ITERATIONS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(400);
        let mut compared = 0u64;
        let mut errors = 0u64;
        let mut changed = [0u64; 3];
        for _ in 0..iterations {
            let ctb = [16, 32, 64][rng.below(3) as usize];
            let width = 8 * (2 + rng.below((3 * ctb / 8 + 2) as u64) as usize);
            let height = 8 * (2 + rng.below((3 * ctb / 8 + 2) as u64) as usize);
            let bits = if rng.chance(50) { 8 } else { 10 };
            let frame = diff_frame(&mut rng, ctb, width, height, bits)?;
            for horizontal in [false, true] {
                let start = if horizontal {
                    0
                } else {
                    8 * rng.below((height / 8) as u64) as usize
                };
                let end = start + 8 * rng.below(((height - start) / 8 + 1) as u64) as usize;
                for (origin, rows) in [(0, 0..height), (0, start..end), (start, start..end)] {
                    if horizontal && origin != 0 {
                        continue;
                    }
                    let base: [Vec<u16>; 3] = core::array::from_fn(|component| {
                        let scale = if component == 0 { 1 } else { 2 };
                        frame.planes[component][origin / scale * (width / scale)..].to_vec()
                    });
                    let mut old = base.clone();
                    let mut new = base.clone();
                    let mut old_counts = Counts::default();
                    let mut new_counts = Counts::default();
                    let view = frame.filter_view(0);
                    let mut old_result = Ok(());
                    for component in 0..2 {
                        if old_result.is_ok() {
                            old_result = view.deblock_two_pass(
                                &mut old.each_mut().map(Vec::as_mut_slice),
                                origin,
                                component,
                                horizontal,
                                rows.clone(),
                                &mut old_counts,
                            );
                        }
                    }
                    let new_result = view.deblock(
                        &mut new.each_mut().map(Vec::as_mut_slice),
                        origin,
                        horizontal,
                        rows.clone(),
                        &mut new_counts,
                    );
                    let case = format!(
                        "ctb {ctb} {width}x{height} bits {bits} horizontal {horizontal} origin {origin} rows {rows:?}"
                    );
                    assert_eq!(
                        old_result.is_ok(),
                        new_result.is_ok(),
                        "{case} {old_result:?} {new_result:?}"
                    );
                    if old_result.is_err() {
                        errors += 1;
                        if errors < 4 {
                            eprintln!("ERR {case} {old_result:?} {new_result:?}");
                        }
                        continue;
                    }
                    assert!(old == new, "{case}: planes differ");
                    assert_eq!(old_counts, new_counts, "{case}");
                    for (total, count) in changed.iter_mut().zip(new_counts.deblock_changed_samples)
                    {
                        *total += count;
                    }
                    compared += 1;
                }
            }
        }
        eprintln!(
            "deblock differential: {compared} comparisons, {errors} errors, changed samples {changed:?}"
        );
        assert!(changed.iter().all(|&count| count > 0));
        Ok(())
    }

    /// Applies SAO sample by sample from the deblocked planes and counts changed samples.
    fn literal_sao(frame: &mut Frame) -> Result<[u64; 3]> {
        let source = frame.planes.clone();
        let mut changed = [0; 3];
        for (component, source) in source.iter().enumerate() {
            let scale = if component == 0 { 1 } else { 2 };
            let width = frame.info.width as usize / scale;
            let height = frame.info.height as usize / scale;
            for y in 0..height {
                for x in 0..width {
                    let here = [x * scale, y * scale];
                    let sao = frame.filter_ctu(here[0], here[1])?.sao[component];
                    let cell = here[1] / 4 * (frame.info.width as usize / 4) + here[0] / 4;
                    if sao.kind == 0 || frame.cells[cell].protected() {
                        continue;
                    }
                    let class = if sao.kind == 1 {
                        kernels::SaoClass::Band(sao.band)
                    } else {
                        let [dx, dy] = [[1, 0], [0, 1], [1, 1], [-1, 1]][usize::from(sao.class)];
                        let mut neighbours = Vec::new();
                        for sign in [-1, 1] {
                            let (nx, ny) = (x as isize + sign * dx, y as isize + sign * dy);
                            if nx < 0 || ny < 0 || nx >= width as isize || ny >= height as isize {
                                continue;
                            }
                            let [nx, ny] = [nx as usize, ny as usize];
                            if frame.across(here, [nx * scale, ny * scale])? {
                                neighbours.push(source[ny * width + nx]);
                            }
                        }
                        let &[a, b] = neighbours.as_slice() else {
                            continue;
                        };
                        kernels::SaoClass::Edge([a, b])
                    };
                    let at = y * width + x;
                    let value = kernels::sao_sample(frame.depth, source[at], sao.offsets, class)?;
                    changed[component] += u64::from(value != source[at]);
                    frame.planes[component][at] = value;
                }
            }
        }
        Ok(changed)
    }

    #[test]
    fn row_and_band_filtering_match_whole_picture_phases_on_random_frames() -> Result<()> {
        let mut rng = DiffRng(0x5851_f42d_4c95_7f2d);
        let mut changed = [0; 3];
        for case in 0..150 {
            let ctb = [16, 32, 64][rng.below(3) as usize];
            let width = 8 * (2 + rng.below((3 * ctb / 8 + 2) as u64) as usize);
            let height = 8 * (2 + rng.below((3 * ctb / 8 + 2) as u64) as usize);
            let bits = if rng.chance(50) { 8 } else { 10 };
            let mut frame = diff_frame(&mut rng, ctb, width, height, bits)?;
            let edge_free = rng.below(4) as usize;
            for ctu in &mut frame.filter_ctus {
                for (component, sao) in ctu.sao.iter_mut().enumerate() {
                    let limit = (1 << (bits - 5)) - 1;
                    *sao = Sao {
                        kind: rng.below(if component == edge_free { 2 } else { 3 }) as u8,
                        offsets: core::array::from_fn(|_| {
                            rng.below(2 * limit + 1) as i16 - limit as i16
                        }),
                        class: rng.below(4) as u8,
                        band: rng.below(32) as u8,
                    };
                }
            }
            let copy = || {
                let mut copy = sao_frame(bits)?;
                copy.info = frame.info;
                copy.planes = frame.planes.clone();
                copy.cells = frame.cells.clone();
                copy.filter_ctus = frame.filter_ctus.clone();
                copy.next_ctu = frame.next_ctu;
                copy.reference = frame.reference;
                Ok::<_, Error>(copy)
            };
            let mut expected = copy()?;
            let mut counts = Counts::default();
            for horizontal in [false, true] {
                let (filter, planes) = expected.filter_parts(0);
                let mut planes = planes.each_mut().map(Vec::as_mut_slice);
                for component in 0..2 {
                    filter.deblock_two_pass(
                        &mut planes,
                        0,
                        component,
                        horizontal,
                        0..height,
                        &mut counts,
                    )?;
                }
            }
            let sao = literal_sao(&mut expected)?;
            for threads in [1, 2, 5] {
                let mut actual = copy()?;
                actual.finalize_threads(0, usize::MAX, None, threads)?;
                let label = format!("case {case} ctb {ctb} {width}x{height} threads {threads}");
                assert!(actual.planes == expected.planes, "{label}: planes differ");
                assert_eq!(actual.stats.sao_changed_samples, sao, "{label}");
                assert_eq!(actual.stats.deblock_edges, counts.deblock_edges, "{label}");
                assert_eq!(
                    actual.stats.deblock_changed_samples, counts.deblock_changed_samples,
                    "{label}"
                );
                assert_eq!(
                    actual.inter_stats.boundary_changed_samples, counts.boundary_changed_samples,
                    "{label}"
                );
            }
            for (total, count) in changed.iter_mut().zip(sao) {
                *total += count;
            }
        }
        assert!(changed.iter().all(|&count| count > 0));
        Ok(())
    }
}
