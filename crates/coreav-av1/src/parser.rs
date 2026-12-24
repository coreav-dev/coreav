//! The OBU-level decoding process: OBU order, operating point selection,
//! frame header copies, tile group headers and the reference state they
//! update (sections 5.3, 5.9.1, 5.10, 5.11.1, 5.12, 7.4, 7.5, 7.20, 7.21).

use std::sync::Arc;

use crate::bits::BitReader;
use crate::blocks::FrameBlocks;
use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::filter::{add_film_grain, buffered_rows, postfilter};
use crate::frame::{Context, FrameHeader, FrameType, PRIMARY_REF_NONE};
use crate::limits::Limits;
use crate::metadata::Metadata;
use crate::mfmv::{MotionField, motion_field_estimation, stored_mvs};
use crate::obu::{ObuHeader, ObuType};
use crate::picture::Picture;
use crate::recon::Samples;
use crate::refs::{FrameReferences, NUM_REF_FRAMES, RefSlot, RefSlots, Reference, Stored};
use crate::sequence::SequenceHeader;
use crate::symbol::SymbolDecoder;
use crate::tables::MI_SIZE;
use crate::tile::{TileFrame, decode_tile};
use crate::trace::Element;

/// A frame the stream shows: a frame with `show_frame` equal to 1 once its
/// last tile group is read, or the frame a `show_existing_frame` header names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    /// `UpscaledWidth`: the width of the decoded frame.
    pub width: u32,
    /// `FrameHeight`.
    pub height: u32,
    /// `RenderWidth`.
    pub render_width: u32,
    /// `RenderHeight`.
    pub render_height: u32,
    /// `BitDepth`.
    pub bit_depth: u8,
    /// `mono_chrome`.
    pub mono_chrome: bool,
    /// `subsampling_x`.
    pub subsampling_x: bool,
    /// `subsampling_y`.
    pub subsampling_y: bool,
    /// The shown frame's `frame_type`.
    pub frame_type: FrameType,
    /// Shown by `show_existing_frame`.
    pub existing: bool,
    /// `temporal_id` of the header that showed it.
    pub temporal_id: u8,
    /// `spatial_id` of the header that showed it.
    pub spatial_id: u8,
}

/// What one OBU was, and what it completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obu {
    /// A sequence header; [`Parser::sequence_header`] returns it.
    SequenceHeader,
    /// A temporal delimiter.
    TemporalDelimiter,
    /// A frame header; [`Parser::frame_header`] returns it. `shown` is
    /// set for `show_existing_frame`.
    FrameHeader {
        /// The frame it shows.
        shown: Option<Shown>,
    },
    /// A copy of the current frame header.
    RedundantFrameHeader,
    /// A tile group, or a frame OBU's header and tile group.
    TileGroup {
        /// `tg_start`.
        tg_start: u32,
        /// `tg_end`.
        tg_end: u32,
        /// The frame's last tile group was read.
        frame_complete: bool,
        /// The frame it shows, when it completes a frame with `show_frame`.
        shown: Option<Shown>,
    },
    /// A metadata OBU.
    Metadata(Metadata),
    /// A tile list OBU, which is parsed and not decoded.
    TileList {
        /// `tile_count_minus_1 + 1`.
        tile_count: u32,
    },
    /// A padding OBU.
    Padding,
    /// An OBU of a reserved type, ignored.
    Reserved,
    /// An OBU outside the selected operating point, dropped.
    Dropped,
}

/// The frame between its header and its last tile group.
struct Pending {
    header: FrameHeader,
    next_tile: u32,
    header_bits: usize,
    header_copy: [u8; HEADER_COPY_BYTES],
    /// `None` for a frame that is not decoded: a frame other than a key
    /// frame, with [`Parser::with_keyframes_only`].
    frame: Option<Frame>,
}

/// What the tiles of a frame being decoded write and read.
struct Frame {
    blocks: FrameBlocks,
    samples: Samples,
    /// The frame's CDF arrays, which each tile starts from.
    cdfs: Box<Cdfs>,
    /// The CDF arrays of tile `context_update_tile_id` after its exit
    /// process (8.2.4), with `disable_frame_end_update_cdf` 0.
    saved_cdfs: Option<Box<Cdfs>>,
    refs: FrameReferences,
}

const NO_TILE: Error = Error::Invalid("a tile outside the frame's tiles");

impl Frame {
    /// The arrays and samples of a frame with `header`, its CDF arrays
    /// (`init_non_coeff_cdfs` and `init_coeff_cdfs`, or `load_cdfs`), and
    /// what it reads from the frames in `slots` and `stored`: its
    /// references, the motion field estimated from them (7.9) and
    /// `PrevSegmentIds` (`load_previous_segment_ids`).
    fn new(
        header: &FrameHeader,
        sequence: &SequenceHeader,
        slots: &RefSlots,
        stored: &[Option<Arc<Stored>>; NUM_REF_FRAMES],
    ) -> Result<Frame> {
        let reference = |idx: u8| -> Result<Reference> {
            let i = usize::from(idx);
            match (slots.get(i), stored.get(i).and_then(Option::as_ref)) {
                (Some(slot), Some(stored)) if slot.valid => Ok(Reference {
                    slot: *slot,
                    stored: Arc::clone(stored),
                }),
                _ => Err(Error::Invalid(
                    "a reference frame slot holds no decoded frame",
                )),
            }
        };
        let primary = (header.primary_ref_frame != PRIMARY_REF_NONE)
            .then(|| {
                header
                    .ref_frame_idx
                    .get(usize::from(header.primary_ref_frame))
                    .copied()
            })
            .flatten()
            .map(reference)
            .transpose()?;
        let cdfs = match &primary {
            Some(p) => {
                let mut cdfs = p.stored.cdfs.clone();
                cdfs.for_each_mut(|cdf| {
                    if let Some(count) = cdf.last_mut() {
                        *count = 0;
                    }
                });
                cdfs
            }
            None => Box::new(Cdfs::new(header.quantization.base_q_idx)),
        };
        let mut refs = FrameReferences::default();
        if !header.frame_type.is_intra() {
            refs.refs = header
                .ref_frame_idx
                .iter()
                .map(|&idx| reference(idx))
                .collect::<Result<_>>()?;
            if header.use_ref_frame_mvs {
                refs.motion_field = Some(motion_field_estimation(sequence, header, &refs.refs)?);
            }
        }
        if let Some(p) = primary.filter(|p| {
            header.segmentation.enabled
                && p.slot.mi_rows == header.size.mi_rows
                && p.slot.mi_cols == header.size.mi_cols
        }) {
            refs.prev_segment_ids = p.stored.segment_ids.clone();
        }
        Ok(Frame {
            blocks: FrameBlocks::new(
                header,
                (
                    usize::from(sequence.color.subsampling_x),
                    usize::from(sequence.color.subsampling_y),
                ),
            )?,
            samples: Samples::new(sequence, header)?,
            cdfs,
            saved_cdfs: None,
            refs,
        })
    }
}

/// The bytes of an uncompressed header kept to check its copies.
const HEADER_COPY_BYTES: usize = 1024;

/// Reads a stream's OBUs one at a time, keeping the state that frame
/// headers depend on. It reads no tile data.
pub struct Parser {
    limits: Limits,
    sequence: Option<SequenceHeader>,
    operating_point: usize,
    operating_point_idc: u16,
    film_grain: bool,
    refs: RefSlots,
    /// The frame each slot holds beside its header state.
    stored: [Option<Arc<Stored>>; NUM_REF_FRAMES],
    pending: Option<Pending>,
    last_header: Option<FrameHeader>,
    prev_frame_id: Option<u32>,
    trace: Option<Vec<Element>>,
    picture: Option<Picture>,
    keyframes_only: bool,
}

impl Parser {
    /// A parser with no sequence header yet, selecting operating point 0.
    pub fn new(limits: Limits) -> Parser {
        Parser {
            limits,
            sequence: None,
            operating_point: 0,
            operating_point_idc: 0,
            film_grain: true,
            refs: [RefSlot::EMPTY; 8],
            stored: Default::default(),
            pending: None,
            last_header: None,
            prev_frame_id: None,
            trace: None,
            picture: None,
            keyframes_only: false,
        }
    }

    /// Decodes key frames only. Every frame header is still read, so the
    /// reference state stays that of the stream, but the tiles of other
    /// frames are not decoded: the slots they refresh hold no samples, and
    /// such a frame, or a `show_existing_frame` of such a slot, is shown
    /// with no [`Parser::picture`].
    pub fn with_keyframes_only(mut self) -> Parser {
        self.keyframes_only = true;
        self
    }

    /// Sets [`Limits::max_memory_bytes`] for the frames that follow.
    pub fn set_max_memory_bytes(&mut self, bytes: u64) {
        self.limits.max_memory_bytes = bytes;
    }

    /// Selects operating point `op` (`choose_operating_point( )`) from the
    /// next sequence header on, also when it repeats the current one; a
    /// sequence with fewer operating points selects its operating point 0.
    pub fn set_operating_point(&mut self, op: usize) {
        self.operating_point = op;
    }

    /// Whether shown frames get the film grain their headers apply (7.18.3);
    /// on by default. Frames kept for reference never have it.
    pub fn set_film_grain(&mut self, apply: bool) {
        self.film_grain = apply;
    }

    /// Records every syntax element of each following OBU, until turned
    /// off; [`Parser::trace`] returns those of the last OBU read.
    pub fn set_trace(&mut self, enabled: bool) {
        self.trace = enabled.then(Vec::new);
    }

    /// The syntax elements of the last OBU read, when tracing.
    pub fn trace(&self) -> &[Element] {
        self.trace.as_deref().unwrap_or(&[])
    }

    /// The active sequence header.
    pub fn sequence_header(&self) -> Option<&SequenceHeader> {
        self.sequence.as_ref()
    }

    /// The last frame header read.
    pub fn frame_header(&self) -> Option<&FrameHeader> {
        self.last_header.as_ref()
    }

    /// The samples of the frame the last frame header or tile group showed;
    /// `None` once another frame header is read.
    pub fn picture(&self) -> Option<&Picture> {
        self.picture.as_ref()
    }

    /// Reads the OBU at the start of `data` and returns what it was and
    /// how many bytes it took. An OBU without a size field takes all of
    /// `data`.
    ///
    /// A temporal delimiter, a sequence header that starts a new sequence
    /// and a shown key frame each end a frame whose tile groups did not all
    /// arrive; that frame is not shown. After an error the stream's state
    /// is unspecified; reading resumes at the next key frame.
    pub fn read_obu(&mut self, data: &[u8]) -> Result<(Obu, usize)> {
        let mut trace = self.trace.take();
        if let Some(trace) = trace.as_mut() {
            trace.clear();
        }
        let result = self.read_traced(data, trace.as_mut());
        self.trace = trace;
        result
    }

    /// Reads one OBU that fills all of `obu`, as an `obu_length` of the
    /// length-delimited format delimits it (Annex B,
    /// [`crate::LengthDelimited::obus`]). An `obu_size` that disagrees with
    /// that length is an error.
    pub fn read_whole_obu(&mut self, obu: &[u8]) -> Result<Obu> {
        let (event, used) = self.read_obu(obu)?;
        if used != obu.len() {
            return Err(Error::Invalid("obu_size disagrees with obu_length"));
        }
        Ok(event)
    }

    fn read_traced(
        &mut self,
        data: &[u8],
        mut trace: Option<&mut Vec<Element>>,
    ) -> Result<(Obu, usize)> {
        let mut r = BitReader::new(data, trace.as_deref_mut());
        let header = ObuHeader::parse(&mut r, data.len())?;
        let end = header.total_bytes();
        let obu = data
            .get(..end)
            .ok_or(Error::Truncated("an OBU's payload"))?;
        let mut r = BitReader::new(obu, trace);
        r.seek(header.header_bytes * 8);
        let (temporal_id, spatial_id) = header.extension.unwrap_or((0, 0));
        let layered = !matches!(
            header.obu_type,
            ObuType::SequenceHeader | ObuType::TemporalDelimiter
        );
        let idc = self.operating_point_idc;
        if layered && idc != 0 && header.extension.is_some() {
            let in_temporal = (idc >> temporal_id) & 1 == 1;
            let in_spatial = (idc >> (spatial_id + 8)) & 1 == 1;
            if !in_temporal || !in_spatial {
                return Ok((Obu::Dropped, end));
            }
        }
        let event = match header.obu_type {
            ObuType::SequenceHeader => {
                let sequence = SequenceHeader::parse(&mut r)?;
                r.trailing_bits()?;
                self.set_sequence(sequence)?;
                Obu::SequenceHeader
            }
            ObuType::TemporalDelimiter => {
                self.pending = None;
                Obu::TemporalDelimiter
            }
            ObuType::FrameHeader | ObuType::Frame => {
                let sequence = self
                    .sequence
                    .ok_or(Error::Invalid("a frame header before any sequence header"))?;
                let cx = Context {
                    sequence: &sequence,
                    limits: &self.limits,
                    temporal_id,
                    spatial_id,
                    prev_frame_id: self.prev_frame_id,
                };
                let mut refs = self.refs;
                let start = r.position();
                let frame = FrameHeader::parse(&mut r, &cx, &mut refs)?;
                let header_bits = r.position() - start;
                if self.pending.is_some()
                    && !(frame.frame_type == FrameType::Key && frame.show_frame)
                {
                    return Err(Error::Invalid(
                        "a frame header before the last tile group of the frame before",
                    ));
                }
                self.pending = None;
                self.picture = None;
                if header.obu_type == ObuType::Frame && frame.show_existing_frame {
                    return Err(Error::Invalid("show_existing_frame in a frame OBU"));
                }
                let mut header_copy = [0u8; HEADER_COPY_BYTES];
                let copied = obu
                    .get(start / 8..(start + header_bits).div_ceil(8))
                    .ok_or(Error::Truncated("uncompressed_header"))?;
                header_copy
                    .get_mut(..copied.len())
                    .ok_or(Error::Unsupported("a frame header longer than 1024 bytes"))?
                    .copy_from_slice(copied);
                if header.obu_type == ObuType::FrameHeader {
                    r.trailing_bits()?;
                } else {
                    r.byte_alignment()?;
                }
                let decoded = !frame.show_existing_frame
                    && !(self.keyframes_only && frame.frame_type != FrameType::Key);
                let tiles = if decoded {
                    self.limits.check_memory(
                        self.retained_bytes()
                            .saturating_add(frame_bytes(&sequence, &frame)),
                    )?;
                    Some(Frame::new(&frame, &sequence, &refs, &self.stored)?)
                } else {
                    None
                };
                self.refs = refs;
                self.last_header = Some(frame);
                if sequence.frame_id_numbers.is_some()
                    && (!frame.show_existing_frame || frame.frame_type == FrameType::Key)
                {
                    self.prev_frame_id = Some(frame.current_frame_id);
                }
                if frame.show_existing_frame {
                    self.show_existing(&frame, &sequence)?
                } else {
                    self.pending = Some(Pending {
                        header: frame,
                        next_tile: 0,
                        header_bits,
                        header_copy,
                        frame: tiles,
                    });
                    if header.obu_type == ObuType::Frame {
                        self.tile_group(&mut r, obu, &sequence, true)?
                    } else {
                        Obu::FrameHeader { shown: None }
                    }
                }
            }
            ObuType::RedundantFrameHeader => {
                let pending = self
                    .pending
                    .as_ref()
                    .ok_or(Error::Invalid("a redundant frame header outside a frame"))?;
                let start = r.position();
                let bits = pending.header_bits;
                for i in 0..bits {
                    let want = pending
                        .header_copy
                        .get(i / 8)
                        .map_or(0, |b| (b >> (7 - (i % 8))) & 1);
                    if r.f(1, "frame_header_copy_bit")? != u32::from(want) {
                        return Err(Error::Invalid(
                            "a redundant frame header differs from the frame header",
                        ));
                    }
                }
                debug_assert_eq!(r.position(), start + bits);
                r.trailing_bits()?;
                Obu::RedundantFrameHeader
            }
            ObuType::TileGroup => {
                let sequence = self
                    .sequence
                    .ok_or(Error::Invalid("a tile group before any sequence header"))?;
                if self.pending.is_none() {
                    return Err(Error::Invalid("a tile group outside a frame"));
                }
                self.tile_group(&mut r, obu, &sequence, false)?
            }
            ObuType::Metadata => Obu::Metadata(Metadata::parse(&mut r)?),
            ObuType::TileList => tile_list(&mut r)?,
            ObuType::Padding => Obu::Padding,
            ObuType::Reserved(_) => Obu::Reserved,
        };
        Ok((event, end))
    }

    fn set_sequence(&mut self, sequence: SequenceHeader) -> Result<()> {
        let op = if self.operating_point <= usize::from(sequence.operating_points_cnt_minus_1) {
            self.operating_point
        } else {
            0
        };
        self.operating_point_idc = sequence.operating_points.get(op).map_or(0, |p| p.idc);
        if let Some(old) = &self.sequence {
            if old.same_sequence(&sequence) {
                self.sequence = Some(sequence);
                return Ok(());
            }
            self.pending = None;
            self.refs = [RefSlot::EMPTY; 8];
            self.stored = Default::default();
        }
        self.prev_frame_id = None;
        self.sequence = Some(sequence);
        Ok(())
    }

    /// [`Parser::read_tile_group`], after whose failure the frame has no more
    /// tile groups: its blocks hold a part of the tile that failed.
    fn tile_group(
        &mut self,
        r: &mut BitReader,
        obu: &[u8],
        sequence: &SequenceHeader,
        frame_obu: bool,
    ) -> Result<Obu> {
        let group = self.read_tile_group(r, obu, sequence, frame_obu);
        if group.is_err() {
            self.pending = None;
        }
        group
    }

    /// `tile_group_obu( sz )` (5.11.1) of the OBU `obu`, which `r` reads:
    /// its header, the tile sizes, which must fit the OBU, and each tile,
    /// decoded with exactly its bytes when the frame's tiles are decoded. In
    /// a frame OBU the group holds every tile (6.11.1).
    fn read_tile_group(
        &mut self,
        r: &mut BitReader,
        obu: &[u8],
        sequence: &SequenceHeader,
        frame_obu: bool,
    ) -> Result<Obu> {
        let pending = self
            .pending
            .as_mut()
            .ok_or(Error::Invalid("a tile group outside a frame"))?;
        let t = pending.header.tile_info;
        let num_tiles = t.num_tiles();
        let start_bits = r.position();
        let present = num_tiles > 1 && r.flag("tile_start_and_end_present_flag")?;
        if present && frame_obu {
            return Err(Error::Invalid(
                "tile_start_and_end_present_flag in a frame OBU",
            ));
        }
        let (tg_start, tg_end) = if present {
            let tile_bits = t.tile_cols_log2 + t.tile_rows_log2;
            (r.f(tile_bits, "tg_start")?, r.f(tile_bits, "tg_end")?)
        } else {
            (0, num_tiles - 1)
        };
        if tg_start != pending.next_tile {
            return Err(Error::Invalid("tg_start is not the next tile"));
        }
        if tg_end < tg_start || tg_end >= num_tiles {
            return Err(Error::Invalid("tg_end out of range"));
        }
        r.byte_alignment()?;
        let mut sz = r.remaining() / 8;
        let _ = start_bits;
        for tile_num in tg_start..=tg_end {
            let tile_size = if tile_num == tg_end {
                if sz == 0 {
                    return Err(Error::Truncated("the last tile of a tile group"));
                }
                sz
            } else {
                let size =
                    u64::from(r.le(t.tile_size_bytes, ("tile_size_minus_1", tile_num as usize))?)
                        + 1;
                let size = usize::try_from(size).map_err(|_| Error::Truncated("a tile"))?;
                sz = size
                    .checked_add(t.tile_size_bytes as usize)
                    .and_then(|used| sz.checked_sub(used))
                    .ok_or(Error::Truncated("a tile"))?;
                size
            };
            let start = r.position() / 8;
            let end = start
                .checked_add(tile_size)
                .ok_or(Error::Truncated("a tile"))?;
            let tile = obu.get(start..end).ok_or(Error::Truncated("a tile"))?;
            r.seek(end * 8);
            let Some(frame) = pending.frame.as_mut() else {
                continue;
            };
            let sd = SymbolDecoder::init_symbol(tile, pending.header.disable_cdf_update);
            let tile_frame = TileFrame {
                blocks: frame.blocks.tile_mut(tile_num).ok_or(NO_TILE)?,
                samples: &mut frame.samples,
                cdfs: &frame.cdfs,
                refs: &frame.refs,
            };
            let (sd, cdfs) = decode_tile(sd, sequence, &pending.header, tile_frame, tile_num)?;
            sd.exit_symbol()?;
            if !pending.header.disable_frame_end_update_cdf && tile_num == t.context_update_tile_id
            {
                frame.saved_cdfs = Some(cdfs);
            }
        }
        pending.next_tile = tg_end + 1;
        let frame_complete = tg_end == num_tiles - 1;
        let shown = match frame_complete.then(|| self.pending.take()).flatten() {
            Some(pending) => self.complete(pending, sequence)?,
            None => None,
        };
        Ok(Obu::TileGroup {
            tg_start,
            tg_end,
            frame_complete,
            shown,
        })
    }

    /// The end of a frame whose last tile was decoded: [`finish`], the
    /// picture of a shown frame, and [`Parser::wrapup`].
    fn complete(&mut self, pending: Pending, sequence: &SequenceHeader) -> Result<Option<Shown>> {
        let header = pending.header;
        let Some(frame) = pending.frame else {
            return Ok(self.wrapup(&header, sequence, None));
        };
        let stored_frame = finish(frame, &header, sequence)?;
        if header.show_frame {
            self.picture = Some(picture(
                &stored_frame.samples,
                &header.saved(sequence),
                sequence,
                &header,
                self.film_grain,
            )?);
        }
        Ok(self.wrapup(&header, sequence, Some(stored_frame)))
    }

    /// Decodes every tile of the frame whose frame header was read last
    /// with `tile`, which writes the tile from the symbols it chooses and
    /// returns its CDF arrays after the tile, then ends the frame as its
    /// last tile group does.
    #[cfg(test)]
    pub(crate) fn encode_frame(
        &mut self,
        mut tile: impl FnMut(&SequenceHeader, &FrameHeader, TileFrame<'_>, u32) -> Result<Box<Cdfs>>,
    ) -> Result<Option<Shown>> {
        let sequence = self
            .sequence
            .ok_or(Error::Invalid("a frame before any sequence header"))?;
        let mut pending = self
            .pending
            .take()
            .ok_or(Error::Invalid("no frame header to encode tiles for"))?;
        let t = pending.header.tile_info;
        for tile_num in 0..t.num_tiles() {
            let frame = pending
                .frame
                .as_mut()
                .ok_or(Error::Invalid("a frame whose tiles are not decoded"))?;
            let tile_frame = TileFrame {
                blocks: frame.blocks.tile_mut(tile_num).ok_or(NO_TILE)?,
                samples: &mut frame.samples,
                cdfs: &frame.cdfs,
                refs: &frame.refs,
            };
            let cdfs = tile(&sequence, &pending.header, tile_frame, tile_num)?;
            if !pending.header.disable_frame_end_update_cdf && tile_num == t.context_update_tile_id
            {
                frame.saved_cdfs = Some(cdfs);
            }
        }
        self.complete(pending, &sequence)
    }

    /// The bytes the reference slots hold, each frame once, and those of
    /// [`Parser::picture`] when it is a film grain copy that no slot holds.
    pub fn held_bytes(&self) -> u64 {
        let own = self
            .picture
            .as_ref()
            .map(Picture::samples)
            .filter(|samples| {
                !self
                    .stored
                    .iter()
                    .flatten()
                    .any(|stored| Arc::ptr_eq(&stored.samples, samples))
            });
        self.retained_bytes()
            .saturating_add(own.map_or(0, |samples| samples.bytes()))
    }

    /// The bytes the reference slots hold, each frame once.
    pub fn retained_bytes(&self) -> u64 {
        let mut counted: Vec<*const Stored> = Vec::new();
        let mut bytes = 0u64;
        for stored in self.stored.iter().flatten() {
            if !counted.contains(&Arc::as_ptr(stored)) {
                counted.push(Arc::as_ptr(stored));
                bytes = bytes.saturating_add(stored.bytes());
            }
        }
        bytes
    }

    /// The decode frame wrapup process (7.4) of a frame header with
    /// `show_existing_frame`: the frame shown, and with a key frame the
    /// reference frame loading (7.21) and update (7.20) processes.
    fn show_existing(&mut self, header: &FrameHeader, sequence: &SequenceHeader) -> Result<Obu> {
        let i = usize::from(header.frame_to_show_map_idx);
        let slot = self.refs.get(i).copied().unwrap_or(RefSlot::EMPTY);
        let stored = self.stored.get(i).cloned().flatten();
        if let Some(s) = &stored {
            if self.film_grain
                && sequence.film_grain_params_present
                && header.film_grain.apply_grain
            {
                self.limits
                    .check_memory(self.retained_bytes().saturating_add(s.samples.bytes()))?;
            }
            self.picture = Some(picture(
                &s.samples,
                &slot,
                sequence,
                header,
                self.film_grain,
            )?);
        }
        let shown = self.wrapup(header, sequence, stored);
        Ok(Obu::FrameHeader { shown })
    }

    /// The reference frame update process (7.20) of the decode frame
    /// wrapup process (7.4), with `stored` the frame it saves, and the
    /// frame shown.
    fn wrapup(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
        stored: Option<Arc<Stored>>,
    ) -> Option<Shown> {
        let saved = if header.show_existing_frame {
            let slot = self
                .refs
                .get(usize::from(header.frame_to_show_map_idx))
                .copied();
            let mut saved = slot.unwrap_or(RefSlot::EMPTY);
            if saved.frame_type == FrameType::Key {
                saved.showable = false;
            }
            saved
        } else {
            header.saved(sequence)
        };
        for (i, (slot, frame)) in self.refs.iter_mut().zip(&mut self.stored).enumerate() {
            if (header.refresh_frame_flags >> i) & 1 == 1 {
                *slot = saved;
                frame.clone_from(&stored);
            }
        }
        (header.show_frame || header.show_existing_frame).then_some(Shown {
            width: saved.upscaled_width,
            height: saved.frame_height,
            render_width: saved.render_width,
            render_height: saved.render_height,
            bit_depth: saved.bit_depth,
            mono_chrome: sequence.color.mono_chrome,
            subsampling_x: saved.subsampling_x,
            subsampling_y: saved.subsampling_y,
            frame_type: saved.frame_type,
            existing: header.show_existing_frame,
            temporal_id: header.temporal_id,
            spatial_id: header.spatial_id,
        })
    }
}

/// The end of the decoding of a frame whose last tile group was read: the
/// frame end update of its CDF arrays (7.4, `frame_end_update_cdf`), the
/// motion field motion vector storage process (7.19) and its segment ids,
/// which the reference frame update process saves with its samples after
/// the in-loop filters.
fn finish(
    mut frame: Frame,
    header: &FrameHeader,
    sequence: &SequenceHeader,
) -> Result<Arc<Stored>> {
    if !header.disable_frame_end_update_cdf
        && let Some(saved) = frame.saved_cdfs.take()
    {
        frame.cdfs = saved;
    }
    let seg = &header.segmentation;
    let segment_ids = if seg.enabled && !seg.update_map {
        if frame.refs.prev_segment_ids.is_empty() {
            let (rows, cols) = frame.blocks.mi_dims();
            vec![0; rows * cols]
        } else {
            core::mem::take(&mut frame.refs.prev_segment_ids)
        }
    } else {
        frame.blocks.segment_ids()?
    };
    let samples = postfilter(sequence, header, &frame.blocks, frame.samples)?;
    #[cfg(test)]
    if !header.frame_type.is_intra() && header.size.use_superres {
        crate::tile::tests::coverage::upscaled_inter_frame();
    }
    let stored = Stored {
        mvs: stored_mvs(sequence, header, &frame.blocks)?,
        samples: Arc::new(samples),
        cdfs: frame.cdfs,
        segment_ids,
    };
    Ok(Arc::new(stored))
}

/// The most bytes a frame of `header` holds while it is decoded: its block
/// state, CDFs, motion field (7.9) and loaded segment ids, and its samples
/// with the upscaled frame (7.16) and the rows the in-loop filters buffer,
/// or with the copy of a shown frame that film grain is added to (7.18.3).
pub(crate) fn frame_bytes(sequence: &SequenceHeader, header: &FrameHeader) -> u64 {
    let samples = Samples::bytes_for(sequence, header);
    let rows = (u64::from(header.size.mi_rows) * MI_SIZE as u64).next_multiple_of(64);
    let filtering = (samples / rows.max(1))
        .saturating_mul(buffered_rows(rows))
        .saturating_add(if header.size.use_superres { samples } else { 0 });
    let grain = if sequence.film_grain_params_present {
        samples
    } else {
        0
    };
    let (mi_rows, mi_cols) = (header.size.mi_rows, header.size.mi_cols);
    let blocks = FrameBlocks::bytes_for(mi_rows, mi_cols);
    let motion_field = if !header.frame_type.is_intra() && header.use_ref_frame_mvs {
        MotionField::bytes_for(mi_rows, mi_cols)
    } else {
        0
    };
    let segment_ids = if header.segmentation.enabled {
        u64::from(mi_rows) * u64::from(mi_cols)
    } else {
        0
    };
    samples
        .saturating_add(filtering.max(grain))
        .saturating_add(blocks)
        .saturating_add(motion_field)
        .saturating_add(segment_ids)
        .saturating_add(size_of::<Cdfs>() as u64)
}

/// The picture the output process (7.18) gives out of `samples`, a frame of
/// the size and format `slot` holds: a copy with the film grain of `header`
/// added when it applies, since the reference slots keep the samples
/// without it.
fn picture(
    samples: &Arc<Samples>,
    slot: &RefSlot,
    sequence: &SequenceHeader,
    header: &FrameHeader,
    film_grain: bool,
) -> Result<Picture> {
    let samples =
        if film_grain && sequence.film_grain_params_present && header.film_grain.apply_grain {
            let mut grained = samples.try_clone()?;
            add_film_grain(sequence, header, &mut grained)?;
            #[cfg(test)]
            if header.show_existing_frame || !header.frame_type.is_intra() {
                crate::tile::tests::coverage::grain_output();
            }
            Arc::new(grained)
        } else {
            Arc::clone(samples)
        };
    let c = &sequence.color;
    Ok(Picture::new(
        samples,
        slot.upscaled_width as usize,
        slot.frame_height as usize,
        (slot.subsampling_x, slot.subsampling_y),
        c.num_planes(),
        slot.bit_depth,
    ))
}

/// `tile_list_obu()` (5.12.1), with each entry's data skipped.
fn tile_list(r: &mut BitReader) -> Result<Obu> {
    r.f(8, "output_frame_width_in_tiles_minus_1")?;
    r.f(8, "output_frame_height_in_tiles_minus_1")?;
    let tile_count = r.f(16, "tile_count_minus_1")? + 1;
    for i in 0..tile_count as usize {
        r.f(8, ("anchor_frame_idx", i))?;
        r.f(8, ("anchor_tile_row", i))?;
        r.f(8, ("anchor_tile_col", i))?;
        let bytes = r.f(16, ("tile_data_size_minus_1", i))? as usize + 1;
        if bytes * 8 > r.remaining() {
            return Err(Error::Truncated("coded_tile_data"));
        }
        r.seek(r.position() + bytes * 8);
    }
    if r.remaining() != 0 {
        return Err(Error::Invalid("bytes after the last tile list entry"));
    }
    Ok(Obu::TileList { tile_count })
}
