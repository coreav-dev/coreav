//! The reference frame slots: the header state that the reference frame
//! update process (7.20) saves and later frame headers read, and the
//! frame it saves with it, which later frames predict from.

use std::sync::Arc;

use crate::cdf::Cdfs;
use crate::frame::{FilmGrain, FrameHeader, FrameType};
use crate::mfmv::MotionField;
use crate::recon::Samples;
use crate::tables::REF_SCALE_SHIFT;

/// `NUM_REF_FRAMES`.
pub const NUM_REF_FRAMES: usize = 8;

/// The identity global motion parameters.
pub(crate) const IDENTITY_GM: [[i32; 6]; 8] = {
    let one = [0, 0, 1 << 16, 0, 0, 1 << 16];
    [one; 8]
};

/// `loop_filter_ref_deltas` after `setup_past_independence`.
pub(crate) const DEFAULT_REF_DELTAS: [i8; 8] = [1, 0, 0, 0, -1, 0, -1, -1];

/// One reference slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefSlot {
    pub(crate) valid: bool,
    pub(crate) frame_id: u32,
    pub(crate) upscaled_width: u32,
    pub(crate) frame_width: u32,
    pub(crate) frame_height: u32,
    pub(crate) render_width: u32,
    pub(crate) render_height: u32,
    pub(crate) mi_cols: u32,
    pub(crate) mi_rows: u32,
    pub(crate) frame_type: FrameType,
    /// `showable_frame`, cleared once a key frame is shown by
    /// `show_existing_frame`, which may show it at most once (6.8.2).
    pub(crate) showable: bool,
    pub(crate) subsampling_x: bool,
    pub(crate) subsampling_y: bool,
    pub(crate) bit_depth: u8,
    pub(crate) order_hint: u32,
    pub(crate) saved_order_hints: [u32; 8],
    pub(crate) gm_params: [[i32; 6]; 8],
    pub(crate) loop_filter_ref_deltas: [i8; 8],
    pub(crate) loop_filter_mode_deltas: [i8; 2],
    pub(crate) feature_enabled: [[bool; 8]; 8],
    pub(crate) feature_data: [[i16; 8]; 8],
    pub(crate) film_grain: FilmGrain,
}

impl RefSlot {
    pub(crate) const EMPTY: RefSlot = RefSlot {
        valid: false,
        frame_id: 0,
        upscaled_width: 0,
        frame_width: 0,
        frame_height: 0,
        render_width: 0,
        render_height: 0,
        mi_cols: 0,
        mi_rows: 0,
        frame_type: FrameType::Key,
        showable: false,
        subsampling_x: false,
        subsampling_y: false,
        bit_depth: 0,
        order_hint: 0,
        saved_order_hints: [0; 8],
        gm_params: IDENTITY_GM,
        loop_filter_ref_deltas: DEFAULT_REF_DELTAS,
        loop_filter_mode_deltas: [0; 2],
        feature_enabled: [[false; 8]; 8],
        feature_data: [[0; 8]; 8],
        film_grain: FilmGrain::NONE,
    };
}

/// The eight slots.
pub(crate) type RefSlots = [RefSlot; NUM_REF_FRAMES];

/// What the reference frame update process (7.20) saves of a decoded frame
/// beside its slot's header state, shared by every slot it refreshes.
#[derive(Debug)]
pub(crate) struct Stored {
    /// `FrameStore`: the frame's samples after every in-loop process.
    pub(crate) samples: Arc<Samples>,
    /// The CDF arrays `save_cdfs` saves, counts included.
    pub(crate) cdfs: Box<Cdfs>,
    /// `SavedRefFrames` and `SavedMvs` at the odd rows and columns, the
    /// only ones the decoding process reads: entry `y8 * (MiCols >> 1) + x8`
    /// is the 4x4 block at row `2 * y8 + 1` and column `2 * x8 + 1`.
    pub(crate) mvs: Vec<SavedMv>,
    /// `SavedSegmentIds`, `MiRows` rows of `MiCols`.
    pub(crate) segment_ids: Vec<u8>,
}

impl Stored {
    /// The bytes it holds.
    pub(crate) fn bytes(&self) -> u64 {
        let rest =
            size_of::<Cdfs>() + self.mvs.len() * size_of::<SavedMv>() + self.segment_ids.len();
        self.samples.bytes() + rest as u64
    }
}

/// A reference frame of the frame being decoded: the header state and the
/// frame of the slot `ref_frame_idx` names.
#[derive(Clone, Debug)]
pub(crate) struct Reference {
    pub(crate) slot: RefSlot,
    pub(crate) stored: Arc<Stored>,
}

/// What the tiles of a frame read from earlier frames.
#[derive(Debug, Default)]
pub(crate) struct FrameReferences {
    /// The references from `LAST_FRAME` to `ALTREF_FRAME`; none for an
    /// intra frame.
    pub(crate) refs: Vec<Reference>,
    /// `MotionFieldMvs`, when the frame has `use_ref_frame_mvs`.
    pub(crate) motion_field: Option<MotionField>,
    /// `PrevSegmentIds`, `MiRows` rows of `MiCols`; empty where they are
    /// all 0.
    pub(crate) prev_segment_ids: Vec<u8>,
}

impl FrameReferences {
    /// The reference `ref_frame` (`LAST_FRAME` to `ALTREF_FRAME`).
    pub(crate) fn get(&self, ref_frame: i8) -> Option<&Reference> {
        let i = usize::try_from(ref_frame).ok()?.checked_sub(1)?;
        self.refs.get(i)
    }

    /// `is_scaled( refFrame )` (5.11.27).
    pub(crate) fn is_scaled(&self, hdr: &FrameHeader, ref_frame: i8) -> bool {
        let Some(r) = self.get(ref_frame) else {
            return false;
        };
        let size = &hdr.size;
        let (fw, fh) = (u64::from(size.frame_width), u64::from(size.frame_height));
        let x_scale = ((u64::from(r.slot.upscaled_width) << REF_SCALE_SHIFT) + fw / 2) / fw.max(1);
        let y_scale = ((u64::from(r.slot.frame_height) << REF_SCALE_SHIFT) + fh / 2) / fh.max(1);
        let no_scale = 1 << REF_SCALE_SHIFT;
        x_scale != no_scale || y_scale != no_scale
    }
}

/// `MfRefFrames` and `MfMvs` of one 4x4 block (7.19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SavedMv {
    pub(crate) ref_frame: i8,
    pub(crate) mv: [i16; 2],
}
