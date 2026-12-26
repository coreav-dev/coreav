//! The OBU-level decoding process: OBU order, operating point selection,
//! frame header copies, tile group headers and the reference state they
//! update (sections 5.3, 5.9.1, 5.10, 5.11.1, 5.12, 7.4, 7.5, 7.20, 7.21).

use std::sync::{Arc, Weak};

use crate::bits::BitReader;
use crate::blocks::FrameBlocks;
use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::filter::{filter_bytes, postfilter};
use crate::frame::{Context, FrameHeader, FrameType, PRIMARY_REF_NONE};
use crate::limits::Limits;
use crate::metadata::Metadata;
use crate::mfmv::{MotionField, motion_field_estimation, stored_mvs};
use crate::obu::{ObuHeader, ObuType};
use crate::picture::Picture;
use crate::recon::Samples;
use crate::refs::{FrameReferences, NUM_REF_FRAMES, RefSlot, RefSlots, Reference};
use crate::sequence::SequenceHeader;
#[cfg(test)]
use crate::stored::Buffers;
use crate::stored::{Final, Saved, Stored};
use crate::symbol::SymbolDecoder;
use crate::threads::{FrameTask, Grain, QueuedTiles, Threads};
use crate::tile::{ParsedFrame, TileFrame, decode_tile};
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
    tiles: Tiles,
}

/// What becomes of the tiles of a frame.
enum Tiles {
    /// Each is decoded as it is read.
    Decoded(Box<Frame>),
    /// A thread decodes them once all are read, unless the memory budget
    /// has no room for that.
    Queued(Box<Sources>, QueuedTiles),
    /// They are not decoded: those of a frame other than a key frame, with
    /// [`Parser::with_keyframes_only`].
    Skipped,
}

/// The earlier frames a frame reads.
pub(crate) struct Sources {
    /// The one `primary_ref_frame` names.
    primary: Option<Reference>,
    /// The references from `LAST_FRAME` to `ALTREF_FRAME`; none for an
    /// intra frame.
    refs: Vec<Reference>,
}

/// What the tiles of a frame being decoded write and read.
pub(crate) struct Frame {
    pub(crate) blocks: FrameBlocks,
    pub(crate) samples: Samples,
    /// The frame's CDF arrays, which each tile starts from.
    cdfs: Box<Cdfs>,
    /// The CDF arrays of tile `context_update_tile_id` after its exit
    /// process (8.2.4), with `disable_frame_end_update_cdf` 0.
    saved_cdfs: Option<Box<Cdfs>>,
    pub(crate) refs: FrameReferences,
}

const NO_TILE: Error = Error::Invalid("a tile outside the frame's tiles");

impl Sources {
    fn new(
        header: &FrameHeader,
        slots: &RefSlots,
        stored: &[Option<Arc<Stored>>; NUM_REF_FRAMES],
    ) -> Result<Sources> {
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
        let refs = if header.frame_type.is_intra() {
            Vec::new()
        } else {
            let refs = header.ref_frame_idx.iter().map(|&idx| reference(idx));
            refs.collect::<Result<_>>()?
        };
        Ok(Sources { primary, refs })
    }
}

impl Frame {
    /// The arrays and samples of a frame with `header`, its CDF arrays
    /// (`init_non_coeff_cdfs` and `init_coeff_cdfs`, or `load_cdfs`), and
    /// what it reads from `sources` once they are parsed: its references,
    /// the motion field estimated from them (7.9) and `PrevSegmentIds`
    /// (`load_previous_segment_ids`). Its samples are 0, in the memory of
    /// `idle` where that fits.
    pub(crate) fn new(
        header: &FrameHeader,
        sequence: &SequenceHeader,
        sources: &Sources,
        idle: Samples,
    ) -> Result<Frame> {
        let primary = match &sources.primary {
            Some(p) => Some((&p.slot, p.stored.saved()?)),
            None => None,
        };
        let cdfs = match &primary {
            Some((_, saved)) => {
                let mut cdfs = saved.cdfs.clone();
                cdfs.for_each_mut(|cdf| {
                    if let Some(count) = cdf.last_mut() {
                        *count = 0;
                    }
                });
                cdfs
            }
            None => Box::new(Cdfs::new(header.quantization.base_q_idx)),
        };
        let mut refs = FrameReferences {
            refs: sources.refs.clone(),
            ..FrameReferences::default()
        };
        if !header.frame_type.is_intra() && header.use_ref_frame_mvs {
            refs.motion_field = Some(motion_field_estimation(sequence, header, &refs.refs)?);
        }
        if let Some((_, saved)) = primary.filter(|(slot, _)| {
            header.segmentation.enabled
                && slot.mi_rows == header.size.mi_rows
                && slot.mi_cols == header.size.mi_cols
        }) {
            refs.prev_segment_ids = saved.segment_ids.clone();
        }
        #[cfg(test)]
        tests::assert_previous_segment_ids(header, sources, &refs.prev_segment_ids)?;
        Ok(Frame {
            blocks: FrameBlocks::new(
                header,
                (
                    usize::from(sequence.color.subsampling_x),
                    usize::from(sequence.color.subsampling_y),
                ),
            )?,
            samples: idle.renew(sequence, header)?,
            cdfs,
            saved_cdfs: None,
            refs,
        })
    }

    /// Decodes the tile `tile_num`, whose bytes are `data`, through its exit
    /// process.
    pub(crate) fn decode_tile(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
        tile_num: u32,
        data: &[u8],
    ) -> Result<()> {
        let sd = SymbolDecoder::init_symbol(data, header.disable_cdf_update);
        let tile_frame = TileFrame {
            blocks: self.blocks.tile_mut(tile_num).ok_or(NO_TILE)?,
            samples: &mut self.samples,
            cdfs: &self.cdfs,
            refs: &self.refs,
        };
        let (sd, cdfs) = decode_tile(sd, sequence, header, tile_frame, tile_num)?;
        sd.exit_symbol()?;
        self.tile_done(header, tile_num, cdfs);
        Ok(())
    }

    /// Parses the tile `tile_num`, whose bytes are `data`, through its exit
    /// process, into `parsed`.
    pub(crate) fn parse_tile(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
        tile_num: u32,
        data: &[u8],
        parsed: &mut ParsedFrame,
    ) -> Result<()> {
        let sd = SymbolDecoder::init_symbol(data, header.disable_cdf_update);
        let blocks = self.blocks.tile_mut(tile_num).ok_or(NO_TILE)?;
        let frame = (blocks, &*self.cdfs, &self.refs);
        let (sd, cdfs) = parsed.parse_tile(sd, (sequence, header), frame, tile_num)?;
        sd.exit_symbol()?;
        self.tile_done(header, tile_num, cdfs);
        Ok(())
    }

    /// Diagnosis: parses every tile on a thread of its own.
    pub(crate) fn parse_tiles(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
        tiles: &[(u32, &[u8])],
        parsed: &mut ParsedFrame,
    ) -> Result<()> {
        parsed.tiles.resize_with(tiles.len(), ParsedFrame::default);
        let (cdfs, refs) = (&*self.cdfs, &self.refs);
        let done: Vec<Result<Box<Cdfs>>> = std::thread::scope(|scope| {
            let threads: Vec<_> = tiles
                .iter()
                .zip(self.blocks.tiles_mut())
                .zip(&mut parsed.tiles)
                .map(|((&(tile_num, data), blocks), parsed)| {
                    scope.spawn(move || {
                        parsed.clear();
                        let sd = SymbolDecoder::init_symbol(data, header.disable_cdf_update);
                        let (sd, cdfs) = parsed.parse_tile(
                            sd,
                            (sequence, header),
                            (blocks, cdfs, refs),
                            tile_num,
                        )?;
                        sd.exit_symbol()?;
                        Ok(cdfs)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap_or(Err(NO_TILE)))
                .collect()
        });
        for (&(tile_num, _), cdfs) in tiles.iter().zip(done) {
            self.tile_done(header, tile_num, cdfs?);
        }
        Ok(())
    }

    /// Keeps the CDF arrays `cdfs` of the tile `tile_num` when they are the
    /// ones the frame saves.
    fn tile_done(&mut self, header: &FrameHeader, tile_num: u32, cdfs: Box<Cdfs>) {
        if !header.disable_frame_end_update_cdf
            && tile_num == header.tile_info.context_update_tile_id
        {
            self.saved_cdfs = Some(cdfs);
        }
    }

    /// What the reference frame update process (7.20) saves beside the
    /// samples, once every tile is parsed: the frame end update of the CDF
    /// arrays (7.4, `frame_end_update_cdf`), the motion vectors of the motion
    /// field motion vector storage process (7.19) and the segment ids.
    pub(crate) fn saved(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
    ) -> Result<Saved> {
        let seg = &header.segmentation;
        #[cfg(test)]
        let one_by_one = tests::segment_ids_one_by_one(header, &self.blocks, &self.refs);
        let segment_ids = if !seg.enabled {
            Vec::new()
        } else if !seg.update_map {
            core::mem::take(&mut self.refs.prev_segment_ids)
        } else {
            self.blocks.segment_ids()?
        };
        #[cfg(test)]
        tests::assert_segment_ids(&segment_ids, &one_by_one);
        Ok(Saved {
            cdfs: self.saved_cdfs.take().unwrap_or_else(|| self.cdfs.clone()),
            mvs: stored_mvs(sequence, header, &self.blocks)?,
            segment_ids,
        })
    }

    /// The end of the decoding of a frame whose last tile was decoded:
    /// [`Frame::saved`], and the samples after the in-loop filters.
    pub(crate) fn finish(
        mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
    ) -> Result<(Saved, Samples)> {
        let saved = self.saved(header, sequence)?;
        let samples = postfilter(sequence, header, &self.blocks, self.samples)?;
        #[cfg(test)]
        if !header.frame_type.is_intra() && header.size.use_superres {
            crate::tile::tests::coverage::upscaled_inter_frame();
        }
        Ok((saved, samples))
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
    threads: Option<Threads>,
    /// With threads, the frames decoded or being decoded that something may
    /// still hold.
    handed: Vec<Weak<Stored>>,
    /// With threads, the error that ended the stream.
    failed: Option<Error>,
    /// Whether frames read their references in runs of rows, as from frames
    /// still being decoded.
    #[cfg(test)]
    pub(crate) in_runs: bool,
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
            threads: None,
            handed: Vec::new(),
            failed: None,
            #[cfg(test)]
            in_runs: false,
        }
    }

    /// Decodes up to `threads` frames at once, each on a thread of its own;
    /// 1, and any number where the system starts no thread, decodes on the
    /// calling thread alone. The frames given out, their order and the error
    /// that ends the stream do not depend on it, but come later:
    ///
    /// - [`Parser::read_obu`] returns before the frame it completes is
    ///   decoded. [`Picture::wait`] waits for the frame, and returns the
    ///   first error of the frames up to it.
    /// - [`Parser::finish`] waits for the frames that no picture shows.
    /// - An error ends the stream: `read_obu` returns it from then on, after
    ///   the errors of the frames before it.
    ///
    /// The number is lowered while the frames in flight would not fit
    /// [`Limits::max_memory_bytes`] ([`Parser::frames_in_flight`]). Calling
    /// it again first does what [`Parser::finish`] does.
    pub fn with_threads(mut self, threads: usize) -> Parser {
        if self.threads.is_some() {
            // The error stays in `failed`.
            let _ = self.finish();
        }
        self.threads = (threads > 1).then(|| Threads::start(threads)).flatten();
        self
    }

    /// How many frames may be in flight at once, the last one given to the
    /// threads included. It is what the memory budget has room for beside the
    /// pictures the caller holds, so a caller waits for a picture, and drops
    /// it, once that many frames follow it.
    pub fn frames_in_flight(&self) -> usize {
        self.threads.as_ref().map_or(1, Threads::depth)
    }

    /// The samples that nothing reads any more.
    #[cfg(test)]
    pub(crate) fn buffers(&self) -> &Buffers {
        self.threads.as_ref().unwrap().buffers()
    }

    #[cfg(test)]
    pub(crate) fn shared_buffers(&self) -> Arc<Buffers> {
        self.threads.as_ref().unwrap().shared_buffers()
    }

    /// Keeps `count` more records of frames like the last one.
    #[cfg(test)]
    pub(crate) fn keep_records(&self, count: usize) {
        if let (Some(threads), Some(seq), Some(hdr)) =
            (&self.threads, &self.sequence, &self.last_header)
        {
            threads.keep_records(seq, hdr, count);
        }
    }

    /// The last frame header, with what [`Parser::room`] leaves for another
    /// frame of it.
    #[cfg(test)]
    pub(crate) fn last_frame(&self) -> Option<(FrameHeader, u64)> {
        let header = self.last_header?;
        Some((header, self.room(&self.sequence?, &header)))
    }

    /// The frames the reference slots hold.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> impl Iterator<Item = &Arc<Stored>> {
        self.stored.iter().flatten()
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> u64 {
        self.threads.as_ref().map_or(0, Threads::in_flight)
    }

    #[cfg(test)]
    pub(crate) fn records_kept(&self) -> usize {
        self.threads.as_ref().map_or(0, Threads::records_kept)
    }

    /// Waits until every frame read is decoded, and returns the first error
    /// that no call returned yet or that ended the stream. The frame of
    /// which tile groups are missing ends there.
    pub fn finish(&mut self) -> Result<()> {
        self.abandon();
        if let (None, Some(threads)) = (self.failed, &self.threads) {
            self.failed = threads.wait().err();
        }
        self.failed.map_or(Ok(()), Err)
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
    /// is unspecified; reading resumes at the next key frame, but not with
    /// [`Parser::with_threads`].
    pub fn read_obu(&mut self, data: &[u8]) -> Result<(Obu, usize)> {
        if self
            .threads
            .as_ref()
            .is_some_and(|t| t.order().has_failed())
        {
            self.finish()?;
        }
        if let Some(error) = self.failed {
            return Err(error);
        }
        let mut trace = self.trace.take();
        if let Some(trace) = trace.as_mut() {
            trace.clear();
        }
        let mut result = self.read_traced(data, trace.as_mut());
        self.trace = trace;
        if self.threads.is_some()
            && let Err(error) = result
        {
            let first = self.finish().err().unwrap_or(error);
            self.failed = Some(first);
            result = Err(first);
        }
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
                self.abandon();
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
                self.abandon();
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
                    let sources = Sources::new(&frame, &refs, &self.stored)?;
                    if self.threads.is_some() {
                        Tiles::Queued(Box::new(sources), QueuedTiles::default())
                    } else {
                        Tiles::Decoded(Box::new(Frame::new(
                            &frame,
                            &sequence,
                            &sources,
                            Samples::none(),
                        )?))
                    }
                } else {
                    Tiles::Skipped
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
                        tiles,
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
            self.abandon();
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
            self.abandon();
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
        let room = self
            .pending
            .as_ref()
            .map_or(0, |pending| self.room(sequence, &pending.header));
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
        if let (Tiles::Queued(sources, tiles), Some(threads)) =
            (&mut pending.tiles, &mut self.threads)
        {
            if threads.admit(sequence, &pending.header, tiles.len() + sz, room)? {
                tiles.reserve((tg_end - tg_start + 1) as usize, sz)?;
            } else {
                let mut frame = Frame::new(&pending.header, sequence, sources, Samples::none())?;
                for (tile_num, tile) in tiles.iter() {
                    frame.decode_tile(&pending.header, sequence, tile_num, tile)?;
                }
                pending.tiles = Tiles::Decoded(Box::new(frame));
            }
        }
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
            match &mut pending.tiles {
                Tiles::Decoded(frame) => {
                    frame.decode_tile(&pending.header, sequence, tile_num, tile)?;
                }
                Tiles::Queued(_, tiles) => tiles.push(tile),
                Tiles::Skipped => {}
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

    /// The end of a frame whose last tile was read: [`Frame::finish`], or a
    /// thread's work, the picture of a shown frame, and [`Parser::wrapup`].
    fn complete(&mut self, pending: Pending, sequence: &SequenceHeader) -> Result<Option<Shown>> {
        let header = pending.header;
        let stored = Arc::new(Stored::frame(sequence, &header));
        let grain = (header.show_frame && self.grains(sequence, &header))
            .then(|| grain(sequence, &header, &stored));
        let shown = grain.as_ref().map_or(&stored, |g| &g.output).clone();
        if self.threads.is_some() {
            self.hand_out(&stored);
            self.hand_out(&shown);
        }
        match pending.tiles {
            Tiles::Skipped => return Ok(self.wrapup(&header, sequence, None)),
            Tiles::Decoded(frame) => {
                let (saved, samples) = frame.finish(&header, sequence)?;
                stored.save(saved);
                stored.finish(Final::frame(samples, None));
                #[cfg(test)]
                if self.in_runs {
                    stored.split(usize::from(sequence.color.subsampling_y));
                }
                if let Some(grain) = grain {
                    grain.run()?;
                }
            }
            Tiles::Queued(sources, tiles) => {
                let output = Arc::clone(&stored);
                self.give(&header, sequence, *sources, tiles, output, grain);
            }
        }
        if header.show_frame {
            self.show(shown, &header.saved(sequence), sequence)?;
        }
        Ok(self.wrapup(&header, sequence, Some(stored)))
    }

    /// The bytes the frames in flight may take beside every frame that is
    /// still held, by a slot, a frame in flight or the caller, with threads:
    /// the budget less those frames, what the frame of `header` leaves, and
    /// the copy a caller makes of a picture before it drops it.
    fn room(&self, sequence: &SequenceHeader, header: &FrameHeader) -> u64 {
        let grain = if header.show_frame && self.grains(sequence, header) {
            Samples::bytes_for(sequence, header)
        } else {
            0
        };
        let own = if header.show_existing_frame {
            Samples::bytes_for(sequence, header)
        } else {
            Stored::frame(sequence, header).bytes() + grain
        };
        let mut held: Vec<Arc<Stored>> = Vec::new();
        let handed = self.handed.iter().filter_map(Weak::upgrade);
        for stored in self.stored.iter().flatten().cloned().chain(handed) {
            if !held.iter().any(|h| Arc::ptr_eq(h, &stored)) {
                held.push(stored);
            }
        }
        let largest = held.iter().map(|s| s.bytes()).fold(own, u64::max);
        held.iter()
            .map(|s| s.bytes())
            .chain([own, largest])
            .fold(self.limits.max_memory_bytes, u64::saturating_sub)
    }

    /// Counts `stored` in [`Parser::room`] for as long as it is held.
    fn hand_out(&mut self, stored: &Arc<Stored>) {
        self.handed.retain(|s| s.strong_count() > 0);
        self.handed.push(Arc::downgrade(stored));
    }

    /// Gives the threads a frame to decode into `output`.
    fn give(
        &mut self,
        header: &FrameHeader,
        sequence: &SequenceHeader,
        sources: Sources,
        tiles: QueuedTiles,
        output: Arc<Stored>,
        grain: Option<Grain>,
    ) {
        let task = FrameTask {
            sequence: *sequence,
            header: *header,
            sources,
            tiles,
            output,
        };
        if let Some(threads) = &mut self.threads {
            threads.frame(task, grain);
        }
    }

    /// Ends the frame whose tile groups did not all arrive. The threads
    /// decode the tiles that did, whose errors one thread has returned.
    fn abandon(&mut self) {
        if let (Some(pending), Some(sequence)) = (self.pending.take(), self.sequence)
            && let Tiles::Queued(sources, tiles) = pending.tiles
            && !tiles.is_empty()
        {
            let output = Arc::new(Stored::new(0));
            self.give(&pending.header, &sequence, *sources, tiles, output, None);
        }
    }

    /// Whether a frame shown with `header` gets film grain.
    fn grains(&self, sequence: &SequenceHeader, header: &FrameHeader) -> bool {
        self.film_grain && sequence.film_grain_params_present && header.film_grain.apply_grain
    }

    /// Sets [`Parser::picture`] to `stored`, a frame of the size and format
    /// `slot` holds.
    fn show(
        &mut self,
        stored: Arc<Stored>,
        slot: &RefSlot,
        sequence: &SequenceHeader,
    ) -> Result<()> {
        let decoded = self
            .threads
            .as_ref()
            .map(|threads| (Arc::clone(threads.order()), threads.given()));
        let picture = Picture::new(
            stored,
            decoded,
            slot.upscaled_width as usize,
            slot.frame_height as usize,
            (slot.subsampling_x, slot.subsampling_y),
            sequence.color.num_planes(),
            slot.bit_depth,
        );
        if self.threads.is_none() {
            picture.wait()?;
        }
        self.picture = Some(picture);
        Ok(())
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
            let Tiles::Decoded(frame) = &mut pending.tiles else {
                return Err(Error::Invalid("a frame whose tiles are not decoded"));
            };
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
        let own = self.picture.as_ref().map(Picture::stored).filter(|shown| {
            !self
                .stored
                .iter()
                .flatten()
                .any(|stored| Arc::ptr_eq(stored, shown))
        });
        self.retained_bytes()
            .saturating_add(own.map_or(0, |shown| shown.bytes()))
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
        if let Some(source) = &stored {
            let shown = if self.grains(sequence, header) {
                let grain = grain(sequence, header, source);
                self.limits
                    .check_memory(self.retained_bytes().saturating_add(grain.output.bytes()))?;
                let output = Arc::clone(&grain.output);
                let room = self.room(sequence, header);
                if let Some(threads) = &mut self.threads {
                    threads.grain(grain, room)?;
                    self.hand_out(&output);
                } else {
                    grain.run()?;
                }
                output
            } else {
                Arc::clone(source)
            };
            self.show(shown, &slot, sequence)?;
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

/// The most bytes a frame of `header` holds while it is decoded: its block
/// state, CDFs, motion field (7.9) and loaded segment ids, and its samples
/// with the upscaled frame (7.16) and the rows the in-loop filters buffer,
/// or with the copy of a shown frame that film grain is added to (7.18.3).
pub(crate) fn frame_bytes(sequence: &SequenceHeader, header: &FrameHeader) -> u64 {
    let samples = Samples::bytes_for(sequence, header);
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
        .saturating_add(filter_bytes(sequence, header).max(grain))
        .saturating_add(blocks)
        .saturating_add(motion_field)
        .saturating_add(segment_ids)
        .saturating_add(size_of::<Cdfs>() as u64)
}

/// The copy of the frame `source` with the film grain of `header`, which the
/// output process (7.18) gives out, since the reference slots keep the
/// samples without it.
fn grain(sequence: &SequenceHeader, header: &FrameHeader, source: &Arc<Stored>) -> Grain {
    Grain {
        sequence: *sequence,
        header: *header,
        source: Arc::clone(source),
        output: Arc::new(Stored::new(Samples::bytes_for(sequence, header))),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE};
    use crate::tile::at;

    /// `SegmentIds` at the end of a frame (7.4), decided at every position
    /// alone. A block whose segment is predicted has the smallest
    /// `PrevSegmentIds` it covers.
    pub(super) fn segment_ids_one_by_one(
        header: &FrameHeader,
        blocks: &FrameBlocks,
        refs: &FrameReferences,
    ) -> Vec<u8> {
        let seg = &header.segmentation;
        let (rows, cols) = blocks.mi_dims();
        let positions = (0..rows).flat_map(|r| (0..cols).map(move |c| (r, c)));
        let previous = |row: usize, col: usize| at(&refs.prev_segment_ids, row * cols + col);
        let ids = positions.map(|(row, col)| {
            let mi = blocks.mi(row, col);
            if !seg.enabled || seg.update_map {
                return mi.segment_id;
            }
            // Blocks are at multiples of their own size.
            let size = usize::from(mi.mi_size);
            let high = usize::from(at(&NUM_4X4_BLOCKS_HIGH, size));
            let wide = usize::from(at(&NUM_4X4_BLOCKS_WIDE, size));
            let (top, left) = (row - row % high, col - col % wide);
            let covered = (top..rows.min(top + high))
                .flat_map(|r| (left..cols.min(left + wide)).map(move |c| (r, c)));
            let smallest = covered.map(|(r, c)| previous(r, c)).min();
            assert_eq!(Some(mi.segment_id), smallest, "at ({row}, {col})");
            previous(row, col)
        });
        ids.collect()
    }

    /// `load_previous_segment_ids( )` (7.21): the ids the primary reference
    /// frame saved, when it has the frame's size and segmentation is on.
    pub(super) fn assert_previous_segment_ids(
        header: &FrameHeader,
        sources: &Sources,
        loaded: &[u8],
    ) -> Result<()> {
        let (rows, cols) = (header.size.mi_rows, header.size.mi_cols);
        let zeros = vec![0; rows as usize * cols as usize];
        let ids = match &sources.primary {
            Some(p) if (p.slot.mi_rows, p.slot.mi_cols) == (rows, cols) => {
                p.stored.saved()?.segment_ids.clone()
            }
            _ => Vec::new(),
        };
        if header.segmentation.enabled {
            let ids = if ids.is_empty() { &zeros } else { &ids };
            assert_segment_ids(loaded, ids);
        }
        Ok(())
    }

    /// `saved` stands for `ids` when it is equal or, for zeros, empty.
    pub(super) fn assert_segment_ids(saved: &[u8], ids: &[u8]) {
        if saved.is_empty() {
            assert!(ids.iter().all(|&id| id == 0));
        } else {
            assert_eq!(saved, ids);
        }
    }
}
