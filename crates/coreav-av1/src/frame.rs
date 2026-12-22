//! The uncompressed frame header (sections 5.9 and 6.8) and the
//! processes it invokes: set_frame_refs (7.8), the header parts of the
//! reference frame update and loading processes (7.20, 7.21).

use crate::bits::BitReader;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::refs::{DEFAULT_REF_DELTAS, IDENTITY_GM, NUM_REF_FRAMES, RefSlot, RefSlots};
use crate::sequence::{SELECT, SequenceHeader};

/// `REFS_PER_FRAME`.
pub const REFS_PER_FRAME: usize = 7;
/// `PRIMARY_REF_NONE`.
pub const PRIMARY_REF_NONE: u8 = 7;
/// `MAX_SEGMENTS`.
pub const MAX_SEGMENTS: usize = 8;
/// `SEG_LVL_MAX`.
pub const SEG_LVL_MAX: usize = 8;
/// `MAX_TILE_COLS` and `MAX_TILE_ROWS`.
pub const MAX_TILES_ACROSS: usize = 64;

const SEG_LVL_REF_FRAME: usize = 5;
const MAX_LOOP_FILTER: i32 = 63;
/// `Segmentation_Feature_Bits`, `Segmentation_Feature_Signed` and
/// `Segmentation_Feature_Max` (5.9.14), by feature.
const FEATURES: [(u32, bool, i32); SEG_LVL_MAX] = [
    (8, true, 255),
    (6, true, MAX_LOOP_FILTER),
    (6, true, MAX_LOOP_FILTER),
    (6, true, MAX_LOOP_FILTER),
    (6, true, MAX_LOOP_FILTER),
    (3, false, 7),
    (0, false, 0),
    (0, false, 0),
];
const SUPERRES_NUM: u32 = 8;
const SUPERRES_DENOM_MIN: u32 = 9;
const WARPEDMODEL_PREC_BITS: u32 = 16;
const MAX_TILE_WIDTH: u32 = 4096;
const MAX_TILE_AREA: u32 = 4096 * 2304;
const RESTORATION_TILESIZE_MAX: u16 = 256;

/// `frame_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
    /// `KEY_FRAME`.
    Key,
    /// `INTER_FRAME`.
    Inter,
    /// `INTRA_ONLY_FRAME`.
    IntraOnly,
    /// `SWITCH_FRAME`.
    Switch,
}

impl FrameType {
    fn from_bits(v: u32) -> FrameType {
        match v {
            0 => FrameType::Key,
            1 => FrameType::Inter,
            2 => FrameType::IntraOnly,
            _ => FrameType::Switch,
        }
    }

    /// `FrameIsIntra`.
    pub fn is_intra(self) -> bool {
        matches!(self, FrameType::Key | FrameType::IntraOnly)
    }
}

/// The frame's sizes (5.9.5 to 5.9.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameSize {
    /// `FrameWidth`: the coded width, before superres upscaling.
    pub frame_width: u32,
    /// `FrameHeight`.
    pub frame_height: u32,
    /// `UpscaledWidth`.
    pub upscaled_width: u32,
    /// `RenderWidth`.
    pub render_width: u32,
    /// `RenderHeight`.
    pub render_height: u32,
    /// `use_superres`.
    pub use_superres: bool,
    /// `SuperresDenom`.
    pub superres_denom: u32,
    /// `MiCols`.
    pub mi_cols: u32,
    /// `MiRows`.
    pub mi_rows: u32,
}

/// `tile_info()` (5.9.15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileInfo {
    /// `TileCols`.
    pub tile_cols: u32,
    /// `TileRows`.
    pub tile_rows: u32,
    /// `TileColsLog2`.
    pub tile_cols_log2: u32,
    /// `TileRowsLog2`.
    pub tile_rows_log2: u32,
    /// `MiColStarts`: `tile_cols + 1` entries.
    pub mi_col_starts: [u32; MAX_TILES_ACROSS + 1],
    /// `MiRowStarts`: `tile_rows + 1` entries.
    pub mi_row_starts: [u32; MAX_TILES_ACROSS + 1],
    /// `context_update_tile_id`.
    pub context_update_tile_id: u32,
    /// `TileSizeBytes`.
    pub tile_size_bytes: u32,
}

impl TileInfo {
    /// `NumTiles`.
    pub fn num_tiles(&self) -> u32 {
        self.tile_cols * self.tile_rows
    }
}

/// `quantization_params()` (5.9.12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quantization {
    /// `base_q_idx`.
    pub base_q_idx: u8,
    /// `DeltaQYDc`.
    pub delta_q_y_dc: i8,
    /// `DeltaQUDc`.
    pub delta_q_u_dc: i8,
    /// `DeltaQUAc`.
    pub delta_q_u_ac: i8,
    /// `DeltaQVDc`.
    pub delta_q_v_dc: i8,
    /// `DeltaQVAc`.
    pub delta_q_v_ac: i8,
    /// `using_qmatrix`.
    pub using_qmatrix: bool,
    /// `qm_y`, `qm_u` and `qm_v`.
    pub qm: [u8; 3],
}

/// `segmentation_params()` (5.9.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segmentation {
    /// `segmentation_enabled`.
    pub enabled: bool,
    /// `segmentation_update_map`.
    pub update_map: bool,
    /// `segmentation_temporal_update`.
    pub temporal_update: bool,
    /// `segmentation_update_data`.
    pub update_data: bool,
    /// `FeatureEnabled`.
    pub feature_enabled: [[bool; SEG_LVL_MAX]; MAX_SEGMENTS],
    /// `FeatureData`.
    pub feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
    /// `SegIdPreSkip`.
    pub seg_id_pre_skip: bool,
    /// `LastActiveSegId`.
    pub last_active_seg_id: u8,
}

/// `loop_filter_params()` (5.9.11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopFilter {
    /// `loop_filter_level`.
    pub level: [u8; 4],
    /// `loop_filter_sharpness`.
    pub sharpness: u8,
    /// `loop_filter_delta_enabled`.
    pub delta_enabled: bool,
    /// `loop_filter_ref_deltas`.
    pub ref_deltas: [i8; 8],
    /// `loop_filter_mode_deltas`.
    pub mode_deltas: [i8; 2],
}

/// `cdef_params()` (5.9.19).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cdef {
    /// `CdefDamping`.
    pub damping: u8,
    /// `cdef_bits`.
    pub bits: u8,
    /// `cdef_y_pri_strength`.
    pub y_pri_strength: [u8; 8],
    /// `cdef_y_sec_strength`, 3 read as 4.
    pub y_sec_strength: [u8; 8],
    /// `cdef_uv_pri_strength`.
    pub uv_pri_strength: [u8; 8],
    /// `cdef_uv_sec_strength`, 3 read as 4.
    pub uv_sec_strength: [u8; 8],
}

/// `FrameRestorationType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestorationType {
    /// `RESTORE_NONE`.
    #[default]
    None,
    /// `RESTORE_WIENER`.
    Wiener,
    /// `RESTORE_SGRPROJ`.
    Sgrproj,
    /// `RESTORE_SWITCHABLE`.
    Switchable,
}

/// `lr_params()` (5.9.20).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopRestoration {
    /// `FrameRestorationType` per plane.
    pub types: [RestorationType; 3],
    /// `LoopRestorationSize` per plane, when `UsesLr`.
    pub sizes: [u16; 3],
}

/// `TxMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TxMode {
    /// `ONLY_4X4`.
    #[default]
    Only4x4,
    /// `TX_MODE_LARGEST`.
    Largest,
    /// `TX_MODE_SELECT`.
    Select,
}

/// `film_grain_params()` (5.9.30): every syntax element it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilmGrain {
    /// `apply_grain`.
    pub apply_grain: bool,
    /// `grain_seed`.
    pub grain_seed: u16,
    /// `update_grain`.
    pub update_grain: bool,
    /// `film_grain_params_ref_idx`.
    pub film_grain_params_ref_idx: u8,
    /// `num_y_points`, at most 14.
    pub num_y_points: u8,
    /// `point_y_value`.
    pub point_y_value: [u8; 14],
    /// `point_y_scaling`.
    pub point_y_scaling: [u8; 14],
    /// `chroma_scaling_from_luma`.
    pub chroma_scaling_from_luma: bool,
    /// `num_cb_points`, at most 10.
    pub num_cb_points: u8,
    /// `point_cb_value`.
    pub point_cb_value: [u8; 10],
    /// `point_cb_scaling`.
    pub point_cb_scaling: [u8; 10],
    /// `num_cr_points`, at most 10.
    pub num_cr_points: u8,
    /// `point_cr_value`.
    pub point_cr_value: [u8; 10],
    /// `point_cr_scaling`.
    pub point_cr_scaling: [u8; 10],
    /// `grain_scaling_minus_8`.
    pub grain_scaling_minus_8: u8,
    /// `ar_coeff_lag`.
    pub ar_coeff_lag: u8,
    /// `ar_coeffs_y_plus_128`.
    pub ar_coeffs_y_plus_128: [u8; 24],
    /// `ar_coeffs_cb_plus_128`.
    pub ar_coeffs_cb_plus_128: [u8; 25],
    /// `ar_coeffs_cr_plus_128`.
    pub ar_coeffs_cr_plus_128: [u8; 25],
    /// `ar_coeff_shift_minus_6`.
    pub ar_coeff_shift_minus_6: u8,
    /// `grain_scale_shift`.
    pub grain_scale_shift: u8,
    /// `cb_mult`.
    pub cb_mult: u8,
    /// `cb_luma_mult`.
    pub cb_luma_mult: u8,
    /// `cb_offset`.
    pub cb_offset: u16,
    /// `cr_mult`.
    pub cr_mult: u8,
    /// `cr_luma_mult`.
    pub cr_luma_mult: u8,
    /// `cr_offset`.
    pub cr_offset: u16,
    /// `overlap_flag`.
    pub overlap_flag: bool,
    /// `clip_to_restricted_range`.
    pub clip_to_restricted_range: bool,
}

impl FilmGrain {
    /// Every element 0 (`reset_grain_params()`).
    pub const NONE: FilmGrain = FilmGrain {
        apply_grain: false,
        grain_seed: 0,
        update_grain: false,
        film_grain_params_ref_idx: 0,
        num_y_points: 0,
        point_y_value: [0; 14],
        point_y_scaling: [0; 14],
        chroma_scaling_from_luma: false,
        num_cb_points: 0,
        point_cb_value: [0; 10],
        point_cb_scaling: [0; 10],
        num_cr_points: 0,
        point_cr_value: [0; 10],
        point_cr_scaling: [0; 10],
        grain_scaling_minus_8: 0,
        ar_coeff_lag: 0,
        ar_coeffs_y_plus_128: [0; 24],
        ar_coeffs_cb_plus_128: [0; 25],
        ar_coeffs_cr_plus_128: [0; 25],
        ar_coeff_shift_minus_6: 0,
        grain_scale_shift: 0,
        cb_mult: 0,
        cb_luma_mult: 0,
        cb_offset: 0,
        cr_mult: 0,
        cr_luma_mult: 0,
        cr_offset: 0,
        overlap_flag: false,
        clip_to_restricted_range: false,
    };
}

/// A frame header (`uncompressed_header()`, 5.9.2), with the
/// variables the specification derives from it.
///
/// For `show_existing_frame`, the sizes, frame type and film grain
/// parameters are those of the frame shown, loaded from its slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// `temporal_id` of its OBU.
    pub temporal_id: u8,
    /// `spatial_id` of its OBU.
    pub spatial_id: u8,
    /// `show_existing_frame`.
    pub show_existing_frame: bool,
    /// `frame_to_show_map_idx`.
    pub frame_to_show_map_idx: u8,
    /// `frame_presentation_time`, when present.
    pub frame_presentation_time: Option<u32>,
    /// `frame_type`.
    pub frame_type: FrameType,
    /// `show_frame`.
    pub show_frame: bool,
    /// `showable_frame`.
    pub showable_frame: bool,
    /// `error_resilient_mode`.
    pub error_resilient_mode: bool,
    /// `disable_cdf_update`.
    pub disable_cdf_update: bool,
    /// `allow_screen_content_tools`.
    pub allow_screen_content_tools: bool,
    /// `force_integer_mv`.
    pub force_integer_mv: bool,
    /// `current_frame_id`.
    pub current_frame_id: u32,
    /// `frame_size_override_flag`.
    pub frame_size_override_flag: bool,
    /// `OrderHint`.
    pub order_hint: u32,
    /// `primary_ref_frame`.
    pub primary_ref_frame: u8,
    /// `refresh_frame_flags`.
    pub refresh_frame_flags: u8,
    /// `ref_frame_idx`.
    pub ref_frame_idx: [u8; REFS_PER_FRAME],
    /// The frame's sizes.
    pub size: FrameSize,
    /// `allow_intrabc`.
    pub allow_intrabc: bool,
    /// `allow_high_precision_mv`.
    pub allow_high_precision_mv: bool,
    /// `interpolation_filter`: 0 to 3, or 4 for `SWITCHABLE`.
    pub interpolation_filter: u8,
    /// `is_motion_mode_switchable`.
    pub is_motion_mode_switchable: bool,
    /// `use_ref_frame_mvs`.
    pub use_ref_frame_mvs: bool,
    /// `OrderHints`, indexed by reference frame (`LAST_FRAME` is 1).
    pub order_hints: [u32; 8],
    /// `RefFrameSignBias`, indexed by reference frame.
    pub ref_frame_sign_bias: [bool; 8],
    /// `disable_frame_end_update_cdf`.
    pub disable_frame_end_update_cdf: bool,
    /// `tile_info()`.
    pub tile_info: TileInfo,
    /// `quantization_params()`.
    pub quantization: Quantization,
    /// `segmentation_params()`.
    pub segmentation: Segmentation,
    /// `delta_q_present`.
    pub delta_q_present: bool,
    /// `delta_q_res`.
    pub delta_q_res: u8,
    /// `delta_lf_present`.
    pub delta_lf_present: bool,
    /// `delta_lf_res`.
    pub delta_lf_res: u8,
    /// `delta_lf_multi`.
    pub delta_lf_multi: bool,
    /// `CodedLossless`.
    pub coded_lossless: bool,
    /// `AllLossless`.
    pub all_lossless: bool,
    /// `LosslessArray`.
    pub lossless_array: [bool; MAX_SEGMENTS],
    /// `SegQMLevel`, when `using_qmatrix`.
    pub seg_qm_level: [[u8; MAX_SEGMENTS]; 3],
    /// `loop_filter_params()`.
    pub loop_filter: LoopFilter,
    /// `cdef_params()`.
    pub cdef: Cdef,
    /// `lr_params()`.
    pub loop_restoration: LoopRestoration,
    /// `TxMode`.
    pub tx_mode: TxMode,
    /// `reference_select`.
    pub reference_select: bool,
    /// `skip_mode_present`.
    pub skip_mode_present: bool,
    /// `SkipModeFrame`, when `skip_mode_present`.
    pub skip_mode_frame: [u8; 2],
    /// `allow_warped_motion`.
    pub allow_warped_motion: bool,
    /// `reduced_tx_set`.
    pub reduced_tx_set: bool,
    /// `GmType` by reference frame: 0 identity, 1 translation,
    /// 2 rotation and zoom, 3 affine.
    pub gm_type: [u8; 8],
    /// `gm_params` by reference frame.
    pub gm_params: [[i32; 6]; 8],
    /// `film_grain_params()`.
    pub film_grain: FilmGrain,
}

/// What the header reader needs beyond the bits.
pub(crate) struct Context<'s> {
    pub(crate) sequence: &'s SequenceHeader,
    pub(crate) limits: &'s Limits,
    pub(crate) temporal_id: u8,
    pub(crate) spatial_id: u8,
    /// `PrevFrameID`, unset for the first frame of a sequence.
    pub(crate) prev_frame_id: Option<u32>,
}

fn get_relative_dist(seq: &SequenceHeader, a: u32, b: u32) -> i32 {
    if !seq.enable_order_hint {
        return 0;
    }
    let bits = u32::from(seq.order_hint_bits);
    let diff = a.wrapping_sub(b);
    let m = 1u32 << (bits - 1);
    ((diff & (m - 1)) as i32) - ((diff & m) as i32)
}

fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0;
    while (u64::from(blk_size) << k) < u64::from(target) {
        k += 1;
    }
    k
}

impl FrameHeader {
    /// `uncompressed_header()`. `refs` is updated with what the
    /// header itself changes (`RefValid`, `RefOrderHint`), never
    /// with the reference frame update process.
    pub(crate) fn parse(
        r: &mut BitReader,
        cx: &Context,
        refs: &mut RefSlots,
    ) -> Result<FrameHeader> {
        let seq = cx.sequence;
        let id_len = seq.id_len();
        let all_frames = 0xFFu8;
        let mut h = FrameHeader {
            temporal_id: cx.temporal_id,
            spatial_id: cx.spatial_id,
            show_existing_frame: false,
            frame_to_show_map_idx: 0,
            frame_presentation_time: None,
            frame_type: FrameType::Key,
            show_frame: true,
            showable_frame: false,
            error_resilient_mode: true,
            disable_cdf_update: false,
            allow_screen_content_tools: false,
            force_integer_mv: false,
            current_frame_id: 0,
            frame_size_override_flag: false,
            order_hint: 0,
            primary_ref_frame: PRIMARY_REF_NONE,
            refresh_frame_flags: all_frames,
            ref_frame_idx: [0; REFS_PER_FRAME],
            size: FrameSize::default(),
            allow_intrabc: false,
            allow_high_precision_mv: false,
            interpolation_filter: 0,
            is_motion_mode_switchable: false,
            use_ref_frame_mvs: false,
            order_hints: [0; 8],
            ref_frame_sign_bias: [false; 8],
            disable_frame_end_update_cdf: true,
            tile_info: TileInfo {
                tile_cols: 1,
                tile_rows: 1,
                tile_cols_log2: 0,
                tile_rows_log2: 0,
                mi_col_starts: [0; MAX_TILES_ACROSS + 1],
                mi_row_starts: [0; MAX_TILES_ACROSS + 1],
                context_update_tile_id: 0,
                tile_size_bytes: 4,
            },
            quantization: Quantization::default(),
            segmentation: Segmentation::default(),
            delta_q_present: false,
            delta_q_res: 0,
            delta_lf_present: false,
            delta_lf_res: 0,
            delta_lf_multi: false,
            coded_lossless: false,
            all_lossless: false,
            lossless_array: [false; MAX_SEGMENTS],
            seg_qm_level: [[0; MAX_SEGMENTS]; 3],
            loop_filter: LoopFilter::default(),
            cdef: Cdef::default(),
            loop_restoration: LoopRestoration::default(),
            tx_mode: TxMode::Only4x4,
            reference_select: false,
            skip_mode_present: false,
            skip_mode_frame: [0; 2],
            allow_warped_motion: false,
            reduced_tx_set: false,
            gm_type: [0; 8],
            gm_params: IDENTITY_GM,
            film_grain: FilmGrain::NONE,
        };
        if !seq.reduced_still_picture_header {
            h.show_existing_frame = r.flag("show_existing_frame")?;
            if h.show_existing_frame {
                h.frame_to_show_map_idx = r.f(3, "frame_to_show_map_idx")? as u8;
                h.frame_presentation_time = temporal_point_info(r, seq)?;
                h.refresh_frame_flags = 0;
                let display_frame_id = match id_len {
                    Some(id_len) => Some(r.f(id_len, "display_frame_id")?),
                    None => None,
                };
                let slot = slot(refs, h.frame_to_show_map_idx);
                if !slot.valid {
                    return Err(Error::Invalid("show_existing_frame names an empty slot"));
                }
                if display_frame_id.is_some_and(|id| id != slot.frame_id) {
                    return Err(Error::Invalid(
                        "display_frame_id differs from the shown frame's id",
                    ));
                }
                if !slot.showable {
                    return Err(Error::Invalid(
                        "show_existing_frame names a frame that is not showable",
                    ));
                }
                h.frame_type = slot.frame_type;
                if h.frame_type == FrameType::Key {
                    h.refresh_frame_flags = all_frames;
                }
                if seq.film_grain_params_present {
                    h.film_grain = slot.film_grain;
                }
                h.load(&slot);
                return Ok(h);
            }
            h.frame_type = FrameType::from_bits(r.f(2, "frame_type")?);
            h.show_frame = r.flag("show_frame")?;
            if h.show_frame {
                h.frame_presentation_time = temporal_point_info(r, seq)?;
                h.showable_frame = h.frame_type != FrameType::Key;
            } else {
                h.showable_frame = r.flag("showable_frame")?;
            }
            h.error_resilient_mode = if h.frame_type == FrameType::Switch
                || (h.frame_type == FrameType::Key && h.show_frame)
            {
                true
            } else {
                r.flag("error_resilient_mode")?
            };
        }
        let intra = h.frame_type.is_intra();
        if h.frame_type == FrameType::Key && h.show_frame {
            for slot in refs.iter_mut() {
                slot.valid = false;
                slot.order_hint = 0;
            }
        }
        h.disable_cdf_update = r.flag("disable_cdf_update")?;
        h.allow_screen_content_tools = if seq.seq_force_screen_content_tools == SELECT {
            r.flag("allow_screen_content_tools")?
        } else {
            seq.seq_force_screen_content_tools == 1
        };
        if h.allow_screen_content_tools {
            h.force_integer_mv = if seq.seq_force_integer_mv == SELECT {
                r.flag("force_integer_mv")?
            } else {
                seq.seq_force_integer_mv == 1
            };
        }
        if intra {
            h.force_integer_mv = true;
        }
        if let (Some(id_len), Some((delta_minus_2, _))) = (id_len, seq.frame_id_numbers) {
            h.current_frame_id = r.f(id_len, "current_frame_id")?;
            if let (false, Some(prev)) = (
                h.frame_type == FrameType::Key && h.show_frame,
                cx.prev_frame_id,
            ) {
                let diff = (h.current_frame_id + (1 << id_len) - prev) & ((1 << id_len) - 1);
                if diff == 0 || diff >= 1 << (id_len - 1) {
                    return Err(Error::Invalid(
                        "current_frame_id does not follow PrevFrameID",
                    ));
                }
            }
            mark_ref_frames(
                refs,
                h.current_frame_id,
                id_len,
                u32::from(delta_minus_2) + 2,
            );
        }
        h.frame_size_override_flag = if h.frame_type == FrameType::Switch {
            true
        } else if seq.reduced_still_picture_header {
            false
        } else {
            r.flag("frame_size_override_flag")?
        };
        h.order_hint = r.f(u32::from(seq.order_hint_bits), "order_hint")?;
        h.primary_ref_frame = if intra || h.error_resilient_mode {
            PRIMARY_REF_NONE
        } else {
            r.f(3, "primary_ref_frame")? as u8
        };
        if let Some(model) = seq.decoder_model_info {
            if r.flag("buffer_removal_time_present_flag")? {
                let count = usize::from(seq.operating_points_cnt_minus_1) + 1;
                for (op_num, op) in seq.operating_points.iter().take(count).enumerate() {
                    if op.decoder_model_present {
                        let in_temporal = (op.idc >> h.temporal_id) & 1 == 1;
                        let in_spatial = (op.idc >> (h.spatial_id + 8)) & 1 == 1;
                        if op.idc == 0 || (in_temporal && in_spatial) {
                            let n = u32::from(model.buffer_removal_time_length_minus_1) + 1;
                            r.f(n, ("buffer_removal_time", op_num))?;
                        }
                    }
                }
            }
        }
        h.refresh_frame_flags = if h.frame_type == FrameType::Switch
            || (h.frame_type == FrameType::Key && h.show_frame)
        {
            all_frames
        } else {
            r.f(8, "refresh_frame_flags")? as u8
        };
        if h.frame_type == FrameType::IntraOnly && h.refresh_frame_flags == 0xFF {
            return Err(Error::Invalid("an intra-only frame refreshes every slot"));
        }
        if (!intra || h.refresh_frame_flags != all_frames)
            && h.error_resilient_mode
            && seq.enable_order_hint
        {
            for (i, slot) in refs.iter_mut().enumerate() {
                let hint = r.f(u32::from(seq.order_hint_bits), ("ref_order_hint", i))?;
                if hint != slot.order_hint {
                    slot.valid = false;
                }
            }
        }
        if intra {
            h.frame_size(r, cx)?;
            h.render_size(r)?;
            if h.allow_screen_content_tools && h.size.upscaled_width == h.size.frame_width {
                h.allow_intrabc = r.flag("allow_intrabc")?;
            }
        } else {
            let short_signaling = seq.enable_order_hint && r.flag("frame_refs_short_signaling")?;
            if short_signaling {
                let last = r.f(3, "last_frame_idx")? as u8;
                let gold = r.f(3, "gold_frame_idx")? as u8;
                h.ref_frame_idx = set_frame_refs(seq, refs, h.order_hint, last, gold);
            }
            for (i, idx) in h.ref_frame_idx.iter_mut().enumerate() {
                if !short_signaling {
                    *idx = r.f(3, ("ref_frame_idx", i))? as u8;
                }
                if let (Some(id_len), Some((delta_minus_2, _))) = (id_len, seq.frame_id_numbers) {
                    let delta =
                        r.f(u32::from(delta_minus_2) + 2, ("delta_frame_id_minus_1", i))? + 1;
                    let expected =
                        (h.current_frame_id + (1 << id_len) - delta) & ((1 << id_len) - 1);
                    if expected != slot(refs, *idx).frame_id {
                        return Err(Error::Invalid(
                            "a reference's frame id differs from expectedFrameId",
                        ));
                    }
                }
            }
            for &idx in &h.ref_frame_idx {
                let slot = slot(refs, idx);
                if !slot.valid {
                    return Err(Error::Invalid(
                        "ref_frame_idx names a slot with no valid frame",
                    ));
                }
                if slot.bit_depth != seq.color.bit_depth
                    || slot.subsampling_x != seq.color.subsampling_x
                    || slot.subsampling_y != seq.color.subsampling_y
                {
                    return Err(Error::Invalid("a reference frame of another format"));
                }
            }
            if h.frame_size_override_flag && !h.error_resilient_mode {
                h.frame_size_with_refs(r, cx, refs)?;
            } else {
                h.frame_size(r, cx)?;
                h.render_size(r)?;
            }
            for &idx in &h.ref_frame_idx {
                let slot = slot(refs, idx);
                let (w, hh) = (
                    u64::from(h.size.frame_width),
                    u64::from(h.size.frame_height),
                );
                let (rw, rh) = (u64::from(slot.upscaled_width), u64::from(slot.frame_height));
                if 2 * w < rw || 2 * hh < rh || w > 16 * rw || hh > 16 * rh {
                    return Err(Error::Invalid("a reference frame of an unscalable size"));
                }
            }
            h.allow_high_precision_mv = !h.force_integer_mv && r.flag("allow_high_precision_mv")?;
            h.interpolation_filter = if r.flag("is_filter_switchable")? {
                4
            } else {
                r.f(2, "interpolation_filter")? as u8
            };
            h.is_motion_mode_switchable = r.flag("is_motion_mode_switchable")?;
            h.use_ref_frame_mvs = !h.error_resilient_mode
                && seq.enable_ref_frame_mvs
                && r.flag("use_ref_frame_mvs")?;
            let targets = h
                .order_hints
                .iter_mut()
                .zip(h.ref_frame_sign_bias.iter_mut())
                .skip(1);
            for ((order_hint, sign_bias), &idx) in targets.zip(&h.ref_frame_idx) {
                *order_hint = slot(refs, idx).order_hint;
                *sign_bias = get_relative_dist(seq, *order_hint, h.order_hint) > 0;
            }
        }
        h.disable_frame_end_update_cdf = seq.reduced_still_picture_header
            || h.disable_cdf_update
            || r.flag("disable_frame_end_update_cdf")?;
        let previous = if h.primary_ref_frame == PRIMARY_REF_NONE {
            None
        } else {
            let idx = h
                .ref_frame_idx
                .get(usize::from(h.primary_ref_frame))
                .copied();
            Some(slot(refs, idx.unwrap_or(NUM_REF_FRAMES as u8)))
        };
        let prev_gm_params = previous.map_or(IDENTITY_GM, |p| p.gm_params);
        match previous {
            Some(p) => {
                h.loop_filter.ref_deltas = p.loop_filter_ref_deltas;
                h.loop_filter.mode_deltas = p.loop_filter_mode_deltas;
                h.segmentation.feature_enabled = p.feature_enabled;
                h.segmentation.feature_data = p.feature_data;
            }
            None => {
                h.loop_filter.delta_enabled = true;
                h.loop_filter.ref_deltas = DEFAULT_REF_DELTAS;
            }
        }
        h.tile_info(r, seq)?;
        h.quantization_params(r, seq)?;
        h.segmentation_params(r)?;
        if h.quantization.base_q_idx > 0 {
            h.delta_q_present = r.flag("delta_q_present")?;
        }
        if h.delta_q_present {
            h.delta_q_res = r.f(2, "delta_q_res")? as u8;
            if !h.allow_intrabc {
                h.delta_lf_present = r.flag("delta_lf_present")?;
            }
            if h.delta_lf_present {
                h.delta_lf_res = r.f(2, "delta_lf_res")? as u8;
                h.delta_lf_multi = r.flag("delta_lf_multi")?;
            }
        }
        h.lossless();
        h.loop_filter_params(r, seq)?;
        h.cdef_params(r, seq)?;
        h.lr_params(r, seq)?;
        h.tx_mode = if h.coded_lossless {
            TxMode::Only4x4
        } else if r.flag("tx_mode_select")? {
            TxMode::Select
        } else {
            TxMode::Largest
        };
        if !intra {
            h.reference_select = r.flag("reference_select")?;
        }
        h.skip_mode_params(r, seq, refs)?;
        h.allow_warped_motion = !intra
            && !h.error_resilient_mode
            && seq.enable_warped_motion
            && r.flag("allow_warped_motion")?;
        h.reduced_tx_set = r.flag("reduced_tx_set")?;
        h.global_motion_params(r, &prev_gm_params)?;
        h.film_grain_params(r, seq, refs)?;
        Ok(h)
    }

    /// The frame-size part of the reference frame loading process (7.21).
    fn load(&mut self, slot: &RefSlot) {
        self.current_frame_id = slot.frame_id;
        self.size = FrameSize {
            frame_width: slot.frame_width,
            frame_height: slot.frame_height,
            upscaled_width: slot.upscaled_width,
            render_width: slot.render_width,
            render_height: slot.render_height,
            use_superres: slot.frame_width != slot.upscaled_width,
            superres_denom: 8,
            mi_cols: slot.mi_cols,
            mi_rows: slot.mi_rows,
        };
        self.order_hint = slot.order_hint;
        self.order_hints = slot.saved_order_hints;
        self.gm_params = slot.gm_params;
        self.loop_filter.ref_deltas = slot.loop_filter_ref_deltas;
        self.loop_filter.mode_deltas = slot.loop_filter_mode_deltas;
        self.segmentation.feature_enabled = slot.feature_enabled;
        self.segmentation.feature_data = slot.feature_data;
    }

    /// What the reference frame update process (7.20) saves in a slot.
    pub(crate) fn saved(&self, seq: &SequenceHeader) -> RefSlot {
        RefSlot {
            valid: true,
            frame_id: self.current_frame_id,
            upscaled_width: self.size.upscaled_width,
            frame_width: self.size.frame_width,
            frame_height: self.size.frame_height,
            render_width: self.size.render_width,
            render_height: self.size.render_height,
            mi_cols: self.size.mi_cols,
            mi_rows: self.size.mi_rows,
            frame_type: self.frame_type,
            showable: self.showable_frame,
            subsampling_x: seq.color.subsampling_x,
            subsampling_y: seq.color.subsampling_y,
            bit_depth: seq.color.bit_depth,
            order_hint: self.order_hint,
            saved_order_hints: self.order_hints,
            gm_params: self.gm_params,
            loop_filter_ref_deltas: self.loop_filter.ref_deltas,
            loop_filter_mode_deltas: self.loop_filter.mode_deltas,
            feature_enabled: self.segmentation.feature_enabled,
            feature_data: self.segmentation.feature_data,
            film_grain: if seq.film_grain_params_present {
                self.film_grain
            } else {
                FilmGrain::NONE
            },
        }
    }

    /// `frame_size()` (5.9.5).
    fn frame_size(&mut self, r: &mut BitReader, cx: &Context) -> Result<()> {
        let seq = cx.sequence;
        let (width, height) = if self.frame_size_override_flag {
            let w = r.f(
                u32::from(seq.frame_width_bits_minus_1) + 1,
                "frame_width_minus_1",
            )?;
            let h = r.f(
                u32::from(seq.frame_height_bits_minus_1) + 1,
                "frame_height_minus_1",
            )?;
            if w > seq.max_frame_width_minus_1 || h > seq.max_frame_height_minus_1 {
                return Err(Error::Invalid("a frame larger than the sequence's maximum"));
            }
            (w + 1, h + 1)
        } else {
            (
                seq.max_frame_width_minus_1 + 1,
                seq.max_frame_height_minus_1 + 1,
            )
        };
        self.size.frame_width = width;
        self.size.frame_height = height;
        self.superres_params(r, cx)
    }

    /// `superres_params()` (5.9.8) and `compute_image_size()` (5.9.9).
    fn superres_params(&mut self, r: &mut BitReader, cx: &Context) -> Result<()> {
        let s = &mut self.size;
        s.use_superres = cx.sequence.enable_superres && r.flag("use_superres")?;
        s.superres_denom = if s.use_superres {
            r.f(3, "coded_denom")? + SUPERRES_DENOM_MIN
        } else {
            SUPERRES_NUM
        };
        s.upscaled_width = s.frame_width;
        s.frame_width = (u64::from(s.upscaled_width) * u64::from(SUPERRES_NUM)
            + u64::from(s.superres_denom / 2))
        .checked_div(u64::from(s.superres_denom))
        .unwrap_or(0) as u32;
        cx.limits.check_size(s.upscaled_width, s.frame_height)?;
        s.mi_cols = 2 * ((s.frame_width + 7) >> 3);
        s.mi_rows = 2 * ((s.frame_height + 7) >> 3);
        Ok(())
    }

    /// `render_size()` (5.9.6).
    fn render_size(&mut self, r: &mut BitReader) -> Result<()> {
        if r.flag("render_and_frame_size_different")? {
            self.size.render_width = r.f(16, "render_width_minus_1")? + 1;
            self.size.render_height = r.f(16, "render_height_minus_1")? + 1;
        } else {
            self.size.render_width = self.size.upscaled_width;
            self.size.render_height = self.size.frame_height;
        }
        Ok(())
    }

    /// `frame_size_with_refs()` (5.9.7).
    fn frame_size_with_refs(
        &mut self,
        r: &mut BitReader,
        cx: &Context,
        refs: &RefSlots,
    ) -> Result<()> {
        for (i, &idx) in self.ref_frame_idx.iter().enumerate() {
            if r.flag(("found_ref", i))? {
                let slot = slot(refs, idx);
                self.size.frame_width = slot.upscaled_width;
                self.size.frame_height = slot.frame_height;
                self.size.render_width = slot.render_width;
                self.size.render_height = slot.render_height;
                return self.superres_params(r, cx);
            }
        }
        self.frame_size(r, cx)?;
        self.render_size(r)
    }

    /// `tile_info()` (5.9.15).
    fn tile_info(&mut self, r: &mut BitReader, seq: &SequenceHeader) -> Result<()> {
        let (mi_cols, mi_rows) = (self.size.mi_cols, self.size.mi_rows);
        let sb_shift = if seq.use_128x128_superblock { 5 } else { 4 };
        let sb_cols = (mi_cols + (1 << sb_shift) - 1) >> sb_shift;
        let sb_rows = (mi_rows + (1 << sb_shift) - 1) >> sb_shift;
        let sb_size = sb_shift + 2;
        let max_tile_width_sb = MAX_TILE_WIDTH >> sb_size;
        let mut max_tile_area_sb = MAX_TILE_AREA >> (2 * sb_size);
        let max_across = MAX_TILES_ACROSS as u32;
        let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
        let max_log2_tile_cols = tile_log2(1, sb_cols.min(max_across));
        let max_log2_tile_rows = tile_log2(1, sb_rows.min(max_across));
        let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
        let t = &mut self.tile_info;
        if r.flag("uniform_tile_spacing_flag")? {
            t.tile_cols_log2 = min_log2_tile_cols;
            while t.tile_cols_log2 < max_log2_tile_cols {
                if !r.flag("increment_tile_cols_log2")? {
                    break;
                }
                t.tile_cols_log2 += 1;
            }
            t.tile_cols = uniform_starts(
                &mut t.mi_col_starts,
                sb_cols,
                t.tile_cols_log2,
                sb_shift,
                mi_cols,
            )?;
            let min_log2_tile_rows = min_log2_tiles.saturating_sub(t.tile_cols_log2);
            t.tile_rows_log2 = min_log2_tile_rows;
            while t.tile_rows_log2 < max_log2_tile_rows {
                if !r.flag("increment_tile_rows_log2")? {
                    break;
                }
                t.tile_rows_log2 += 1;
            }
            t.tile_rows = uniform_starts(
                &mut t.mi_row_starts,
                sb_rows,
                t.tile_rows_log2,
                sb_shift,
                mi_rows,
            )?;
        } else {
            let mut widest_tile_sb = 0;
            let mut start_sb = 0;
            let mut i = 0;
            while start_sb < sb_cols {
                let slot = t
                    .mi_col_starts
                    .get_mut(i)
                    .filter(|_| i < MAX_TILES_ACROSS)
                    .ok_or(Error::Invalid("more than 64 tile columns"))?;
                *slot = start_sb << sb_shift;
                let max_width = (sb_cols - start_sb).min(max_tile_width_sb);
                let size_sb = r.ns(max_width, ("width_in_sbs_minus_1", i))? + 1;
                widest_tile_sb = widest_tile_sb.max(size_sb);
                start_sb += size_sb;
                i += 1;
            }
            if let Some(end) = t.mi_col_starts.get_mut(i) {
                *end = mi_cols;
            }
            t.tile_cols = i as u32;
            t.tile_cols_log2 = tile_log2(1, t.tile_cols);
            max_tile_area_sb = if min_log2_tiles > 0 {
                (sb_rows * sb_cols) >> (min_log2_tiles + 1)
            } else {
                sb_rows * sb_cols
            };
            let max_tile_height_sb = (max_tile_area_sb / widest_tile_sb).max(1);
            start_sb = 0;
            i = 0;
            while start_sb < sb_rows {
                let slot = t
                    .mi_row_starts
                    .get_mut(i)
                    .filter(|_| i < MAX_TILES_ACROSS)
                    .ok_or(Error::Invalid("more than 64 tile rows"))?;
                *slot = start_sb << sb_shift;
                let max_height = (sb_rows - start_sb).min(max_tile_height_sb);
                start_sb += r.ns(max_height, ("height_in_sbs_minus_1", i))? + 1;
                i += 1;
            }
            if let Some(end) = t.mi_row_starts.get_mut(i) {
                *end = mi_rows;
            }
            t.tile_rows = i as u32;
            t.tile_rows_log2 = tile_log2(1, t.tile_rows);
        }
        if t.tile_cols_log2 > 0 || t.tile_rows_log2 > 0 {
            t.context_update_tile_id = r.f(
                t.tile_rows_log2 + t.tile_cols_log2,
                "context_update_tile_id",
            )?;
            if t.context_update_tile_id >= t.tile_cols * t.tile_rows {
                return Err(Error::Invalid("context_update_tile_id names no tile"));
            }
            t.tile_size_bytes = r.f(2, "tile_size_bytes_minus_1")? + 1;
        }
        Ok(())
    }

    /// `quantization_params()` (5.9.12).
    fn quantization_params(&mut self, r: &mut BitReader, seq: &SequenceHeader) -> Result<()> {
        let q = &mut self.quantization;
        q.base_q_idx = r.f(8, "base_q_idx")? as u8;
        q.delta_q_y_dc = read_delta_q(r)?;
        if seq.color.num_planes() > 1 {
            let diff_uv_delta = seq.color.separate_uv_delta_q && r.flag("diff_uv_delta")?;
            q.delta_q_u_dc = read_delta_q(r)?;
            q.delta_q_u_ac = read_delta_q(r)?;
            if diff_uv_delta {
                q.delta_q_v_dc = read_delta_q(r)?;
                q.delta_q_v_ac = read_delta_q(r)?;
            } else {
                q.delta_q_v_dc = q.delta_q_u_dc;
                q.delta_q_v_ac = q.delta_q_u_ac;
            }
        }
        q.using_qmatrix = r.flag("using_qmatrix")?;
        if q.using_qmatrix {
            q.qm[0] = r.f(4, "qm_y")? as u8;
            q.qm[1] = r.f(4, "qm_u")? as u8;
            q.qm[2] = if seq.color.separate_uv_delta_q {
                r.f(4, "qm_v")? as u8
            } else {
                q.qm[1]
            };
        }
        Ok(())
    }

    /// `segmentation_params()` (5.9.14).
    fn segmentation_params(&mut self, r: &mut BitReader) -> Result<()> {
        let none = self.primary_ref_frame == PRIMARY_REF_NONE;
        let s = &mut self.segmentation;
        s.enabled = r.flag("segmentation_enabled")?;
        if s.enabled {
            if none {
                s.update_map = true;
                s.temporal_update = false;
                s.update_data = true;
            } else {
                s.update_map = r.flag("segmentation_update_map")?;
                if s.update_map {
                    s.temporal_update = r.flag("segmentation_temporal_update")?;
                }
                s.update_data = r.flag("segmentation_update_data")?;
            }
            if s.update_data {
                let segments = s.feature_enabled.iter_mut().zip(s.feature_data.iter_mut());
                for (i, (enabled_row, data_row)) in segments.enumerate() {
                    let features = enabled_row
                        .iter_mut()
                        .zip(data_row.iter_mut())
                        .zip(FEATURES);
                    for (j, ((enabled, data), (bits, signed, limit))) in features.enumerate() {
                        *enabled = r.flag(("feature_enabled", i, j))?;
                        let mut clipped = 0;
                        if *enabled {
                            clipped = if signed {
                                r.su(1 + bits, ("feature_value", i, j))?
                                    .clamp(-limit, limit)
                            } else {
                                (r.f(bits, ("feature_value", i, j))? as i32).clamp(0, limit)
                            };
                        }
                        *data = clipped as i16;
                    }
                }
            }
        } else {
            s.feature_enabled = [[false; SEG_LVL_MAX]; MAX_SEGMENTS];
            s.feature_data = [[0; SEG_LVL_MAX]; MAX_SEGMENTS];
        }
        s.seg_id_pre_skip = false;
        s.last_active_seg_id = 0;
        for (i, row) in s.feature_enabled.iter().enumerate() {
            for (j, &enabled) in row.iter().enumerate() {
                if enabled {
                    s.last_active_seg_id = i as u8;
                    if j >= SEG_LVL_REF_FRAME {
                        s.seg_id_pre_skip = true;
                    }
                }
            }
        }
        Ok(())
    }

    /// `CodedLossless`, `LosslessArray`, `SegQMLevel` and
    /// `AllLossless` (5.9.2), from `get_qindex( 1, segmentId )`.
    fn lossless(&mut self) {
        let q = self.quantization;
        let s = self.segmentation;
        self.coded_lossless = true;
        let segments = s.feature_enabled.iter().zip(&s.feature_data).enumerate();
        for (segment_id, (enabled, data)) in segments {
            let qindex = if s.enabled && enabled[0] {
                (i32::from(q.base_q_idx) + i32::from(data[0])).clamp(0, 255)
            } else {
                i32::from(q.base_q_idx)
            };
            let lossless = qindex == 0
                && q.delta_q_y_dc == 0
                && q.delta_q_u_ac == 0
                && q.delta_q_u_dc == 0
                && q.delta_q_v_ac == 0
                && q.delta_q_v_dc == 0;
            if let Some(slot) = self.lossless_array.get_mut(segment_id) {
                *slot = lossless;
            }
            if !lossless {
                self.coded_lossless = false;
            }
            if q.using_qmatrix {
                for (levels, qm) in self.seg_qm_level.iter_mut().zip(q.qm) {
                    if let Some(level) = levels.get_mut(segment_id) {
                        *level = if lossless { 15 } else { qm };
                    }
                }
            }
        }
        self.all_lossless =
            self.coded_lossless && self.size.frame_width == self.size.upscaled_width;
    }

    /// `loop_filter_params()` (5.9.11).
    fn loop_filter_params(&mut self, r: &mut BitReader, seq: &SequenceHeader) -> Result<()> {
        let lf = &mut self.loop_filter;
        if self.coded_lossless || self.allow_intrabc {
            lf.level[0] = 0;
            lf.level[1] = 0;
            lf.ref_deltas = DEFAULT_REF_DELTAS;
            lf.mode_deltas = [0; 2];
            return Ok(());
        }
        lf.level[0] = r.f(6, ("loop_filter_level", 0))? as u8;
        lf.level[1] = r.f(6, ("loop_filter_level", 1))? as u8;
        if seq.color.num_planes() > 1 && (lf.level[0] != 0 || lf.level[1] != 0) {
            lf.level[2] = r.f(6, ("loop_filter_level", 2))? as u8;
            lf.level[3] = r.f(6, ("loop_filter_level", 3))? as u8;
        }
        lf.sharpness = r.f(3, "loop_filter_sharpness")? as u8;
        lf.delta_enabled = r.flag("loop_filter_delta_enabled")?;
        if lf.delta_enabled && r.flag("loop_filter_delta_update")? {
            for (i, delta) in lf.ref_deltas.iter_mut().enumerate() {
                if r.flag(("update_ref_delta", i))? {
                    *delta = r.su(7, ("loop_filter_ref_deltas", i))? as i8;
                }
            }
            for (i, delta) in lf.mode_deltas.iter_mut().enumerate() {
                if r.flag(("update_mode_delta", i))? {
                    *delta = r.su(7, ("loop_filter_mode_deltas", i))? as i8;
                }
            }
        }
        Ok(())
    }

    /// `cdef_params()` (5.9.19).
    fn cdef_params(&mut self, r: &mut BitReader, seq: &SequenceHeader) -> Result<()> {
        let c = &mut self.cdef;
        if self.coded_lossless || self.allow_intrabc || !seq.enable_cdef {
            *c = Cdef {
                damping: 3,
                ..Cdef::default()
            };
            return Ok(());
        }
        c.damping = r.f(2, "cdef_damping_minus_3")? as u8 + 3;
        c.bits = r.f(2, "cdef_bits")? as u8;
        let sec = |v: u32| if v == 3 { 4 } else { v as u8 };
        let y = c.y_pri_strength.iter_mut().zip(c.y_sec_strength.iter_mut());
        let uv = c
            .uv_pri_strength
            .iter_mut()
            .zip(c.uv_sec_strength.iter_mut());
        for (i, ((y_pri, y_sec), (uv_pri, uv_sec))) in y.zip(uv).take(1 << c.bits).enumerate() {
            *y_pri = r.f(4, ("cdef_y_pri_strength", i))? as u8;
            *y_sec = sec(r.f(2, ("cdef_y_sec_strength", i))?);
            if seq.color.num_planes() > 1 {
                *uv_pri = r.f(4, ("cdef_uv_pri_strength", i))? as u8;
                *uv_sec = sec(r.f(2, ("cdef_uv_sec_strength", i))?);
            }
        }
        Ok(())
    }

    /// `lr_params()` (5.9.20).
    fn lr_params(&mut self, r: &mut BitReader, seq: &SequenceHeader) -> Result<()> {
        let lr = &mut self.loop_restoration;
        if self.all_lossless || self.allow_intrabc || !seq.enable_restoration {
            *lr = LoopRestoration::default();
            return Ok(());
        }
        let mut uses_lr = false;
        let mut uses_chroma_lr = false;
        for (i, kind) in lr.types.iter_mut().take(seq.color.num_planes()).enumerate() {
            *kind = match r.f(2, ("lr_type", i))? {
                0 => RestorationType::None,
                1 => RestorationType::Switchable,
                2 => RestorationType::Wiener,
                _ => RestorationType::Sgrproj,
            };
            if *kind != RestorationType::None {
                uses_lr = true;
                uses_chroma_lr |= i > 0;
            }
        }
        if uses_lr {
            let mut shift = r.f(1, "lr_unit_shift")?;
            if seq.use_128x128_superblock {
                shift += 1;
            } else if shift == 1 {
                shift += r.f(1, "lr_unit_extra_shift")?;
            }
            let size = RESTORATION_TILESIZE_MAX >> (2 - shift);
            let uv_shift = if seq.color.subsampling_x && seq.color.subsampling_y && uses_chroma_lr {
                r.f(1, "lr_uv_shift")?
            } else {
                0
            };
            lr.sizes = [size, size >> uv_shift, size >> uv_shift];
        }
        Ok(())
    }

    /// `skip_mode_params()` (5.9.22).
    fn skip_mode_params(
        &mut self,
        r: &mut BitReader,
        seq: &SequenceHeader,
        refs: &RefSlots,
    ) -> Result<()> {
        if self.frame_type.is_intra() || !self.reference_select || !seq.enable_order_hint {
            return Ok(());
        }
        let dist = |a: u32, b: u32| get_relative_dist(seq, a, b);
        let hints = self.ref_frame_idx.map(|idx| slot(refs, idx).order_hint);
        let mut forward: Option<(usize, u32)> = None;
        let mut backward: Option<(usize, u32)> = None;
        for (i, &ref_hint) in hints.iter().enumerate() {
            if dist(ref_hint, self.order_hint) < 0 {
                if forward.is_none_or(|(_, f)| dist(ref_hint, f) > 0) {
                    forward = Some((i, ref_hint));
                }
            } else if dist(ref_hint, self.order_hint) > 0
                && backward.is_none_or(|(_, b)| dist(ref_hint, b) < 0)
            {
                backward = Some((i, ref_hint));
            }
        }
        let pair = match (forward, backward) {
            (None, _) => None,
            (Some((f, _)), Some((b, _))) => Some((f, b)),
            (Some((f, forward_hint)), None) => {
                let mut second: Option<(usize, u32)> = None;
                for (i, &ref_hint) in hints.iter().enumerate() {
                    if dist(ref_hint, forward_hint) < 0
                        && second.is_none_or(|(_, s)| dist(ref_hint, s) > 0)
                    {
                        second = Some((i, ref_hint));
                    }
                }
                second.map(|(s, _)| (f, s))
            }
        };
        if let Some((a, b)) = pair {
            self.skip_mode_present = r.flag("skip_mode_present")?;
            self.skip_mode_frame = [1 + a.min(b) as u8, 1 + a.max(b) as u8];
        }
        Ok(())
    }

    /// `global_motion_params()` (5.9.24).
    fn global_motion_params(&mut self, r: &mut BitReader, prev: &[[i32; 6]; 8]) -> Result<()> {
        if self.frame_type.is_intra() {
            return Ok(());
        }
        let refs = self
            .gm_type
            .iter_mut()
            .zip(self.gm_params.iter_mut())
            .zip(prev);
        for (reference, ((gm_type_out, params), prev)) in refs.enumerate().skip(1) {
            let gm_type = if r.flag(("is_global", reference))? {
                if r.flag(("is_rot_zoom", reference))? {
                    2
                } else if r.flag(("is_translation", reference))? {
                    1
                } else {
                    3
                }
            } else {
                0
            };
            *gm_type_out = gm_type;
            let hp = self.allow_high_precision_mv;
            let mut read =
                |idx: usize, prev: i32| read_global_param(r, hp, gm_type, reference, idx, prev);
            if gm_type >= 2 {
                params[2] = read(2, prev[2])?;
                params[3] = read(3, prev[3])?;
                if gm_type == 3 {
                    params[4] = read(4, prev[4])?;
                    params[5] = read(5, prev[5])?;
                } else {
                    params[4] = -params[3];
                    params[5] = params[2];
                }
            }
            if gm_type >= 1 {
                params[0] = read(0, prev[0])?;
                params[1] = read(1, prev[1])?;
            }
        }
        Ok(())
    }
}

/// `read_global_param()` (5.9.25): the new value of `gm_params[ ref ][ idx ]`.
fn read_global_param(
    r: &mut BitReader,
    allow_high_precision_mv: bool,
    gm_type: u8,
    reference: usize,
    idx: usize,
    prev: i32,
) -> Result<i32> {
    let (mut abs_bits, mut prec_bits) = (12u32, 15u32);
    if idx < 2 {
        if gm_type == 1 {
            let hp = u32::from(!allow_high_precision_mv);
            abs_bits = 9 - hp;
            prec_bits = 3 - hp;
        } else {
            abs_bits = 12;
            prec_bits = 6;
        }
    }
    let prec_diff = WARPEDMODEL_PREC_BITS - prec_bits;
    let round: i64 = if idx % 3 == 2 {
        1 << WARPEDMODEL_PREC_BITS
    } else {
        0
    };
    let sub: i64 = if idx % 3 == 2 { 1 << prec_bits } else { 0 };
    let mx: i64 = 1 << abs_bits;
    let rr = (i64::from(prev) >> prec_diff) - sub;
    let low = -mx;
    let high = mx + 1;
    let x = decode_unsigned_subexp_with_ref(r, high - low, rr - low, (reference, idx))?;
    Ok((((x + low) << prec_diff) + round) as i32)
}

impl FrameHeader {
    /// `film_grain_params()` (5.9.30).
    fn film_grain_params(
        &mut self,
        r: &mut BitReader,
        seq: &SequenceHeader,
        refs: &RefSlots,
    ) -> Result<()> {
        self.film_grain = FilmGrain::NONE;
        if !seq.film_grain_params_present || (!self.show_frame && !self.showable_frame) {
            return Ok(());
        }
        let mut g = FilmGrain::NONE;
        g.apply_grain = r.flag("apply_grain")?;
        if !g.apply_grain {
            return Ok(());
        }
        g.grain_seed = r.f(16, "grain_seed")? as u16;
        g.update_grain = self.frame_type != FrameType::Inter || r.flag("update_grain")?;
        if !g.update_grain {
            let idx = r.f(3, "film_grain_params_ref_idx")? as u8;
            if !self.ref_frame_idx.contains(&idx) {
                return Err(Error::Invalid(
                    "film_grain_params_ref_idx is not a reference of the frame",
                ));
            }
            let seed = g.grain_seed;
            g = slot(refs, idx).film_grain;
            g.grain_seed = seed;
            self.film_grain = g;
            return Ok(());
        }
        g.num_y_points = r.f(4, "num_y_points")? as u8;
        if g.num_y_points > 14 {
            return Err(Error::Invalid("num_y_points above 14"));
        }
        let points = g.point_y_value.iter_mut().zip(g.point_y_scaling.iter_mut());
        for (i, (value, scaling)) in points.take(usize::from(g.num_y_points)).enumerate() {
            *value = r.f(8, ("point_y_value", i))? as u8;
            *scaling = r.f(8, ("point_y_scaling", i))? as u8;
        }
        increasing(&g.point_y_value, g.num_y_points)?;
        let color = seq.color;
        g.chroma_scaling_from_luma = !color.mono_chrome && r.flag("chroma_scaling_from_luma")?;
        if !(color.mono_chrome
            || g.chroma_scaling_from_luma
            || (color.subsampling_x && color.subsampling_y && g.num_y_points == 0))
        {
            g.num_cb_points = r.f(4, "num_cb_points")? as u8;
            if g.num_cb_points > 10 {
                return Err(Error::Invalid("num_cb_points above 10"));
            }
            let points = g
                .point_cb_value
                .iter_mut()
                .zip(g.point_cb_scaling.iter_mut());
            for (i, (value, scaling)) in points.take(usize::from(g.num_cb_points)).enumerate() {
                *value = r.f(8, ("point_cb_value", i))? as u8;
                *scaling = r.f(8, ("point_cb_scaling", i))? as u8;
            }
            increasing(&g.point_cb_value, g.num_cb_points)?;
            g.num_cr_points = r.f(4, "num_cr_points")? as u8;
            if g.num_cr_points > 10 {
                return Err(Error::Invalid("num_cr_points above 10"));
            }
            let points = g
                .point_cr_value
                .iter_mut()
                .zip(g.point_cr_scaling.iter_mut());
            for (i, (value, scaling)) in points.take(usize::from(g.num_cr_points)).enumerate() {
                *value = r.f(8, ("point_cr_value", i))? as u8;
                *scaling = r.f(8, ("point_cr_scaling", i))? as u8;
            }
            increasing(&g.point_cr_value, g.num_cr_points)?;
        }
        g.grain_scaling_minus_8 = r.f(2, "grain_scaling_minus_8")? as u8;
        g.ar_coeff_lag = r.f(2, "ar_coeff_lag")? as u8;
        let lag = usize::from(g.ar_coeff_lag);
        let num_pos_luma = 2 * lag * (lag + 1);
        let num_pos_chroma = if g.num_y_points > 0 {
            for (i, coeff) in g
                .ar_coeffs_y_plus_128
                .iter_mut()
                .take(num_pos_luma)
                .enumerate()
            {
                *coeff = r.f(8, ("ar_coeffs_y_plus_128", i))? as u8;
            }
            num_pos_luma + 1
        } else {
            num_pos_luma
        };
        if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
            for (i, coeff) in g
                .ar_coeffs_cb_plus_128
                .iter_mut()
                .take(num_pos_chroma)
                .enumerate()
            {
                *coeff = r.f(8, ("ar_coeffs_cb_plus_128", i))? as u8;
            }
        }
        if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
            for (i, coeff) in g
                .ar_coeffs_cr_plus_128
                .iter_mut()
                .take(num_pos_chroma)
                .enumerate()
            {
                *coeff = r.f(8, ("ar_coeffs_cr_plus_128", i))? as u8;
            }
        }
        g.ar_coeff_shift_minus_6 = r.f(2, "ar_coeff_shift_minus_6")? as u8;
        g.grain_scale_shift = r.f(2, "grain_scale_shift")? as u8;
        if g.num_cb_points > 0 {
            g.cb_mult = r.f(8, "cb_mult")? as u8;
            g.cb_luma_mult = r.f(8, "cb_luma_mult")? as u8;
            g.cb_offset = r.f(9, "cb_offset")? as u16;
        }
        if g.num_cr_points > 0 {
            g.cr_mult = r.f(8, "cr_mult")? as u8;
            g.cr_luma_mult = r.f(8, "cr_luma_mult")? as u8;
            g.cr_offset = r.f(9, "cr_offset")? as u16;
        }
        g.overlap_flag = r.flag("overlap_flag")?;
        g.clip_to_restricted_range = r.flag("clip_to_restricted_range")?;
        self.film_grain = g;
        Ok(())
    }
}

fn increasing(points: &[u8], count: u8) -> Result<()> {
    let points = points.iter().take(usize::from(count));
    if points.clone().zip(points.skip(1)).any(|(a, b)| a >= b) {
        return Err(Error::Invalid("film grain points not in increasing order"));
    }
    Ok(())
}

/// `temporal_point_info()` (5.9.31), when the header holds it.
fn temporal_point_info(r: &mut BitReader, seq: &SequenceHeader) -> Result<Option<u32>> {
    let equal_picture_interval = seq
        .timing_info
        .is_some_and(|t| t.num_ticks_per_picture_minus_1.is_some());
    match seq.decoder_model_info {
        Some(model) if !equal_picture_interval => {
            let n = u32::from(model.frame_presentation_time_length_minus_1) + 1;
            Ok(Some(r.f(n, "frame_presentation_time")?))
        }
        _ => Ok(None),
    }
}

/// `read_delta_q()` (5.9.13).
fn read_delta_q(r: &mut BitReader) -> Result<i8> {
    if r.flag("delta_coded")? {
        Ok(r.su(7, "delta_q")? as i8)
    } else {
        Ok(0)
    }
}

/// The tile starts of a uniform spacing (5.9.15), and the tile count.
fn uniform_starts(
    starts: &mut [u32; MAX_TILES_ACROSS + 1],
    sbs: u32,
    log2: u32,
    sb_shift: u32,
    mis: u32,
) -> Result<u32> {
    let size_sb = (sbs + (1 << log2) - 1) >> log2;
    let mut i = 0;
    let mut start_sb = 0;
    while start_sb < sbs {
        let slot = starts
            .get_mut(i)
            .filter(|_| i < MAX_TILES_ACROSS)
            .ok_or(Error::Invalid("more than 64 tiles across"))?;
        *slot = start_sb << sb_shift;
        i += 1;
        start_sb += size_sb;
    }
    if let Some(end) = starts.get_mut(i) {
        *end = mis;
    }
    Ok(i as u32)
}

/// `mark_ref_frames( idLen )` (5.9.4).
fn mark_ref_frames(refs: &mut RefSlots, current: u32, id_len: u32, diff_len: u32) {
    let diff = 1u32 << diff_len;
    for slot in refs.iter_mut() {
        let id = slot.frame_id;
        if current > diff {
            if id > current || id < current - diff {
                slot.valid = false;
            }
        } else if id > current && id < (1u32 << id_len) + current - diff {
            slot.valid = false;
        }
    }
}

/// The slot `idx` names; a value outside 0..8 names an empty slot.
fn slot(refs: &RefSlots, idx: u8) -> RefSlot {
    refs.get(usize::from(idx))
        .copied()
        .unwrap_or(RefSlot::EMPTY)
}

/// The set frame refs process (7.8).
fn set_frame_refs(
    seq: &SequenceHeader,
    refs: &RefSlots,
    order_hint: u32,
    last: u8,
    gold: u8,
) -> [u8; REFS_PER_FRAME] {
    let cur = 1i32 << (seq.order_hint_bits - 1);
    let shifted = refs.map(|s| cur + get_relative_dist(seq, s.order_hint, order_hint));
    let mut used = [false; NUM_REF_FRAMES];
    for (i, used) in used.iter_mut().enumerate() {
        *used = i == usize::from(last) || i == usize::from(gold);
    }
    // Picks the unused slot whose hint is backward (at or after the current
    // frame) or forward, latest or earliest; on ties the last slot wins for
    // "latest" and the first for "earliest", as the specification's loops do.
    let mut take = |backward: bool, latest: bool| -> Option<u8> {
        let mut best: Option<(usize, i32)> = None;
        for (i, (&hint, &taken)) in shifted.iter().zip(used.iter()).enumerate() {
            if taken || (hint >= cur) != backward {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, b)) if latest => hint >= b,
                Some((_, b)) => hint < b,
            };
            if better {
                best = Some((i, hint));
            }
        }
        let (i, _) = best?;
        if let Some(taken) = used.get_mut(i) {
            *taken = true;
        }
        Some(i as u8)
    };
    let altref = take(true, true);
    let bwdref = take(true, false);
    let altref2 = take(true, false);
    let mut idx = [Some(last), None, None, Some(gold), bwdref, altref2, altref];
    for reference in [1usize, 2, 4, 5, 6] {
        if let Some(entry) = idx.get_mut(reference) {
            if entry.is_none() {
                *entry = take(false, true);
            }
        }
    }
    let mut earliest: Option<(usize, i32)> = None;
    for (i, &hint) in shifted.iter().enumerate() {
        if earliest.is_none_or(|(_, e)| hint < e) {
            earliest = Some((i, hint));
        }
    }
    let fallback = earliest.map_or(0, |(i, _)| i as u8);
    idx.map(|i| i.unwrap_or(fallback))
}

/// `decode_unsigned_subexp_with_ref()` (5.9.27) with `decode_subexp()`
/// (5.9.28) and `inverse_recenter()` (5.9.29).
fn decode_unsigned_subexp_with_ref(
    r: &mut BitReader,
    mx: i64,
    rr: i64,
    (reference, idx): (usize, usize),
) -> Result<i64> {
    let num_syms = mx;
    let mut i = 0u32;
    let mut mk: i64 = 0;
    let k = 3u32;
    let v = loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a: i64 = 1 << b2;
        if num_syms <= mk + 3 * a {
            let n = u32::try_from(num_syms - mk).map_err(|_| Error::Invalid("subexp range"))?;
            break i64::from(r.ns(n, ("subexp_final_bits", reference, idx))?) + mk;
        }
        if r.flag(("subexp_more_bits", reference, idx))? {
            i += 1;
            mk += a;
        } else {
            break i64::from(r.f(b2, ("subexp_bits", reference, idx))?) + mk;
        }
    };
    let inverse_recenter = |r: i64, v: i64| {
        if v > 2 * r {
            v
        } else if v & 1 == 1 {
            r - ((v + 1) >> 1)
        } else {
            r + (v >> 1)
        }
    };
    Ok(if (rr << 1) <= mx {
        inverse_recenter(rr, v)
    } else {
        mx - 1 - inverse_recenter(mx - 1 - rr, v)
    })
}
