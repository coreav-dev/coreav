use std::{collections::VecDeque, sync::Arc, time::Instant};

use coreav_decode::native_hevc_private::OutputFrame;
use coreav_decode::picture_pool::Pool;
use coreav_decode::{Error, Limits};
use coreav_frame::{Chroma, ChromaLocation, ColorInfo, Frame, Picture, PixelFormat, Pixels, Plane};
use coreav_hevc::{
    DecodedPicture, IntraPlane, OutputMemory, PictureInfo, Samples,
    native_rows::{OutputHeader, SinkCost},
};

use crate::share::{RECORD_BYTES, Shares};
use crate::{check_deadline, codec_error, invalid, limit};

pub(super) struct Output {
    pub(super) limits: Limits,
    pub(super) deadline: Instant,
    color: ColorInfo,
    pub(super) ready: VecDeque<OutputFrame>,
    pending: u64,
    queued: u64,
    pending_memory: usize,
    decoded: u64,
    owner_bytes: usize,
    pub(super) pool: Arc<Pool>,
    slots: usize,
    pub(super) shares: Shares,
}

impl Output {
    pub(super) fn new(
        limits: Limits,
        deadline: Instant,
        color: ColorInfo,
        name_capacity: usize,
        threads: usize,
    ) -> Result<Self, Error> {
        check_deadline(deadline)?;
        let owner_bytes = core::mem::size_of::<super::NativeDecoder>()
            .checked_add(name_capacity)
            .ok_or(limit("HEVC owner size overflow"))?;
        Ok(Self {
            limits,
            deadline,
            color,
            ready: VecDeque::new(),
            pending: 0,
            queued: 0,
            pending_memory: 0,
            decoded: 0,
            owner_bytes,
            pool: Arc::default(),
            slots: threads.clamp(1, 16) + 2,
            shares: Shares::default(),
        })
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        check_deadline(self.deadline)
    }
    pub(super) fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }

    pub(super) fn retained_bytes(&self) -> Result<usize, Error> {
        self.ready
            .capacity()
            .checked_mul(core::mem::size_of::<OutputFrame>())
            .and_then(|n| n.checked_add(self.pending_memory))
            .and_then(|n| n.checked_add(self.owner_bytes))
            .and_then(|n| n.checked_add(self.shares.hidden()))
            .ok_or(limit("HEVC output memory overflow"))
    }

    /// Queued frames and idle pictures share one bound. A queued frame can outlast its
    /// share of `pending` (see `consume`), so the pool counts the queue itself.
    fn set_queued(&mut self, bytes: u64) {
        self.queued = bytes;
        self.pool.pending(bytes);
    }

    pub(super) fn pop(&mut self) -> Option<Frame> {
        self.ready.pop_front().map(|entry| {
            self.pending -= entry.bytes;
            self.pending_memory -= entry.memory;
            self.set_queued(self.queued - entry.bytes);
            entry.frame
        })
    }

    pub(super) fn consume(&mut self, offset: usize) -> Result<(), Error> {
        let entry = self
            .ready
            .get(offset)
            .ok_or(invalid("missing HEVC serial output"))?;
        self.pending = self
            .pending
            .checked_sub(entry.bytes)
            .ok_or(invalid("HEVC pending byte underflow"))?;
        Ok(())
    }

    pub(super) fn pop_rows(&mut self) -> Option<Frame> {
        self.ready.pop_front().map(|entry| {
            self.pending_memory -= entry.memory;
            self.set_queued(self.queued - entry.bytes);
            entry.frame
        })
    }

    #[cfg(test)]
    pub(super) fn push(
        &mut self,
        picture: DecodedPicture<'_>,
        memory: &mut OutputMemory<'_>,
    ) -> Result<(), Error> {
        self.queue(
            OutputHeader {
                index: picture.index,
                poc: picture.poc,
                timestamp: picture.timestamp,
                origin: picture.origin,
                info: picture.info,
            },
            Some(picture.planes),
            memory,
            false,
        )?;
        self.check()
    }

    pub(super) fn prepare(
        &mut self,
        header: OutputHeader,
        memory: &mut OutputMemory<'_>,
        bounded: bool,
    ) -> Result<bool, Error> {
        self.queue(header, None, memory, bounded)
    }

    fn queue(
        &mut self,
        picture: OutputHeader,
        sources: Option<[IntraPlane<'_>; 3]>,
        memory: &mut OutputMemory<'_>,
        bounded: bool,
    ) -> Result<bool, Error> {
        self.check()?;
        let origin = picture
            .origin
            .ok_or(invalid("HEVC output has no packet identity"))?;
        if origin & 1 != 0 {
            return Ok(false);
        }
        let info = picture.info;
        if info.width == 0
            || info.height == 0
            || info.width % 2 != 0
            || info.height % 2 != 0
            || info.visible_width % 2 != 0
            || info.visible_height % 2 != 0
        {
            return Err(invalid("invalid HEVC output geometry"));
        }
        let [left, right, top, bottom] = info.conformance_window;
        let cropped = |coded: u32, first: u32, last: u32| {
            first
                .checked_add(last)
                .and_then(|n| n.checked_mul(2))
                .and_then(|n| coded.checked_sub(n))
                .filter(|n| *n != 0)
        };
        if cropped(info.width, left, right) != Some(info.visible_width)
            || cropped(info.height, top, bottom) != Some(info.visible_height)
        {
            return Err(invalid("invalid HEVC conformance crop"));
        }
        let sample_bytes = match info.bit_depth {
            8 => 1usize,
            10 => 2usize,
            _ => return Err(invalid("invalid HEVC output sample depth")),
        };
        let bytes = (u64::from(info.visible_width) * u64::from(info.visible_height))
            .checked_mul(3)
            .and_then(|n| n.checked_div(2))
            .and_then(|n| n.checked_mul(sample_bytes as u64))
            .ok_or(limit("HEVC output size overflow"))?;
        self.limits
            .check_frame(info.visible_width, info.visible_height, bytes)?;
        let pending = self
            .pending
            .checked_add(bytes)
            .filter(|n| *n <= self.limits.max_pending_bytes)
            .ok_or(limit("pending HEVC frames exceed the output budget"))?;
        let decoded = self
            .decoded
            .checked_add(bytes)
            .filter(|n| *n <= self.limits.max_decoded_bytes)
            .ok_or(limit("decoded HEVC frames exceed the output budget"))?;
        if self.ready.len() == self.ready.capacity() {
            if bounded {
                return Err(codec_error(coreav_hevc::Error::Internal("output_records")));
            }
            let old = self
                .ready
                .capacity()
                .checked_mul(core::mem::size_of::<OutputFrame>())
                .ok_or(limit("HEVC queue size overflow"))?;
            let requested = self
                .ready
                .len()
                .checked_add(1)
                .and_then(|n| n.checked_mul(core::mem::size_of::<OutputFrame>()))
                .ok_or(limit("HEVC queue size overflow"))?;
            memory.reserve(requested).map_err(codec_error)?;
            self.ready
                .try_reserve_exact(1)
                .map_err(|_| limit("HEVC queue allocation"))?;
            let actual = self
                .ready
                .capacity()
                .checked_mul(core::mem::size_of::<OutputFrame>())
                .ok_or(limit("HEVC queue size overflow"))?;
            memory
                .reserve(
                    actual
                        .checked_sub(requested)
                        .ok_or(invalid("HEVC queue capacity"))?,
                )
                .map_err(codec_error)?;
            memory.release(old).map_err(codec_error)?;
        }
        let descriptors = 3 * core::mem::size_of::<Plane>();
        let length = usize::try_from(bytes).map_err(|_| limit("HEVC output size overflow"))?;
        memory.reserve(descriptors).map_err(codec_error)?;
        memory.reserve(length).map_err(codec_error)?;
        let (width, height) = (info.visible_width, info.visible_height);
        let format = PixelFormat::Yuv {
            chroma: Chroma::Cs420,
            depth: info.bit_depth as u8,
        };
        let shared = sources.is_none() && self.shares.admits(info, |bytes| memory.fits(bytes));
        let idle = if shared {
            0
        } else {
            bytes
                .saturating_mul(self.slots as u64)
                .min(self.limits.max_pending_bytes)
        };
        self.pool.configure(width, height, format, idle, self.slots);
        self.pool.pending(self.queued);
        let (pixels, owned) = if shared {
            let extra = Shares::extra(info).ok_or(limit("HEVC output size overflow"))?;
            memory.reserve(extra).map_err(codec_error)?;
            (self.shares.placeholder(info)?, length + RECORD_BYTES)
        } else {
            let mut pixels = self.pool.take(width, height, format)?;
            let capacity = pixels.capacity_bytes();
            memory
                .reserve(
                    capacity
                        .checked_sub(length)
                        .ok_or(invalid("HEVC plane capacity"))?,
                )
                .map_err(codec_error)?;
            if let Some(sources) = sources {
                Self::fill_planes(info, sources, &mut pixels)?;
            }
            (pixels, capacity)
        };
        let owned = owned
            .checked_add(descriptors)
            .ok_or(limit("HEVC output capacity overflow"))?;
        let vui = info.vui;
        let code = |value: Option<u32>| value.and_then(|n| u8::try_from(n).ok());
        let color = ColorInfo {
            primaries: code(vui.colour_primaries),
            transfer: code(vui.transfer_characteristics),
            matrix: code(vui.matrix_coeffs),
            full_range: vui.full_range,
            chroma_location: vui
                .chroma_location
                .and_then(|(top, _)| code(Some(top)))
                .and_then(ChromaLocation::from_code),
        }
        .or(self.color);
        self.pending_memory = self
            .pending_memory
            .checked_add(owned)
            .ok_or(limit("HEVC output memory overflow"))?;
        self.ready.push_back(OutputFrame {
            frame: Frame {
                pts: picture.timestamp,
                color,
                pixels: Pixels::Cpu(pixels),
            },
            bytes,
            memory: owned,
        });
        self.pending = pending;
        self.set_queued(self.queued + bytes);
        self.decoded = decoded;
        Ok(true)
    }

    pub(super) fn reserve_queue(
        &mut self,
        records: usize,
        memory: &mut OutputMemory<'_>,
        admit: &mut dyn FnMut(usize) -> coreav_hevc::Result<bool>,
    ) -> coreav_hevc::Result<bool> {
        if self.ready.capacity() >= records {
            let accepted = admit(self.ready.capacity())?;
            if accepted || self.ready.capacity() == records {
                return Ok(accepted);
            }
        }
        let record_bytes = core::mem::size_of::<OutputFrame>();
        let requested = records
            .checked_mul(record_bytes)
            .ok_or(coreav_hevc::Error::Limit("reconstruction_memory"))?;
        if memory.reserve(requested).is_err() {
            return Ok(false);
        }
        let mut allocation = Vec::<OutputFrame>::new();
        if allocation.try_reserve_exact(records).is_err() {
            memory.release(requested)?;
            return Ok(false);
        }
        let capacity = allocation.capacity();
        let actual = capacity
            .checked_mul(record_bytes)
            .ok_or(coreav_hevc::Error::Limit("reconstruction_memory"))?;
        if memory.reserve(actual - requested).is_err() {
            memory.release(requested)?;
            return Ok(false);
        }
        let mut replacement = VecDeque::from(allocation);
        if replacement.capacity() != capacity {
            memory.release(actual)?;
            return Ok(false);
        }
        let accepted = admit(capacity);
        if !matches!(accepted, Ok(true)) {
            memory.release(actual)?;
            return accepted;
        }
        let old = self
            .ready
            .capacity()
            .checked_mul(record_bytes)
            .ok_or(coreav_hevc::Error::Limit("reconstruction_memory"))?;
        while let Some(entry) = self.ready.pop_front() {
            replacement.push_back(entry);
        }
        self.ready = replacement;
        memory.release(old)?;
        Ok(true)
    }

    pub(super) fn qualify(
        &self,
        info: PictureInfo,
        probe: &mut coreav_hevc::native_rows::CapacityProbe,
    ) -> bool {
        let Some(area) = (info.visible_width as usize).checked_mul(info.visible_height as usize)
        else {
            return false;
        };
        let sample_bytes = if info.bit_depth == 10 { 2 } else { 1 };
        let Some(bytes) = area.checked_mul(sample_bytes) else {
            return false;
        };
        probe.check::<Plane>(3)
            && [bytes, bytes / 4]
                .into_iter()
                .all(|count| probe.check::<u8>(count))
    }

    pub(super) fn fill(&mut self, offset: usize, picture: DecodedPicture<'_>) -> Result<(), Error> {
        let entry = self
            .ready
            .get_mut(offset)
            .ok_or(invalid("missing prepared HEVC frame"))?;
        let Pixels::Cpu(destination) = &mut entry.frame.pixels else {
            return Err(invalid("prepared HEVC frame is not on CPU"));
        };
        if entry.frame.pts != picture.timestamp {
            return Err(invalid("prepared HEVC frame identity"));
        }
        if Shares::is_placeholder(destination) {
            let planes = picture
                .owner
                .share()
                .ok_or(invalid("HEVC samples are wider than their depth"))?;
            *destination = self.shares.picture(picture.info, planes)?;
            return Ok(());
        }
        if (
            destination.width(),
            destination.height(),
            destination.format().depth(),
        ) != (
            picture.info.visible_width,
            picture.info.visible_height,
            picture.info.bit_depth as u8,
        ) {
            return Err(invalid("prepared HEVC frame identity"));
        }
        Self::fill_planes(picture.info, picture.planes, destination)
    }

    fn fill_planes(
        info: PictureInfo,
        sources: [IntraPlane<'_>; 3],
        destination: &mut Picture,
    ) -> Result<(), Error> {
        for (component, source) in sources.into_iter().enumerate() {
            let scale = if component == 0 { 2usize } else { 1 };
            let width = info.visible_width as usize * scale / 2;
            let height = info.visible_height as usize * scale / 2;
            let left = info
                .conformance_window
                .first()
                .copied()
                .ok_or(invalid("HEVC crop offsets"))? as usize
                * scale;
            let top = info
                .conformance_window
                .get(2)
                .copied()
                .ok_or(invalid("HEVC crop offsets"))? as usize
                * scale;
            for row in 0..height {
                let start = top
                    .checked_add(row)
                    .and_then(|n| n.checked_mul(source.stride))
                    .and_then(|n| n.checked_add(left))
                    .ok_or(limit("HEVC crop offset overflow"))?;
                let end = start
                    .checked_add(width)
                    .ok_or(limit("HEVC crop offset overflow"))?;
                let samples = source
                    .samples
                    .get(start..end)
                    .ok_or(invalid("HEVC cropped plane is short"))?;
                let target = destination
                    .row_mut(component, row)
                    .ok_or(invalid("prepared HEVC row is short"))?;
                let mut high = 0;
                match samples {
                    Samples::Bits8(samples) if info.bit_depth == 8 => target
                        .get_mut(..width)
                        .ok_or(invalid("prepared HEVC row is short"))?
                        .copy_from_slice(samples),
                    Samples::Bits8(_) => {
                        return Err(invalid("HEVC samples are narrower than their depth"));
                    }
                    Samples::Bits16(samples) if info.bit_depth == 8 => {
                        for (packed, sample) in target.iter_mut().zip(samples) {
                            high |= *sample;
                            *packed = *sample as u8;
                        }
                    }
                    Samples::Bits16(samples) => {
                        for (packed, sample) in target.chunks_exact_mut(2).zip(samples) {
                            high |= *sample;
                            packed.copy_from_slice(&sample.to_le_bytes());
                        }
                    }
                }
                if u32::from(high) >= 1u32 << info.bit_depth {
                    return Err(invalid("HEVC output sample exceeds its depth"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn truncate(&mut self, keep: usize) {
        while self.ready.len() > keep {
            if let Some(entry) = self.ready.pop_back() {
                self.pending_memory -= entry.memory;
            }
        }
        self.pending = self.ready.iter().map(|entry| entry.bytes).sum();
        self.set_queued(self.pending);
    }

    pub(super) fn cost(&self, debt: usize, frame_bytes: usize) -> coreav_hevc::Result<SinkCost> {
        if debt > self.ready.len() {
            return Err(coreav_hevc::Error::Internal("output_ordinal"));
        }
        let mut remaining = self
            .ready
            .iter()
            .take(debt)
            .try_fold(0usize, |bytes, entry| {
                bytes.checked_add(usize::try_from(entry.bytes).ok()?)
            })
            .ok_or(coreav_hevc::Error::Limit("reconstruction_memory"))?;
        let mut debt_peak_bytes = remaining;
        for (index, entry) in self.ready.iter().take(debt).enumerate() {
            remaining = remaining
                .checked_sub(
                    usize::try_from(entry.bytes)
                        .map_err(|_| coreav_hevc::Error::Limit("reconstruction_memory"))?,
                )
                .ok_or(coreav_hevc::Error::Internal("output_ordinal"))?;
            let future = index
                .checked_add(1)
                .and_then(|count| count.checked_mul(frame_bytes))
                .and_then(|bytes| bytes.checked_add(remaining))
                .ok_or(coreav_hevc::Error::Limit("reconstruction_memory"))?;
            debt_peak_bytes = debt_peak_bytes.max(future);
        }
        Ok(SinkCost {
            max_packet_bytes: usize::try_from(self.limits.max_packet_bytes).unwrap_or(usize::MAX),
            max_nals: super::MAX_NALS,
            max_pending_bytes: self.limits.max_pending_bytes,
            queue_capacity: self.ready.capacity(),
            queued_frames: self.ready.len(),
            record_bytes: core::mem::size_of::<OutputFrame>(),
            plane_records_bytes: 3 * core::mem::size_of::<Plane>(),
            owner_bytes: self.owner_bytes,
            debt_peak_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(width: u32, height: u32) -> Result<OutputFrame, Error> {
        let width = width as usize;
        let height = height as usize;
        let bytes = width * height * 3 / 2;
        let picture = Picture::new(
            width as u32,
            height as u32,
            PixelFormat::Yuv {
                chroma: Chroma::Cs420,
                depth: 8,
            },
            vec![
                Plane::new(vec![0; width * height], width),
                Plane::new(vec![0; width * height / 4], width / 2),
                Plane::new(vec![0; width * height / 4], width / 2),
            ],
        )?;
        Ok(OutputFrame {
            frame: Frame {
                pts: None,
                color: Default::default(),
                pixels: Pixels::Cpu(picture),
            },
            bytes: bytes as u64,
            memory: bytes + 3 * core::mem::size_of::<Plane>(),
        })
    }

    fn sources<'a, T>(
        planes: &'a [Vec<T>; 3],
        samples: fn(&'a [T]) -> Samples<'a>,
        width: usize,
        height: usize,
    ) -> [IntraPlane<'a>; 3] {
        core::array::from_fn(|component| {
            let scale = if component == 0 { 1 } else { 2 };
            IntraPlane {
                samples: samples(planes.get(component).map_or(&[][..], Vec::as_slice)),
                width: width / scale,
                height: height / scale,
                stride: width / scale,
            }
        })
    }

    #[test]
    fn packed_rows_match_per_sample_little_endian_samples_and_refuse_excess_depth()
    -> Result<(), Error> {
        let (width, height) = (38usize, 22usize);
        for depth in [8u32, 10] {
            for window in [[0u32, 0, 0, 0], [2, 1, 3, 2]] {
                let planes: [Vec<u16>; 3] = core::array::from_fn(|component| {
                    let scale = if component == 0 { 1 } else { 2 };
                    (0..width / scale * (height / scale))
                        .map(|n| ((n * 7 + component * 13) % (1 << depth)) as u16)
                        .collect()
                });
                let info = PictureInfo {
                    width: width as u32,
                    height: height as u32,
                    visible_width: (width as u32) - 2 * (window[0] + window[1]),
                    visible_height: (height as u32) - 2 * (window[2] + window[3]),
                    bit_depth: depth,
                    profile_idc: if depth == 8 { 1 } else { 2 },
                    ctb_log2: 4,
                    tiles: false,
                    wpp: false,
                    conformance_window: window,
                    vui: Default::default(),
                };
                let bytes = if depth == 8 { 1 } else { 2 };
                let (visible_width, visible_height) =
                    (info.visible_width as usize, info.visible_height as usize);
                let new_destination = || {
                    Picture::new(
                        info.visible_width,
                        info.visible_height,
                        PixelFormat::Yuv {
                            chroma: Chroma::Cs420,
                            depth: depth as u8,
                        },
                        vec![
                            Plane::new(
                                vec![0; visible_width * visible_height * bytes],
                                visible_width * bytes,
                            ),
                            Plane::new(
                                vec![0; visible_width * visible_height / 4 * bytes],
                                visible_width / 2 * bytes,
                            ),
                            Plane::new(
                                vec![0; visible_width * visible_height / 4 * bytes],
                                visible_width / 2 * bytes,
                            ),
                        ],
                    )
                };
                let mut destination = new_destination()?;
                let narrow = planes
                    .each_ref()
                    .map(|plane| plane.iter().map(|&n| n as u8).collect::<Vec<_>>());
                let narrow = sources(&narrow, Samples::Bits8, width, height);
                let rows = |picture: &Picture| -> Vec<Vec<u8>> {
                    let rows = (0..3).flat_map(|component| picture.rows(component));
                    rows.map(<[u8]>::to_vec).collect()
                };
                let blank = rows(&destination);
                let filled = Output::fill_planes(info, narrow, &mut destination);
                assert_eq!(filled.is_ok(), depth == 8);
                let packed = core::mem::replace(&mut destination, new_destination()?);
                assert_eq!(rows(&packed) == blank, depth == 10);
                let wide = sources(&planes, Samples::Bits16, width, height);
                Output::fill_planes(info, wide, &mut destination)?;
                assert!(depth == 10 || rows(&packed) == rows(&destination));
                for (component, plane) in planes.iter().enumerate() {
                    let scale = if component == 0 { 2 } else { 1 };
                    let stride = width * scale / 2;
                    let left = window[0] as usize * scale;
                    let top = window[2] as usize * scale;
                    for row in 0..visible_height * scale / 2 {
                        let expected: Vec<u8> = plane
                            .get((top + row) * stride + left..)
                            .unwrap_or_default()
                            .iter()
                            .take(visible_width * scale / 2)
                            .flat_map(|sample| sample.to_le_bytes().into_iter().take(bytes))
                            .collect();
                        assert_eq!(
                            destination.row_mut(component, row),
                            Some(&mut expected.clone()[..])
                        );
                    }
                }
                let last = (window[2] as usize * 2 + 1) * width + window[0] as usize * 2 + 1;
                let blank = planes.each_ref().map(|plane| vec![0; plane.len()]);
                for mut excessive in [planes, blank] {
                    if let Some(sample) = excessive.get_mut(0).and_then(|plane| plane.get_mut(last))
                    {
                        *sample = 1 << depth;
                    }
                    assert_eq!(
                        Output::fill_planes(
                            info,
                            sources(&excessive, Samples::Bits16, width, height),
                            &mut destination
                        )
                        .map_err(|error| error.to_string()),
                        Err(invalid("HEVC output sample exceeds its depth").to_string())
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn debt_capacity_covers_every_old_prefix_replaced_by_new_geometry() -> Result<(), Error> {
        for (sizes, expected) in [([(2, 2), (20, 20)], 960), ([(20, 20), (2, 2)], 720)] {
            let mut output = Output::new(
                Limits::default(),
                Instant::now() + std::time::Duration::from_secs(30),
                Default::default(),
                0,
                1,
            )?;
            for (width, height) in sizes {
                output.ready.push_back(packed(width, height)?);
            }
            assert_eq!(output.cost(2, 360).unwrap().debt_peak_bytes, expected);
            assert_eq!(output.cost(0, 360).unwrap().debt_peak_bytes, 0);
            assert!(output.cost(3, 360).is_err());
        }
        Ok(())
    }
}
