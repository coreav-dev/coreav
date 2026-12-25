use super::{
    Cell, Frame, InterStats, Memory, PlaneViews, Planes, ReferencePlanes, ReferenceState,
    RetainedPicture, Storage, Stored, allocation_bytes,
    rows::SampleRows,
    storage::{Buffers, sample_size, with_buffers, with_samples},
};
use crate::{Error, PictureInfo, Result, intra::IntraStats, parser::SliceInput};
use core::ops::Range;
use coreav_kernels_hevc::Sample;

pub(crate) trait Sink {
    fn motion(&mut self, band: MotionBand<'_>) -> Result<()>;
    fn samples(&mut self, band: SampleBand<'_>) -> Result<()>;
}

pub(crate) struct MotionBand<'a> {
    pub(super) rows: Range<usize>,
    pub(super) cells: &'a [Cell],
}

pub(crate) struct SampleBand<'a> {
    pub(super) origin: usize,
    pub(super) rows: Range<usize>,
    pub(super) planes: &'a Planes,
}

pub(crate) struct Producer {
    frame: Frame,
    window: Window,
    failed: bool,
}

struct Window {
    origin: usize,
    reconstructed: usize,
    filtered: usize,
    lines: Storage<Lines>,
}

/// The lines kept between tree block rows.
pub(super) struct Lines;

impl Buffers for Lines {
    type Of<S: Sample> = LinesOf<S>;
}

pub(super) struct LinesOf<S> {
    /// The last reconstructed line, which intra prediction of the next row reads.
    pub(super) intra: [Vec<S>; 3],
    /// The last deblocked line before sample adaptive offset.
    pre_sao: [Vec<S>; 3],
    /// Deblocked samples of the component that is being filtered.
    source: Vec<S>,
}

pub(crate) struct Completion {
    pub(super) index: u64,
    pub(super) info: PictureInfo,
    pub(crate) stats: IntraStats,
    pub(crate) inter_stats: InterStats,
    pub(super) reference: Option<ReferenceState>,
}

impl Completion {
    pub(super) fn retain(
        self,
        planes: ReferencePlanes,
        cells: Box<[Cell]>,
        timestamp: Option<i64>,
        origin: Option<u64>,
    ) -> Result<RetainedPicture> {
        let width = self.info.width as usize;
        let height = self.info.height as usize;
        let chroma = width / 2 * (height / 2);
        if planes.lengths() != [width * height, chroma, chroma]
            || cells.len() != width / 4 * (height / 4)
        {
            return Err(Error::InvalidData("selected_picture_incomplete"));
        }
        Ok(RetainedPicture {
            index: self.index,
            info: self.info,
            planes,
            cells,
            timestamp,
            origin,
            stats: self.stats,
            inter_stats: self.inter_stats,
            reference: self.reference,
        })
    }
}

/// The memory a picture may take beyond its own to be decoded row by row. It suffices when the
/// extra rows, counted in 16-bit samples, fit in a 16-bit luma plane: the choice then does not
/// depend on the bit depth, although block state and `records` stay the same size in 8-bit video.
pub(crate) fn row_allowance(info: PictureInfo, records: usize) -> Result<usize> {
    let [width, height] = [info.width as usize, info.height as usize];
    let rows = ((2usize << info.ctb_log2) + 4).min(height);
    let plane = width.checked_mul(height).and_then(|n| n.checked_mul(2));
    let cells = (rows / 4)
        .checked_mul(width / 4)
        .and_then(|n| n.checked_mul(core::mem::size_of::<Cell>()));
    plane
        .zip(cells.and_then(|n| n.checked_add(records)))
        .and_then(|(plane, fixed)| {
            let samples = plane.saturating_sub(fixed) / 2 * sample_size(info.bit_depth);
            samples.checked_add(fixed)
        })
        .ok_or(Error::Limit("reconstruction_memory"))
}

impl Producer {
    #[expect(
        clippy::result_large_err,
        reason = "return the untouched fallback owner without allocating"
    )]
    pub(crate) fn try_from_full(
        mut frame: Frame,
        fixed: usize,
        limit: usize,
    ) -> core::result::Result<(Self, RetainedPicture), (Frame, Error)> {
        let prepared = (|| {
            if frame.info.tiles || frame.info.wpp {
                return Err(Error::Unsupported("raster_picture_layout"));
            }
            let width = frame.info.width as usize;
            let height = frame.info.height as usize;
            let chroma = width / 2 * (height / 2);
            if frame.next_ctu != 0
                || frame.segment_closed
                || frame.filtered
                || frame.hash_seen
                || frame.wpp.is_some()
                || frame.reference.is_none()
                || frame.stats != IntraStats::default()
                || frame.inter_stats != InterStats::default()
                || frame.filter_ctus.iter().any(|ctu| ctu.seen)
                || frame.planes.lengths() != [width * height, chroma, chroma]
                || frame.cells.len() != width / 4 * (height / 4)
            {
                return Err(Error::InvalidData("raster_picture_state"));
            }
            let mut memory = Memory::new(fixed, limit)?;
            memory.charge(frame.heap_bytes()?)?;
            let ctb = 1usize << frame.info.ctb_log2;
            let capacity = (2 * ctb + 4).min(height);
            let chroma = capacity / 2 * (width / 2);
            let sample = frame.planes.sample_size();
            let mut planes =
                Planes::allocate(&mut memory, [capacity * width, chroma, chroma], sample)?;
            let mut cells = memory.allocate(capacity / 4 * (width / 4), Cell::empty())?;
            let window = Window::allocate(frame.info, sample, &mut memory)?;
            let end = (2 * ctb).min(height);
            with_buffers!(&mut planes, planes => {
                for (component, plane) in planes.iter_mut().enumerate() {
                    let scale = if component == 0 { 1 } else { 2 };
                    plane.truncate(end / scale * (width / scale));
                }
            });
            cells.truncate(end / 4 * (width / 4));
            Ok((planes, cells, window))
        })();
        let (planes, cells, window) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Err((frame, error)),
        };
        let backing = RetainedPicture {
            index: frame.index,
            info: frame.info,
            planes: ReferencePlanes::unchecked(
                core::mem::replace(&mut frame.planes, planes),
                frame.depth,
            ),
            cells: core::mem::replace(&mut frame.cells, cells).into_boxed_slice(),
            timestamp: None,
            origin: None,
            stats: frame.stats,
            inter_stats: frame.inter_stats,
            reference: frame.reference,
        };
        Ok((
            Self {
                frame,
                window,
                failed: false,
            },
            backing,
        ))
    }

    pub(crate) fn heap_bytes(&self) -> Result<usize> {
        self.window
            .extra_bytes()?
            .checked_add(self.frame.heap_bytes()?)
            .ok_or(Error::Limit("reconstruction_memory"))
    }

    pub(crate) fn decode(
        &mut self,
        input: SliceInput<'_>,
        references: &dyn crate::dpb::ReferenceProvider,
        remaining: &mut u64,
        fixed: usize,
        limit: usize,
        sink: &mut impl Sink,
    ) -> Result<usize> {
        if self.failed {
            return Err(Error::InvalidData("selected_segment_state"));
        }
        let result = (|| {
            if input.syntax.kind > 2 || input.syntax.kind < 2 && input.syntax.inter.is_none() {
                return Err(Error::InvalidData("inter_segment_state"));
            }
            let fixed = fixed
                .checked_add(self.window.extra_bytes()?)
                .ok_or(Error::Limit("reconstruction_memory"))?;
            let (ranges, _, peak) = self.frame.prepare_slice(&input, fixed, limit, None)?;
            if input.pps.tiles || input.pps.wpp {
                return Err(Error::Unsupported("raster_picture_layout"));
            }
            let window = &mut self.window;
            self.frame.traverse_slice(
                &input,
                &ranges,
                0..ranges.len(),
                remaining,
                |frame, slice, cabac| {
                    let location = frame.decode_ctu_rows(
                        &input,
                        Some(references),
                        slice,
                        cabac,
                        SampleRows {
                            origin: window.origin,
                            above: (window.reconstructed != 0).then_some(&window.lines),
                            above_y: window.reconstructed,
                        },
                    )?;
                    if location.x + 1 == input.layout.width {
                        window.row_complete(frame, sink)?;
                    }
                    Ok(location)
                },
            )?;
            if self.frame.complete() {
                self.window.filter_band(&mut self.frame, sink)?;
                self.frame.filtered = true;
            }
            Ok(peak)
        })();
        self.failed = result.is_err();
        result
    }

    pub(crate) fn finish(self) -> Result<Completion> {
        if self.failed
            || !self.frame.complete()
            || !self.frame.filtered
            || self.window.filtered != self.frame.info.height as usize
            || self.frame.filter_ctus.iter().any(|ctu| !ctu.seen)
        {
            return Err(Error::InvalidData("selected_picture_incomplete"));
        }
        Ok(Completion {
            index: self.frame.index,
            info: self.frame.info,
            stats: self.frame.stats,
            inter_stats: self.frame.inter_stats,
            reference: self.frame.reference,
        })
    }

    pub(crate) fn hash(&mut self, sei: crate::SeiInfo, planes: PlaneViews<'_>) -> Result<()> {
        if sei.picture_hash.is_none() && sei.reserved_hashes == 0 {
            return Ok(());
        }
        if !self.frame.complete() || self.frame.filter_ctus.iter().any(|ctu| !ctu.seen) {
            return Err(Error::InvalidData("selected_picture_incomplete"));
        }
        if !self.frame.filtered || self.frame.hash_seen {
            return Err(Error::InvalidData("selected_picture_hash_placement"));
        }
        self.frame.hash_seen = true;
        if let Some(expected) = sei.picture_hash {
            crate::picture_hash::verify(
                &expected,
                planes,
                self.frame.info.width as usize,
                self.frame.info.height as usize,
                self.frame.info.bit_depth,
            )?;
            self.frame.stats.picture_hashes += 1;
        }
        self.frame.stats.reserved_hashes += u64::from(sei.reserved_hashes);
        Ok(())
    }
}

impl Window {
    fn allocate(info: PictureInfo, sample: usize, memory: &mut Memory<'_>) -> Result<Self> {
        fn lines<S: Stored>(info: PictureInfo, memory: &mut Memory<'_>) -> Result<Storage<Lines>> {
            let width = info.width as usize;
            let rows = (2 * (1usize << info.ctb_log2) + 4).min(info.height as usize);
            let mut line = |samples| memory.allocate(samples, S::default());
            Ok(S::store(LinesOf {
                intra: [line(width)?, line(width / 2)?, line(width / 2)?],
                pre_sao: [line(width)?, line(width / 2)?, line(width / 2)?],
                source: line(rows * width)?,
            }))
        }
        Ok(Self {
            origin: 0,
            reconstructed: 0,
            filtered: 0,
            lines: if sample == 1 {
                lines::<u8>(info, memory)?
            } else {
                lines::<u16>(info, memory)?
            },
        })
    }

    fn extra_bytes(&self) -> Result<usize> {
        with_buffers!(&self.lines, lines => {
            lines.intra.iter().chain(&lines.pre_sao).try_fold(
                allocation_bytes(&lines.source)?,
                |total, plane| {
                    total
                        .checked_add(allocation_bytes(plane)?)
                        .ok_or(Error::Limit("reconstruction_memory"))
                },
            )
        })
    }

    fn row_complete(&mut self, frame: &mut Frame, sink: &mut impl Sink) -> Result<()> {
        let width = frame.info.width as usize;
        let ctb = 1usize << frame.info.ctb_log2;
        let start = self.reconstructed;
        let end = (start + ctb).min(frame.info.height as usize);
        with_samples!(&frame.planes, S => self.keep_border::<S>(frame, end))?;
        let begin = (start - self.origin) / 4 * (width / 4);
        let last = (end - self.origin) / 4 * (width / 4);
        sink.motion(MotionBand {
            rows: start..end,
            cells: frame
                .cells
                .get(begin..last)
                .ok_or(Error::Internal("raster_motion_band"))?,
        })?;
        let storage = SampleRows {
            origin: self.origin,
            above: None,
            above_y: 0,
        };
        frame.deblock_rows(false, start..end, storage)?;
        self.reconstructed = end;
        if start != 0 {
            self.filter_band(frame, sink)?;
            if end != frame.info.height as usize {
                self.advance(frame);
            }
        }
        Ok(())
    }

    /// Keeps the last reconstructed line above row `end` for intra prediction.
    fn keep_border<S: Stored>(&mut self, frame: &Frame, end: usize) -> Result<()> {
        let lines = S::get_mut(&mut self.lines)?;
        let planes = S::get(&frame.planes)?;
        for (component, (border, plane)) in lines.intra.iter_mut().zip(planes).enumerate() {
            let scale = if component == 0 { 1 } else { 2 };
            let width = frame.info.width as usize / scale;
            let last = (end / scale - self.origin / scale - 1) * width;
            border.copy_from_slice(
                plane
                    .get(last..last + width)
                    .ok_or(Error::Internal("raster_intra_border"))?,
            );
        }
        Ok(())
    }

    /// Applies sample adaptive offset to the deblocked `rows`. Edge offset also reads the line above
    /// them, as it was before its own offset, and the line below them.
    fn offset_band<S: Stored>(
        &mut self,
        frame: &mut Frame,
        rows: Range<usize>,
        storage: SampleRows<'_>,
    ) -> Result<()> {
        let lines = S::get_mut(&mut self.lines)?;
        for (component, previous) in lines.pre_sao.iter_mut().enumerate() {
            let scale = if component == 0 { 1 } else { 2 };
            let width = frame.info.width as usize / scale;
            let mut output = core::mem::take(
                S::get_mut(&mut frame.planes)?
                    .get_mut(component)
                    .ok_or(Error::Internal("raster_component"))?,
            );
            let result = (|| {
                let source = lines
                    .source
                    .get_mut(..output.len())
                    .ok_or(Error::Internal("raster_source"))?;
                let origin = storage.origin / scale;
                let first = (rows.start / scale - origin) * width;
                let past = ((rows.end / scale - origin + 1) * width).min(output.len());
                source
                    .get_mut(first..past)
                    .zip(output.get(first..past))
                    .map(|(source, output)| source.copy_from_slice(output))
                    .ok_or(Error::Internal("raster_source"))?;
                if rows.start != 0 {
                    source
                        .get_mut(first - width..first)
                        .ok_or(Error::Internal("raster_sao_border"))?
                        .copy_from_slice(previous);
                }
                let last = (rows.end / scale - origin - 1) * width;
                previous.copy_from_slice(
                    source
                        .get(last..last + width)
                        .ok_or(Error::Internal("raster_sao_border"))?,
                );
                frame.sao_rows(component, Some(source), &mut output, rows.clone(), storage)
            })();
            *S::get_mut(&mut frame.planes)?
                .get_mut(component)
                .ok_or(Error::Internal("raster_component"))? = output;
            result?;
        }
        Ok(())
    }

    fn filter_band(&mut self, frame: &mut Frame, sink: &mut impl Sink) -> Result<()> {
        let start = self.filtered;
        let end = (start + (1usize << frame.info.ctb_log2)).min(frame.info.height as usize);
        let storage = SampleRows {
            origin: self.origin,
            above: None,
            above_y: 0,
        };
        frame.deblock_rows(true, start..end, storage)?;
        with_samples!(&frame.planes, S => self.offset_band::<S>(frame, start..end, storage))?;
        sink.samples(SampleBand {
            origin: self.origin,
            rows: start..end,
            planes: &frame.planes,
        })?;
        self.filtered = end;
        Ok(())
    }

    fn advance(&mut self, frame: &mut Frame) {
        let origin = self.filtered.saturating_sub(4);
        let end =
            (self.filtered + 2 * (1usize << frame.info.ctb_log2)).min(frame.info.height as usize);
        with_buffers!(&mut frame.planes, planes => {
            for (component, plane) in planes.iter_mut().enumerate() {
                let scale = if component == 0 { 1 } else { 2 };
                let width = frame.info.width as usize / scale;
                let begin = (origin - self.origin) / scale * width;
                plane.copy_within(begin.., 0);
                plane.resize((end - origin) / scale * width, Default::default());
            }
        });
        let begin = (origin - self.origin) / 4 * (frame.info.width as usize / 4);
        let retained = frame.cells.len() - begin;
        frame.cells.copy_within(begin.., 0);
        frame.cells.truncate(retained);
        frame.cells.resize(
            (end - origin) / 4 * (frame.info.width as usize / 4),
            Cell::empty(),
        );
        self.origin = origin;
    }
}

#[cfg(test)]
pub(in crate::reconstruction) mod tests {
    use super::*;
    use crate::dpb::References;

    /// The kept lines that intra prediction reads.
    fn border(window: &Window) -> [Vec<u16>; 3] {
        with_buffers!(&window.lines, lines => lines.intra.each_ref().map(|line| {
            line.iter().map(|&sample| Sample::widen(sample)).collect()
        }))
    }

    /// Kept lines of 8-bit video that hold only what intra prediction reads.
    pub(in crate::reconstruction) fn intra_lines(lines: [Vec<u16>; 3]) -> Storage<Lines> {
        u8::store(LinesOf {
            intra: lines.map(|line| line.into_iter().map(u8::narrow).collect()),
            pre_sao: Default::default(),
            source: Vec::new(),
        })
    }

    pub(in crate::reconstruction) fn set_deadline(
        producer: &mut Producer,
        deadline: Option<std::time::Instant>,
    ) {
        producer.frame.deadline = deadline;
    }

    pub(in crate::reconstruction) fn conversion(input: SliceInput<'_>) -> Result<()> {
        let frame = Frame::new_full(&input, 0, References::default(), 0, usize::MAX, None)?;
        let original_bytes = frame.heap_bytes()?;
        let (producer, backing) =
            Producer::try_from_full(frame, 0, usize::MAX).map_err(|(_, error)| error)?;
        let bytes = producer.heap_bytes()? + backing.heap_bytes()?;
        #[cfg(feature = "native-hevc-rows-private")]
        {
            let capacity =
                super::super::continuation_capacity(input.picture, input.sps.ctu_count as usize)?;
            assert_eq!(backing.heap_bytes()?, capacity.retained);
            assert_eq!(original_bytes, capacity.retained + capacity.base);
            assert_eq!(producer.heap_bytes()?, capacity.base + capacity.row_extra);
        }
        let fixed = 17 + input.scratch_bytes;
        let dpb = crate::dpb::Dpb::new_reconstruction();
        for limit in [
            fixed + original_bytes - 1,
            fixed + original_bytes,
            fixed + bytes - 1,
            fixed + bytes,
        ] {
            let frame = Frame::new_full(&input, 0, References::default(), 0, usize::MAX, None)?;
            let planes = frame.planes.addresses();
            let cells = frame.cells.as_ptr();
            let metadata = frame.filter_ctus.as_ptr();
            let scratch = frame.scratch.coefficients.as_ptr();
            let contexts = frame.contexts;
            let qp = frame.qp;
            match Producer::try_from_full(frame, fixed, limit) {
                Ok((producer, backing)) => {
                    assert_eq!(limit, fixed + bytes);
                    assert_eq!(backing.planes.addresses(), planes);
                    assert_eq!(backing.cells.as_ptr(), cells);
                    assert_eq!(producer.frame.filter_ctus.as_ptr(), metadata);
                    assert_eq!(producer.frame.scratch.coefficients.as_ptr(), scratch);
                    assert_eq!(producer.frame.contexts, contexts);
                    assert_eq!(producer.frame.qp, qp);
                    assert_eq!(producer.heap_bytes()? + backing.heap_bytes()?, bytes);
                }
                Err((mut frame, error)) => {
                    assert!(limit < fixed + bytes);
                    assert_eq!(error, Error::Limit("reconstruction_memory"));
                    assert_eq!(frame.planes.addresses(), planes);
                    assert_eq!(frame.cells.as_ptr(), cells);
                    assert_eq!(frame.filter_ctus.as_ptr(), metadata);
                    assert_eq!(frame.scratch.coefficients.as_ptr(), scratch);
                    assert_eq!(frame.contexts, contexts);
                    assert_eq!(frame.qp, qp);
                    assert_eq!(frame.heap_bytes()?, original_bytes);
                    assert_eq!(frame.next_ctu, 0);
                    assert!(!frame.segment_closed);
                    assert_eq!(frame.stats, IntraStats::default());
                    frame.decode_full(input, &dpb, &mut 1000, 0, usize::MAX, 1, None)?;
                    assert!(frame.complete());
                }
            }
        }
        let mut frame = Frame::new_full(&input, 0, References::default(), 0, usize::MAX, None)?;
        frame.next_ctu = 1;
        match Producer::try_from_full(frame, 0, usize::MAX) {
            Ok(_) => panic!("partially reconstructed frame accepted"),
            Err((frame, error)) => {
                assert_eq!(frame.next_ctu, 1);
                assert_eq!(error, Error::InvalidData("raster_picture_state"));
            }
        }
        Ok(())
    }

    pub(in crate::reconstruction) fn producer(
        input: &SliceInput<'_>,
        poc: i32,
        references: References,
    ) -> Result<(Producer, TestSink)> {
        let frame = Frame::new_full(input, poc, references, 0, usize::MAX, None)?;
        let (producer, backing) = Producer::try_from_full(frame, input.scratch_bytes, usize::MAX)
            .map_err(|(_, error)| error)?;
        Ok((producer, TestSink::from_backing(backing)))
    }

    pub(in crate::reconstruction) fn assert_entropy(producer: &Producer, serial: &Frame) {
        assert_eq!(producer.frame.contexts, serial.contexts);
        assert_eq!(producer.frame.qp, serial.qp);
        assert_eq!(producer.frame.next_ctu, serial.next_ctu);
        assert_eq!(producer.frame.segment_closed, serial.segment_closed);
        assert_eq!(producer.frame.stats, serial.stats);
    }

    pub(in crate::reconstruction) fn intra_border(input: SliceInput<'_>) -> Result<()> {
        let dpb = crate::dpb::Dpb::new_reconstruction();
        let initial = SliceInput {
            header: crate::SliceHeader {
                first: true,
                address: 0,
                ..input.header
            },
            ..input
        };
        let mut serial = Frame::new_full(&initial, 0, References::default(), 0, usize::MAX, None)?;
        let (mut producer, mut sink) = producer(&initial, 0, References::default())?;
        let width = input.picture.width as usize;
        let ctb = 1usize << input.picture.ctb_log2;
        for frame in [&mut serial, &mut producer.frame] {
            for (component, plane) in frame.planes.edit().iter_mut().enumerate() {
                let scale = if component == 0 { 1 } else { 2 };
                for (index, sample) in plane
                    .iter_mut()
                    .take(width / scale * (ctb / scale))
                    .enumerate()
                {
                    *sample = ((80 + (index % (width / scale) / (8 / scale)) % 2 * 6)
                        << (input.picture.bit_depth - 8)) as u16;
                }
            }
            for (index, cell) in frame
                .cells
                .iter_mut()
                .take(width / 4 * (ctb / 4))
                .enumerate()
            {
                let (x, y) = (index % (width / 4) * 4, index / (width / 4) * 4);
                cell.set_mode(Some(coreav_kernels_hevc::IntraMode::new(26)?));
                cell.set_reconstructed(7);
                cell.set_qp(30);
                cell.set_slice(1);
                cell.set_edges(u8::from(x % 8 == 0) | (u8::from(y % 8 == 0) << 1));
                cell.set_transform_edges(cell.edges());
            }
            frame.filter_ctus[0] = super::super::filter::Ctu {
                seen: true,
                order: 0,
                slice: 1,
                across_slices: true,
                ..Default::default()
            };
            frame.next_ctu = 1;
            frame.segment_closed = true;
        }
        let unfiltered = serial.planes.words()[0][(ctb - 1) * width..ctb * width].to_vec();
        producer
            .window
            .row_complete(&mut producer.frame, &mut sink)?;
        assert_eq!(border(&producer.window)[0], unfiltered);
        assert_ne!(
            &producer.frame.planes.words()[0][(ctb - 1) * width..ctb * width],
            &unfiltered
        );
        assert!(producer.frame.stats.deblock_changed_samples[0] > 0);
        assert!(producer.frame.inter_stats.boundary_strengths[2] > 0);
        let mut serial_bins = 1000;
        let mut raster_bins = 1000;
        serial.decode_full(input, &dpb, &mut serial_bins, 0, usize::MAX, 1, None)?;
        producer.decode(input, &dpb, &mut raster_bins, 0, usize::MAX, &mut sink)?;
        serial.finalize(0, usize::MAX)?;
        let actual = sink.retain(producer.finish()?)?;
        assert_eq!(actual.stats.pcm_units, 0);
        assert!(actual.cells[ctb / 4 * (width / 4)].mode().is_some());
        assert_eq!(raster_bins, serial_bins);
        assert_eq!(actual.planes, serial.planes);
        assert_eq!(actual.stats, serial.stats);
        assert_eq!(actual.inter_stats, serial.inter_stats);
        Ok(())
    }

    pub(in crate::reconstruction) fn qp_continuation(
        first: SliceInput<'_>,
        second: SliceInput<'_>,
    ) -> Result<()> {
        let dpb = crate::dpb::Dpb::new_reconstruction();
        let mut serial = Frame::new_full(&first, 0, References::default(), 0, usize::MAX, None)?;
        let (mut producer, mut sink) = producer(&first, 0, References::default())?;
        let mut serial_bins = 1000;
        let mut producer_bins = 1000;
        serial.decode_full(first, &dpb, &mut serial_bins, 0, usize::MAX, 1, None)?;
        producer.decode(first, &dpb, &mut producer_bins, 0, usize::MAX, &mut sink)?;
        assert_eq!(sink.motion, 0);
        assert_eq!(sink.filtered, 0);
        serial.qp = super::super::syntax::Qp::new(29);
        producer.frame.qp = serial.qp;
        serial.decode_full(second, &dpb, &mut serial_bins, 0, usize::MAX, 1, None)?;
        producer.decode(second, &dpb, &mut producer_bins, 0, usize::MAX, &mut sink)?;
        assert_entropy(&producer, &serial);
        assert_eq!(serial_bins, producer_bins);
        let actual = sink.retain(producer.finish()?)?;
        assert_eq!(
            actual
                .cells
                .iter()
                .map(|cell| cell.qp())
                .collect::<Vec<_>>(),
            serial
                .cells
                .iter()
                .map(|cell| cell.qp())
                .collect::<Vec<_>>()
        );
        assert!(actual.cells.iter().any(|cell| cell.qp() == 29));
        Ok(())
    }

    pub(in crate::reconstruction) struct TestSink {
        pub(in crate::reconstruction) picture: RetainedPicture,
        pub(in crate::reconstruction) motion: usize,
        pub(in crate::reconstruction) filtered: usize,
        pub(in crate::reconstruction) commits: usize,
        prefix: [Vec<u16>; 3],
    }

    impl TestSink {
        pub(in crate::reconstruction) fn new(info: PictureInfo) -> Self {
            let mut picture = RetainedPicture::for_test(
                0,
                PictureInfo {
                    width: 8,
                    height: 8,
                    ..info
                },
                None,
            );
            picture.info = info;
            let width = info.width as usize;
            let height = info.height as usize;
            let chroma = width / 2 * (height / 2);
            let planes = Planes::allocate(
                &mut Memory::new(0, usize::MAX).unwrap(),
                [width * height, chroma, chroma],
                super::super::sample_size(info.bit_depth),
            );
            let depth = coreav_kernels_hevc::BitDepth::new(info.bit_depth as u8).unwrap();
            picture.planes = ReferencePlanes::unchecked(planes.unwrap(), depth);
            picture.cells = vec![picture.cells[0]; width / 4 * (height / 4)].into_boxed_slice();
            Self::from_backing(picture)
        }

        fn from_backing(picture: RetainedPicture) -> Self {
            Self {
                picture,
                motion: 0,
                filtered: 0,
                commits: 0,
                prefix: core::array::from_fn(|_| Vec::new()),
            }
        }

        pub(in crate::reconstruction) fn retain(
            self,
            completion: Completion,
        ) -> Result<RetainedPicture> {
            completion.retain(self.picture.planes, self.picture.cells, None, None)
        }
    }

    impl Sink for TestSink {
        fn motion(&mut self, band: MotionBand<'_>) -> Result<()> {
            assert_eq!(band.rows.start, self.motion);
            let stride = self.picture.info.width as usize / 4;
            self.picture.cells[band.rows.start / 4 * stride..band.rows.end / 4 * stride]
                .copy_from_slice(band.cells);
            self.motion = band.rows.end;
            Ok(())
        }

        fn samples(&mut self, band: SampleBand<'_>) -> Result<()> {
            assert_eq!(band.rows.start, self.filtered);
            assert!(band.rows.end <= self.motion);
            for component in 0..3 {
                let scale = if component == 0 { 1 } else { 2 };
                let width = self.picture.info.width as usize / scale;
                let prefix = self.filtered / scale * width;
                let plane = &self.picture.planes.words()[component];
                assert_eq!(&plane[..prefix], &self.prefix[component]);
                let begin = band.rows.start / scale * width;
                let end = band.rows.end / scale * width;
                let origin = band.origin / scale * width;
                with_samples!(band.planes, S => {
                    let source = &S::get(band.planes)?[component][begin - origin..end - origin];
                    S::get_mut(&mut self.picture.planes)?[component].write(begin, source)?;
                });
                let plane = &self.picture.planes.words()[component];
                assert_eq!(&plane[..prefix], &self.prefix[component]);
                self.prefix[component] = plane[..band.rows.end / scale * width].to_vec();
            }
            self.filtered = band.rows.end;
            self.commits += 1;
            Ok(())
        }
    }

    pub(in crate::reconstruction) fn filter_fixture(mut frame: Frame) -> Result<RetainedPicture> {
        let width = frame.info.width as usize;
        let height = frame.info.height as usize;
        let ctb = 1usize << frame.info.ctb_log2;
        let samples = frame.planes.words();
        let sample = frame.planes.sample_size();
        let cells = core::mem::take(&mut frame.cells);
        let capacity = (2 * ctb + 4).min(height);
        let mut memory = Memory::new(0, usize::MAX)?;
        let chroma = capacity / 2 * (width / 2);
        frame.planes = Planes::allocate(&mut memory, [capacity * width, chroma, chroma], sample)?;
        frame.cells = memory.allocate(capacity / 4 * (width / 4), cells[0])?;
        let mut sink = TestSink::new(frame.info);
        let window = Window::allocate(frame.info, sample, &mut memory)?;
        let end = (2 * ctb).min(height);
        for (component, plane) in frame.planes.edit().iter_mut().enumerate() {
            let scale = if component == 0 { 1 } else { 2 };
            plane.truncate(end / scale * (width / scale));
        }
        frame.cells.truncate(end / 4 * (width / 4));
        let mut producer = Producer {
            frame,
            window,
            failed: false,
        };
        let bytes = producer.heap_bytes()?;
        for start in (0..height).step_by(ctb) {
            let end = (start + ctb).min(height);
            let window = &mut producer.window;
            let frame = &mut producer.frame;
            for (component, source) in samples.iter().enumerate() {
                let scale = if component == 0 { 1 } else { 2 };
                let width = width / scale;
                let begin = start / scale * width;
                let last = end / scale * width;
                let origin = window.origin / scale * width;
                frame.planes.edit()[component][begin - origin..last - origin]
                    .copy_from_slice(&source[begin..last]);
            }
            let begin = start / 4 * (width / 4);
            let last = end / 4 * (width / 4);
            let origin = window.origin / 4 * (width / 4);
            frame.cells[begin - origin..last - origin].copy_from_slice(&cells[begin..last]);
            window.row_complete(frame, &mut sink)?;
            assert_eq!(producer.heap_bytes()?, bytes);
            with_buffers!(&producer.frame.planes, planes => {
                assert!(planes[0].capacity() <= capacity * width);
            });
            for (component, source) in samples.iter().enumerate() {
                let scale = if component == 0 { 1 } else { 2 };
                let width = width / scale;
                let last = (end / scale - 1) * width;
                assert_eq!(
                    border(&producer.window)[component],
                    source[last..last + width]
                );
            }
        }
        producer
            .window
            .filter_band(&mut producer.frame, &mut sink)?;
        producer.frame.filtered = true;
        assert_eq!(sink.filtered, height);
        assert_eq!(sink.commits, height.div_ceil(ctb));
        sink.retain(producer.finish()?)
    }
}
