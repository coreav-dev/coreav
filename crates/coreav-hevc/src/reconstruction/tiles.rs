use super::{
    Cache, Cell, Frame, InterStats, Memory, allocation_bytes, caught,
    filter::Ctu,
    syntax::{Checkpoint, Contexts, Qp},
};
use crate::{
    DecodeSummary, Error, IntraStats, Result,
    cabac::Cabac,
    ctu::{Layout, Location},
    dpb::ReferenceProvider,
    parser::SliceInput,
};
use core::ops::Range;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

const STACK_BYTES: usize = 2 << 20;
const MAX_THREADS: usize = 16;

pub(crate) trait SliceSource: Sync {
    fn input(&self) -> SliceInput<'_>;
}

#[derive(Clone, Copy)]
struct State {
    next_ctu: u32,
    closed: bool,
    contexts: Contexts,
    wpp: Option<Checkpoint>,
    qp: Qp,
    stats: IntraStats,
    inter: InterStats,
}

struct Task {
    slices: Range<usize>,
    first: usize,
    end: usize,
    start: u32,
    bound: u64,
}

impl Task {
    fn substreams(&self, index: usize, count: usize) -> Range<usize> {
        let first = if index == self.slices.start {
            self.first
        } else {
            0
        };
        let end = if index + 1 == self.slices.end {
            self.end
        } else {
            count
        };
        first..end
    }
}

struct Outcome {
    state: Result<State>,
    consumed: u64,
    frame: usize,
}

struct Shared<'s, S> {
    slices: &'s [S],
    ranges: &'s [Vec<Range<usize>>],
    tasks: &'s [Task],
    outcomes: &'s [Mutex<Option<Outcome>>],
    next: AtomicUsize,
    spent: AtomicU64,
    allowance: u64,
    references: Option<&'s dyn ReferenceProvider>,
    initial: State,
    fixed: usize,
    limit: usize,
}

fn reserve<T>(values: &mut Vec<T>, count: usize, memory: &mut Memory) -> Result<()> {
    memory.charge(
        count
            .checked_mul(core::mem::size_of::<T>())
            .ok_or(Error::Limit("reconstruction_memory"))?,
    )?;
    values
        .try_reserve_exact(count)
        .map_err(|_| Error::Limit("picture_allocation"))?;
    memory.charge(
        (values.capacity() - count)
            .checked_mul(core::mem::size_of::<T>())
            .ok_or(Error::Limit("reconstruction_memory"))?,
    )
}

fn next_tile(layout: &Layout, location: Location) -> Result<Location> {
    let [x, y] = location.tile_origin;
    let [width, height] = location.tile_size;
    let offset = (location.y - y) * width + location.x - x;
    layout.at_tile_scan(location.tile_scan - offset + width * height)
}

fn units<S: SliceSource>(slices: &[S]) -> usize {
    slices
        .iter()
        .map(|slice| slice.input().entry_lengths.len().saturating_add(1))
        .fold(0, usize::saturating_add)
}

pub(crate) fn tile_tasks<S: SliceSource>(slices: &[S]) -> Result<usize> {
    slices
        .iter()
        .enumerate()
        .try_fold(0usize, |count, (index, slice)| {
            let input = slice.input();
            let location = input.layout.at_raster(input.header.address)?;
            let starts = index == 0
                || (!input.header.dependent && location.tile_origin == [location.x, location.y]);
            Ok(count
                .saturating_add(usize::from(starts))
                .saturating_add(input.entry_lengths.len()))
        })
}

fn plan<S: SliceSource>(slices: &[S], tasks: &mut Vec<Task>) -> Result<()> {
    for (index, slice) in slices.iter().enumerate() {
        let input = slice.input();
        let bound = Cabac::max_bins(input.rbsp.len())
            .saturating_add((input.entry_lengths.len() as u64).saturating_mul(128));
        let mut location = input.layout.at_raster(input.header.address)?;
        let starts_tile = location.tile_origin == [location.x, location.y];
        match tasks.last_mut() {
            Some(task) if input.header.dependent || !starts_tile => {
                task.slices.end = index + 1;
                task.end = 1;
                task.bound = task.bound.saturating_add(bound);
            }
            _ => tasks.push(Task {
                slices: index..index + 1,
                first: 0,
                end: 1,
                start: location.tile_scan,
                bound,
            }),
        }
        for substream in 1..=input.entry_lengths.len() {
            location = next_tile(input.layout, location)?;
            tasks.push(Task {
                slices: index..index + 1,
                first: substream,
                end: substream + 1,
                start: location.tile_scan,
                bound,
            });
        }
    }
    Ok(())
}

fn copy_rows<T: Copy>(
    source: &[T],
    destination: &mut [T],
    width: usize,
    rows: Range<usize>,
    columns: Range<usize>,
) -> Result<()> {
    for y in rows {
        let range = y * width + columns.start..y * width + columns.end;
        destination
            .get_mut(range.clone())
            .ok_or(Error::InvalidData("tile_storage"))?
            .copy_from_slice(
                source
                    .get(range)
                    .ok_or(Error::InvalidData("tile_storage"))?,
            );
    }
    Ok(())
}

impl Frame {
    fn tile_state(&self) -> State {
        State {
            next_ctu: self.next_ctu,
            closed: self.segment_closed,
            contexts: self.contexts,
            wpp: self.wpp,
            qp: self.qp,
            stats: self.stats,
            inter: self.inter_stats,
        }
    }

    fn restore(&mut self, state: State) {
        self.next_ctu = state.next_ctu;
        self.segment_closed = state.closed;
        self.contexts = state.contexts;
        self.wpp = state.wpp;
        self.qp = state.qp;
        self.stats = state.stats;
        self.inter_stats = state.inter;
    }

    fn import_ctus(
        &mut self,
        source: &Frame,
        ctus: Range<u32>,
        input: &SliceInput<'_>,
    ) -> Result<()> {
        let ctb = 1usize << self.info.ctb_log2;
        let width = self.info.width as usize;
        let height = self.info.height as usize;
        let columns = input.layout.width as usize;
        let mut address = ctus.start;
        while address < ctus.end {
            let first = input.layout.at_tile_scan(address)?;
            let mut last = first.x;
            while address + 1 < ctus.end
                && input
                    .layout
                    .at_tile_scan(address + 1)
                    .is_ok_and(|next| next.y == first.y && next.x == last + 1)
            {
                address += 1;
                last += 1;
            }
            address += 1;
            let x = first.x as usize * ctb..((last as usize + 1) * ctb).min(width);
            let y = first.y as usize * ctb..((first.y as usize + 1) * ctb).min(height);
            for (component, (destination, source)) in
                self.planes.iter_mut().zip(&source.planes).enumerate()
            {
                let scale = if component == 0 { 1 } else { 2 };
                copy_rows(
                    source,
                    destination,
                    width / scale,
                    y.start / scale..y.end / scale,
                    x.start / scale..x.end / scale,
                )?;
            }
            copy_rows(
                &source.cells,
                &mut self.cells,
                width / 4,
                y.start / 4..y.end / 4,
                x.start / 4..x.end / 4,
            )?;
            copy_rows(
                &source.filter_ctus,
                &mut self.filter_ctus,
                columns,
                first.y as usize..first.y as usize + 1,
                first.x as usize..last as usize + 1,
            )?;
        }
        Ok(())
    }

    fn reset_tile_worker(&mut self, source: &Frame) {
        self.reset_private(source);
        self.cells.fill(Cell::empty());
        self.filter_ctus.fill(Ctu::default());
    }

    fn reset_tiles(&mut self, initial: State) {
        self.cells.fill(Cell::empty());
        self.filter_ctus.fill(Ctu::default());
        self.restore(initial);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "same slice and resource boundary as serial reconstruction"
    )]
    pub(crate) fn decode_tiles<S: SliceSource>(
        &mut self,
        slices: &[S],
        references: Option<&dyn ReferenceProvider>,
        remaining: &mut u64,
        fixed: usize,
        limit: usize,
        threads: usize,
        mut cache: Option<&mut Cache>,
    ) -> Result<Option<usize>> {
        let Some(first) = slices.first() else {
            return Ok(None);
        };
        let first = first.input();
        if threads <= 1
            || cfg!(target_family = "wasm")
            || !first.pps.tiles
            || first.pps.wpp
            || !first.header.first
            || self.next_ctu != 0
            || self.segment_closed
            || self.hash_seen
            || self.filtered
        {
            return Ok(None);
        }
        let setup = (|| -> Result<_> {
            let mut memory = Memory::new(fixed, limit)?;
            memory.charge(self.heap_bytes()?)?;
            let mut tasks = Vec::new();
            reserve(&mut tasks, units(slices), &mut memory)?;
            plan(slices, &mut tasks)?;
            if tasks.len() < 2 || *remaining == 0 {
                return Err(Error::Limit("tile_tasks"));
            }
            let mut ranges = Vec::new();
            reserve(&mut ranges, slices.len(), &mut memory)?;
            for slice in slices {
                let input = slice.input();
                memory.charge(
                    (input.entry_lengths.len() + 1)
                        .checked_mul(core::mem::size_of::<Range<usize>>())
                        .ok_or(Error::Limit("reconstruction_memory"))?,
                )?;
                let substreams = self.substream_ranges(&input)?;
                memory.charge(
                    (substreams.capacity() - substreams.len())
                        .checked_mul(core::mem::size_of::<Range<usize>>())
                        .ok_or(Error::Limit("reconstruction_memory"))?,
                )?;
                ranges.push(substreams);
            }
            let scratch = slices
                .iter()
                .map(|slice| slice.input().scratch_bytes)
                .max()
                .unwrap_or(0);
            let frame_bytes = self.heap_bytes()?;
            let maximum = threads.min(MAX_THREADS).min(tasks.len());
            let count = (2..=maximum)
                .rev()
                .find(|count| {
                    (count - 1)
                        .checked_mul(frame_bytes + STACK_BYTES + core::mem::size_of::<Frame>())
                        .and_then(|bytes| bytes.checked_add(count * scratch))
                        .and_then(|bytes| bytes.checked_add(memory.used))
                        .is_some_and(|bytes| bytes <= limit)
                })
                .ok_or(Error::Limit("tile_tasks"))?;
            let mut outcomes = Vec::new();
            reserve(&mut outcomes, tasks.len(), &mut memory)?;
            outcomes.extend(tasks.iter().map(|_| Mutex::new(None)));
            memory.charge(count * scratch)?;
            let warm = match cache.as_deref_mut() {
                Some(cache) => cache.take(self, count)?,
                None => None,
            };
            let mut frames = Vec::new();
            if let Some(mut warm) = warm {
                memory.charge(allocation_bytes(&warm)?)?;
                for frame in &mut warm {
                    memory.charge(STACK_BYTES)?;
                    memory.charge(frame.heap_bytes()?)?;
                    frame.reset_tile_worker(self);
                }
                Memory::new(memory.used, limit)?.charge(first.scratch_bytes)?;
                frames = warm;
            } else {
                reserve(&mut frames, count - 1, &mut memory)?;
                for _ in 1..count {
                    memory.charge(STACK_BYTES)?;
                    let mut frame =
                        Self::allocate(&first, self.reference, memory.used, limit, None, None)?;
                    frame.deadline = self.deadline;
                    #[cfg(test)]
                    {
                        frame.test_hook = self.test_hook.clone();
                    }
                    memory.charge(frame.heap_bytes()?)?;
                    frames.push(frame);
                }
            }
            Ok((tasks, ranges, outcomes, frames, memory.used, scratch))
        })();
        let Ok((tasks, ranges, outcomes, mut frames, peak, scratch)) = setup else {
            return Ok(None);
        };
        let initial = self.tile_state();
        let shared = Shared {
            slices,
            ranges: &ranges,
            tasks: &tasks,
            outcomes: &outcomes,
            next: AtomicUsize::new(0),
            spent: AtomicU64::new(0),
            allowance: *remaining,
            references,
            initial,
            fixed: peak.saturating_sub(scratch),
            limit,
        };
        let started = std::thread::scope(|scope| {
            let mut started = 1;
            for (slot, frame) in frames.iter_mut().enumerate() {
                let shared = &shared;
                if std::thread::Builder::new()
                    .stack_size(STACK_BYTES)
                    .spawn_scoped(scope, move || work(frame, slot + 1, shared))
                    .is_ok()
                {
                    started += 1;
                }
            }
            work(self, 0, &shared);
            started
        });
        let merged = (|| {
            let mut previous: Option<State> = None;
            let mut consumed = 0u64;
            let mut summary = DecodeSummary::default();
            summary.add(initial.stats, initial.inter)?;
            for (task, outcome) in tasks.iter().zip(outcomes) {
                let outcome = outcome
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(Outcome {
                    state: Ok(state),
                    consumed: used,
                    frame,
                }) = outcome
                else {
                    return Ok(None);
                };
                if previous.is_some_and(|previous| {
                    previous.closed != (task.first == 0) || previous.next_ctu != task.start
                }) {
                    return Ok(None);
                }
                if let Some(source) = frame.checked_sub(1).and_then(|index| frames.get(index)) {
                    self.import_ctus(source, task.start..state.next_ctu, &first)?;
                }
                summary.add(state.stats, state.inter)?;
                consumed = consumed.saturating_add(used);
                previous = Some(state);
            }
            Ok(previous.map(|state| (state, summary, consumed)))
        })();
        if let Some(cache) = cache {
            cache.store(frames);
        }
        let Ok::<_, Error>(Some((last, summary, consumed))) = merged else {
            self.reset_tiles(initial);
            return Ok(None);
        };
        if consumed > *remaining {
            self.reset_tiles(initial);
            return Ok(None);
        }
        self.restore(State {
            stats: summary.reconstruction,
            inter: summary.inter,
            ..last
        });
        *remaining -= consumed;
        self.workers = started;
        Ok(Some(peak))
    }
}

fn work<S: SliceSource>(frame: &mut Frame, slot: usize, shared: &Shared<'_, S>) {
    loop {
        let index = shared.next.fetch_add(1, Ordering::Relaxed);
        let (Some(task), Some(outcome)) = (shared.tasks.get(index), shared.outcomes.get(index))
        else {
            return;
        };
        #[cfg(test)]
        if let Some(hook) = &frame.test_hook {
            hook.tile_task();
        }
        frame.restore(State {
            next_ctu: task.start,
            closed: index != 0 && task.first == 0,
            stats: IntraStats::default(),
            inter: InterStats::default(),
            ..shared.initial
        });
        let spent = shared.spent.load(Ordering::Acquire);
        let bound = task.bound.min(shared.allowance.saturating_sub(spent));
        let mut budget = bound;
        let state = caught(|| {
            if bound == 0 {
                return Err(Error::Limit("tile_bins"));
            }
            let fixed = shared.fixed.saturating_sub(frame.heap_bytes()?);
            for index in task.slices.clone() {
                let input = shared
                    .slices
                    .get(index)
                    .ok_or(Error::Internal("tile_task"))?
                    .input();
                let ranges = shared
                    .ranges
                    .get(index)
                    .ok_or(Error::Internal("tile_task"))?;
                frame.decode_substreams(
                    input,
                    shared.references,
                    &mut budget,
                    fixed,
                    shared.limit,
                    ranges,
                    task.substreams(index, ranges.len()),
                )?;
            }
            Ok(frame.tile_state())
        });
        shared.spent.fetch_add(bound - budget, Ordering::AcqRel);
        *outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Outcome {
            state,
            consumed: bound - budget,
            frame: slot,
        });
    }
}
