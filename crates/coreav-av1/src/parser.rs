//! The OBU-level decoding process: OBU order, operating point selection,
//! frame header copies, tile group headers and the reference state they
//! update (sections 5.3, 5.9.1, 5.10, 5.11.1, 5.12, 7.4, 7.5, 7.20, 7.21).

use crate::bits::BitReader;
use crate::error::{Error, Result};
use crate::frame::{Context, FrameHeader, FrameType};
use crate::limits::Limits;
use crate::metadata::Metadata;
use crate::obu::{ObuHeader, ObuType};
use crate::picture::Picture;
use crate::recon::{Samples, final_after_reconstruction};
use crate::refs::{RefSlot, RefSlots};
use crate::sequence::SequenceHeader;
use crate::symbol::SymbolDecoder;
use crate::tile::{FrameBlocks, decode_tile};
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

/// What the decoder did with the tile data of a tile group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileData {
    /// Every tile of the group was decoded, and the exit process of each
    /// found the padding the specification requires.
    Decoded,
    /// Not decoded: the frame is an inter frame, which this decoder does not
    /// decode yet.
    InterFrame,
    /// Not decoded: the intra frame allows screen content tools (palette and
    /// intra block copy), which this decoder does not decode yet.
    ScreenContentTools,
}

/// What became of the samples of a frame whose last tile group was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSamples {
    /// Reconstructed, and final: the frame has no in-loop filtering,
    /// superres upscaling or film grain, which would change them.
    /// [`Parser::picture`] returns them.
    Final,
    /// Reconstructed, but the frame's in-loop filters, superres upscaling or
    /// film grain, which this decoder does not apply yet, change them; they
    /// are not given out.
    Unfiltered,
    /// Not reconstructed: the frame's tiles were not decoded ([`TileData`]
    /// says why).
    NotDecoded,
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
        /// What was done with its tiles.
        tile_data: TileData,
        /// What became of the frame's samples, when the group completes
        /// the frame.
        samples: Option<FrameSamples>,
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
    /// The arrays its tiles write and read and its samples, or why its
    /// tiles are not decoded.
    frame: core::result::Result<Frame, TileData>,
}

/// What the tiles of a frame being decoded write and read.
struct Frame {
    blocks: FrameBlocks,
    samples: Samples,
}

/// Whether this decoder decodes the tiles of a frame with `header`, those
/// of intra frames without screen content tools, with the arrays and
/// samples they need.
fn decoded_tiles(
    header: &FrameHeader,
    sequence: &SequenceHeader,
) -> Result<core::result::Result<Frame, TileData>> {
    Ok(if !header.frame_type.is_intra() {
        Err(TileData::InterFrame)
    } else if header.allow_screen_content_tools {
        Err(TileData::ScreenContentTools)
    } else {
        Ok(Frame {
            blocks: FrameBlocks::new(header.size.mi_rows as usize, header.size.mi_cols as usize)?,
            samples: Samples::new(sequence, header)?,
        })
    })
}

/// The bytes of an uncompressed header kept to check its copies.
const HEADER_COPY_BYTES: usize = 1024;

/// Reads a stream's OBUs one at a time, keeping the state that frame
/// headers depend on. It reads no tile data.
pub struct Parser {
    limits: Limits,
    sequence: Option<SequenceHeader>,
    operating_point_idc: u16,
    refs: RefSlots,
    pending: Option<Pending>,
    last_header: Option<FrameHeader>,
    prev_frame_id: Option<u32>,
    trace: Option<Vec<Element>>,
    picture: Option<Picture>,
}

impl Parser {
    /// A parser with no sequence header yet, selecting operating point 0.
    pub fn new(limits: Limits) -> Parser {
        Parser {
            limits,
            sequence: None,
            operating_point_idc: 0,
            refs: [RefSlot::EMPTY; 8],
            pending: None,
            last_header: None,
            prev_frame_id: None,
            trace: None,
            picture: None,
        }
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

    /// The samples of the frame the last tile group completed, when they
    /// are final ([`FrameSamples::Final`]); `None` once another frame header
    /// is read.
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
                let tiles = if frame.show_existing_frame {
                    Err(TileData::InterFrame)
                } else {
                    decoded_tiles(&frame, &sequence)?
                };
                self.refs = refs;
                self.last_header = Some(frame);
                if sequence.frame_id_numbers.is_some()
                    && (!frame.show_existing_frame || frame.frame_type == FrameType::Key)
                {
                    self.prev_frame_id = Some(frame.current_frame_id);
                }
                if frame.show_existing_frame {
                    let shown = self.wrapup(&frame, &sequence);
                    Obu::FrameHeader { shown }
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
        if let Some(old) = &self.sequence {
            if old.same_sequence(&sequence) {
                self.sequence = Some(sequence);
                return Ok(());
            }
            self.pending = None;
            self.refs = [RefSlot::EMPTY; 8];
        }
        self.prev_frame_id = None;
        self.operating_point_idc = sequence.operating_points[0].idc;
        self.sequence = Some(sequence);
        Ok(())
    }

    /// `tile_group_obu( sz )` (5.11.1) of the OBU `obu`, which `r` reads:
    /// its header, the tile sizes, which must fit the OBU, and each tile,
    /// decoded with exactly its bytes when the frame's tiles are decoded. In
    /// a frame OBU the group holds every tile (6.11.1).
    fn tile_group(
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
            if let Ok(frame) = pending.frame.as_mut() {
                let sd = SymbolDecoder::init_symbol(tile, pending.header.disable_cdf_update);
                let (blocks, samples) = (&mut frame.blocks, &mut frame.samples);
                decode_tile(sd, sequence, &pending.header, blocks, samples, tile_num)?
                    .exit_symbol()?;
            }
        }
        let tile_data = match &pending.frame {
            Ok(_) => TileData::Decoded,
            Err(not_decoded) => *not_decoded,
        };
        pending.next_tile = tg_end + 1;
        let frame_complete = tg_end == num_tiles - 1;
        let mut shown = None;
        let mut samples = None;
        if let Some(pending) = frame_complete.then(|| self.pending.take()).flatten() {
            let header = pending.header;
            samples = Some(match pending.frame {
                Ok(frame) if final_after_reconstruction(sequence, &header) => {
                    let c = &sequence.color;
                    self.picture = Some(Picture::new(
                        frame.samples,
                        header.size.upscaled_width as usize,
                        header.size.frame_height as usize,
                        (c.subsampling_x, c.subsampling_y),
                        c.num_planes(),
                        c.bit_depth,
                    ));
                    FrameSamples::Final
                }
                Ok(_) => FrameSamples::Unfiltered,
                Err(_) => FrameSamples::NotDecoded,
            });
            shown = self.wrapup(&header, sequence);
        }
        Ok(Obu::TileGroup {
            tg_start,
            tg_end,
            frame_complete,
            shown,
            tile_data,
            samples,
        })
    }

    /// The header part of the decode frame wrapup process (7.4): the
    /// reference frame update process, and the frame shown.
    fn wrapup(&mut self, header: &FrameHeader, sequence: &SequenceHeader) -> Option<Shown> {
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
        for (i, slot) in self.refs.iter_mut().enumerate() {
            if (header.refresh_frame_flags >> i) & 1 == 1 {
                *slot = saved;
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
