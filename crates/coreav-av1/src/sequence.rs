//! The sequence header OBU (sections 5.5 and 6.4).

use crate::bits::BitReader;
use crate::error::{Error, Result};

/// `SELECT_SCREEN_CONTENT_TOOLS` and `SELECT_INTEGER_MV`.
pub const SELECT: u8 = 2;

/// `timing_info()` (5.5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimingInfo {
    /// `num_units_in_display_tick`.
    pub num_units_in_display_tick: u32,
    /// `time_scale`.
    pub time_scale: u32,
    /// `num_ticks_per_picture_minus_1` when `equal_picture_interval` is 1.
    pub num_ticks_per_picture_minus_1: Option<u32>,
}

/// `decoder_model_info()` (5.5.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderModelInfo {
    /// `buffer_delay_length_minus_1`.
    pub buffer_delay_length_minus_1: u8,
    /// `num_units_in_decoding_tick`.
    pub num_units_in_decoding_tick: u32,
    /// `buffer_removal_time_length_minus_1`.
    pub buffer_removal_time_length_minus_1: u8,
    /// `frame_presentation_time_length_minus_1`.
    pub frame_presentation_time_length_minus_1: u8,
}

/// One operating point of the sequence header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OperatingPoint {
    /// `operating_point_idc[ i ]`: bit k for temporal layer k, bit 8 + j
    /// for spatial layer j; 0 for every layer.
    pub idc: u16,
    /// `seq_level_idx[ i ]`.
    pub seq_level_idx: u8,
    /// `seq_tier[ i ]`.
    pub seq_tier: u8,
    /// `decoder_model_present_for_this_op[ i ]`.
    pub decoder_model_present: bool,
    /// `decoder_buffer_delay[ i ]`, `encoder_buffer_delay[ i ]` and
    /// `low_delay_mode_flag[ i ]` when a decoder model is present.
    pub operating_parameters: Option<(u32, u32, bool)>,
    /// `initial_display_delay_minus_1[ i ]` when present.
    pub initial_display_delay_minus_1: Option<u8>,
}

/// `color_config()` (5.5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorConfig {
    /// `BitDepth`: 8, 10 or 12.
    pub bit_depth: u8,
    /// `mono_chrome`.
    pub mono_chrome: bool,
    /// `color_primaries`.
    pub color_primaries: u8,
    /// `transfer_characteristics`.
    pub transfer_characteristics: u8,
    /// `matrix_coefficients`.
    pub matrix_coefficients: u8,
    /// `color_range`: 1 for full range.
    pub color_range: bool,
    /// `subsampling_x`.
    pub subsampling_x: bool,
    /// `subsampling_y`.
    pub subsampling_y: bool,
    /// `chroma_sample_position`.
    pub chroma_sample_position: u8,
    /// `separate_uv_delta_q`.
    pub separate_uv_delta_q: bool,
}

impl ColorConfig {
    /// `NumPlanes`.
    pub fn num_planes(&self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }
}

/// A sequence header (`sequence_header_obu()`, 5.5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    /// `seq_profile`: 0 (Main), 1 (High) or 2 (Professional).
    pub seq_profile: u8,
    /// `still_picture`.
    pub still_picture: bool,
    /// `reduced_still_picture_header`.
    pub reduced_still_picture_header: bool,
    /// `timing_info()` when `timing_info_present_flag` is 1.
    pub timing_info: Option<TimingInfo>,
    /// `decoder_model_info()` when `decoder_model_info_present_flag` is 1.
    pub decoder_model_info: Option<DecoderModelInfo>,
    /// `initial_display_delay_present_flag`.
    pub initial_display_delay_present_flag: bool,
    /// `operating_points_cnt_minus_1 + 1` operating points.
    pub operating_points: [OperatingPoint; 32],
    /// `operating_points_cnt_minus_1`.
    pub operating_points_cnt_minus_1: u8,
    /// `frame_width_bits_minus_1`.
    pub frame_width_bits_minus_1: u8,
    /// `frame_height_bits_minus_1`.
    pub frame_height_bits_minus_1: u8,
    /// `max_frame_width_minus_1`.
    pub max_frame_width_minus_1: u32,
    /// `max_frame_height_minus_1`.
    pub max_frame_height_minus_1: u32,
    /// `delta_frame_id_length_minus_2` and
    /// `additional_frame_id_length_minus_1` when
    /// `frame_id_numbers_present_flag` is 1.
    pub frame_id_numbers: Option<(u8, u8)>,
    /// `use_128x128_superblock`.
    pub use_128x128_superblock: bool,
    /// `enable_filter_intra`.
    pub enable_filter_intra: bool,
    /// `enable_intra_edge_filter`.
    pub enable_intra_edge_filter: bool,
    /// `enable_interintra_compound`.
    pub enable_interintra_compound: bool,
    /// `enable_masked_compound`.
    pub enable_masked_compound: bool,
    /// `enable_warped_motion`.
    pub enable_warped_motion: bool,
    /// `enable_dual_filter`.
    pub enable_dual_filter: bool,
    /// `enable_order_hint`.
    pub enable_order_hint: bool,
    /// `enable_jnt_comp`.
    pub enable_jnt_comp: bool,
    /// `enable_ref_frame_mvs`.
    pub enable_ref_frame_mvs: bool,
    /// `seq_force_screen_content_tools`: 0, 1 or [`SELECT`].
    pub seq_force_screen_content_tools: u8,
    /// `seq_force_integer_mv`: 0, 1 or [`SELECT`].
    pub seq_force_integer_mv: u8,
    /// `OrderHintBits`: 0 to 8.
    pub order_hint_bits: u8,
    /// `enable_superres`.
    pub enable_superres: bool,
    /// `enable_cdef`.
    pub enable_cdef: bool,
    /// `enable_restoration`.
    pub enable_restoration: bool,
    /// `color_config()`.
    pub color: ColorConfig,
    /// `film_grain_params_present`.
    pub film_grain_params_present: bool,
}

impl SequenceHeader {
    /// `idLen` when frame ids are present.
    pub(crate) fn id_len(&self) -> Option<u32> {
        self.frame_id_numbers
            .map(|(delta, additional)| u32::from(additional) + u32::from(delta) + 3)
    }

    /// Equal apart from `operating_parameters_info()`, which may differ
    /// between the copies of one coded video sequence's header (7.5).
    pub(crate) fn same_sequence(&self, other: &SequenceHeader) -> bool {
        let strip = |h: &SequenceHeader| {
            let mut h = *h;
            for op in &mut h.operating_points {
                op.operating_parameters = None;
            }
            h
        };
        strip(self) == strip(other)
    }

    pub(crate) fn parse(r: &mut BitReader) -> Result<SequenceHeader> {
        let seq_profile = r.f(3, "seq_profile")? as u8;
        if seq_profile > 2 {
            return Err(Error::Invalid("seq_profile above 2"));
        }
        let still_picture = r.flag("still_picture")?;
        let reduced_still_picture_header = r.flag("reduced_still_picture_header")?;
        if reduced_still_picture_header && !still_picture {
            return Err(Error::Invalid(
                "reduced_still_picture_header without still_picture",
            ));
        }
        let mut operating_points = [OperatingPoint::default(); 32];
        let mut timing_info = None;
        let mut decoder_model_info = None;
        let mut initial_display_delay_present_flag = false;
        let mut operating_points_cnt_minus_1 = 0;
        if reduced_still_picture_header {
            operating_points[0].seq_level_idx = r.f(5, ("seq_level_idx", 0))? as u8;
        } else {
            if r.flag("timing_info_present_flag")? {
                let num_units_in_display_tick = r.f(32, "num_units_in_display_tick")?;
                let time_scale = r.f(32, "time_scale")?;
                let num_ticks_per_picture_minus_1 = if r.flag("equal_picture_interval")? {
                    Some(r.uvlc("num_ticks_per_picture_minus_1")?)
                } else {
                    None
                };
                timing_info = Some(TimingInfo {
                    num_units_in_display_tick,
                    time_scale,
                    num_ticks_per_picture_minus_1,
                });
                if r.flag("decoder_model_info_present_flag")? {
                    decoder_model_info = Some(DecoderModelInfo {
                        buffer_delay_length_minus_1: r.f(5, "buffer_delay_length_minus_1")? as u8,
                        num_units_in_decoding_tick: r.f(32, "num_units_in_decoding_tick")?,
                        buffer_removal_time_length_minus_1: r
                            .f(5, "buffer_removal_time_length_minus_1")?
                            as u8,
                        frame_presentation_time_length_minus_1: r
                            .f(5, "frame_presentation_time_length_minus_1")?
                            as u8,
                    });
                }
            }
            initial_display_delay_present_flag = r.flag("initial_display_delay_present_flag")?;
            operating_points_cnt_minus_1 = r.f(5, "operating_points_cnt_minus_1")? as u8;
            for i in 0..=usize::from(operating_points_cnt_minus_1) {
                let mut op = OperatingPoint {
                    idc: r.f(12, ("operating_point_idc", i))? as u16,
                    seq_level_idx: r.f(5, ("seq_level_idx", i))? as u8,
                    ..OperatingPoint::default()
                };
                if op.seq_level_idx > 7 {
                    op.seq_tier = r.f(1, ("seq_tier", i))? as u8;
                }
                if let Some(model) = decoder_model_info {
                    op.decoder_model_present = r.flag(("decoder_model_present_for_this_op", i))?;
                    if op.decoder_model_present {
                        let n = u32::from(model.buffer_delay_length_minus_1) + 1;
                        op.operating_parameters = Some((
                            r.f(n, ("decoder_buffer_delay", i))?,
                            r.f(n, ("encoder_buffer_delay", i))?,
                            r.flag(("low_delay_mode_flag", i))?,
                        ));
                    }
                }
                if initial_display_delay_present_flag
                    && r.flag(("initial_display_delay_present_for_this_op", i))?
                {
                    op.initial_display_delay_minus_1 =
                        Some(r.f(4, ("initial_display_delay_minus_1", i))? as u8);
                }
                if let Some(earlier) = operating_points.get(..i) {
                    if earlier.iter().any(|e| e.idc == op.idc) {
                        return Err(Error::Invalid(
                            "two operating points share operating_point_idc",
                        ));
                    }
                }
                if let Some(slot) = operating_points.get_mut(i) {
                    *slot = op;
                }
            }
        }
        let frame_width_bits_minus_1 = r.f(4, "frame_width_bits_minus_1")? as u8;
        let frame_height_bits_minus_1 = r.f(4, "frame_height_bits_minus_1")? as u8;
        let max_frame_width_minus_1 = r.f(
            u32::from(frame_width_bits_minus_1) + 1,
            "max_frame_width_minus_1",
        )?;
        let max_frame_height_minus_1 = r.f(
            u32::from(frame_height_bits_minus_1) + 1,
            "max_frame_height_minus_1",
        )?;
        let mut frame_id_numbers = None;
        if !reduced_still_picture_header && r.flag("frame_id_numbers_present_flag")? {
            let delta = r.f(4, "delta_frame_id_length_minus_2")? as u8;
            let additional = r.f(3, "additional_frame_id_length_minus_1")? as u8;
            if u32::from(additional) + u32::from(delta) + 3 > 16 {
                return Err(Error::Invalid("idLen above 16"));
            }
            frame_id_numbers = Some((delta, additional));
        }
        let use_128x128_superblock = r.flag("use_128x128_superblock")?;
        let enable_filter_intra = r.flag("enable_filter_intra")?;
        let enable_intra_edge_filter = r.flag("enable_intra_edge_filter")?;
        let mut h = SequenceHeader {
            seq_profile,
            still_picture,
            reduced_still_picture_header,
            timing_info,
            decoder_model_info,
            initial_display_delay_present_flag,
            operating_points,
            operating_points_cnt_minus_1,
            frame_width_bits_minus_1,
            frame_height_bits_minus_1,
            max_frame_width_minus_1,
            max_frame_height_minus_1,
            frame_id_numbers,
            use_128x128_superblock,
            enable_filter_intra,
            enable_intra_edge_filter,
            enable_interintra_compound: false,
            enable_masked_compound: false,
            enable_warped_motion: false,
            enable_dual_filter: false,
            enable_order_hint: false,
            enable_jnt_comp: false,
            enable_ref_frame_mvs: false,
            seq_force_screen_content_tools: SELECT,
            seq_force_integer_mv: SELECT,
            order_hint_bits: 0,
            enable_superres: false,
            enable_cdef: false,
            enable_restoration: false,
            color: ColorConfig {
                bit_depth: 8,
                mono_chrome: false,
                color_primaries: 2,
                transfer_characteristics: 2,
                matrix_coefficients: 2,
                color_range: false,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: 0,
                separate_uv_delta_q: false,
            },
            film_grain_params_present: false,
        };
        if !reduced_still_picture_header {
            h.enable_interintra_compound = r.flag("enable_interintra_compound")?;
            h.enable_masked_compound = r.flag("enable_masked_compound")?;
            h.enable_warped_motion = r.flag("enable_warped_motion")?;
            h.enable_dual_filter = r.flag("enable_dual_filter")?;
            h.enable_order_hint = r.flag("enable_order_hint")?;
            if h.enable_order_hint {
                h.enable_jnt_comp = r.flag("enable_jnt_comp")?;
                h.enable_ref_frame_mvs = r.flag("enable_ref_frame_mvs")?;
            }
            h.seq_force_screen_content_tools = if r.flag("seq_choose_screen_content_tools")? {
                SELECT
            } else {
                r.f(1, "seq_force_screen_content_tools")? as u8
            };
            h.seq_force_integer_mv = if h.seq_force_screen_content_tools > 0 {
                if r.flag("seq_choose_integer_mv")? {
                    SELECT
                } else {
                    r.f(1, "seq_force_integer_mv")? as u8
                }
            } else {
                SELECT
            };
            if h.enable_order_hint {
                h.order_hint_bits = r.f(3, "order_hint_bits_minus_1")? as u8 + 1;
            }
        }
        h.enable_superres = r.flag("enable_superres")?;
        h.enable_cdef = r.flag("enable_cdef")?;
        h.enable_restoration = r.flag("enable_restoration")?;
        h.color = color_config(r, seq_profile)?;
        h.film_grain_params_present = r.flag("film_grain_params_present")?;
        Ok(h)
    }
}

/// `color_config()` (5.5.2).
fn color_config(r: &mut BitReader, seq_profile: u8) -> Result<ColorConfig> {
    let high_bitdepth = r.flag("high_bitdepth")?;
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        if r.flag("twelve_bit")? { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let mono_chrome = seq_profile != 1 && r.flag("mono_chrome")?;
    let mut c = ColorConfig {
        bit_depth,
        mono_chrome,
        color_primaries: 2,
        transfer_characteristics: 2,
        matrix_coefficients: 2,
        color_range: false,
        subsampling_x: true,
        subsampling_y: true,
        chroma_sample_position: 0,
        separate_uv_delta_q: false,
    };
    if r.flag("color_description_present_flag")? {
        c.color_primaries = r.f(8, "color_primaries")? as u8;
        c.transfer_characteristics = r.f(8, "transfer_characteristics")? as u8;
        c.matrix_coefficients = r.f(8, "matrix_coefficients")? as u8;
    }
    if mono_chrome {
        c.color_range = r.flag("color_range")?;
        return Ok(c);
    }
    if c.color_primaries == 1 && c.transfer_characteristics == 13 && c.matrix_coefficients == 0 {
        c.color_range = true;
        c.subsampling_x = false;
        c.subsampling_y = false;
    } else {
        c.color_range = r.flag("color_range")?;
        match seq_profile {
            0 => {}
            1 => {
                c.subsampling_x = false;
                c.subsampling_y = false;
            }
            _ if bit_depth == 12 => {
                c.subsampling_x = r.flag("subsampling_x")?;
                c.subsampling_y = c.subsampling_x && r.flag("subsampling_y")?;
            }
            _ => c.subsampling_y = false,
        }
        if c.subsampling_x && c.subsampling_y {
            c.chroma_sample_position = r.f(2, "chroma_sample_position")? as u8;
        }
    }
    c.separate_uv_delta_q = r.flag("separate_uv_delta_q")?;
    Ok(c)
}
