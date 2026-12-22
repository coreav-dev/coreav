//! Metadata OBUs (sections 5.8 and 6.7).

use crate::bits::BitReader;
use crate::error::Result;

/// A metadata OBU's content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metadata {
    /// `METADATA_TYPE_HDR_CLL`: `max_cll` and `max_fall`.
    HdrCll {
        /// `max_cll`.
        max_cll: u16,
        /// `max_fall`.
        max_fall: u16,
    },
    /// `METADATA_TYPE_HDR_MDCV`.
    HdrMdcv {
        /// `primary_chromaticity_x` and `_y` of the three primaries.
        primaries: [(u16, u16); 3],
        /// `white_point_chromaticity_x` and `_y`.
        white_point: (u16, u16),
        /// `luminance_max`.
        luminance_max: u32,
        /// `luminance_min`.
        luminance_min: u32,
    },
    /// `METADATA_TYPE_SCALABILITY`: `scalability_mode_idc`.
    Scalability {
        /// `scalability_mode_idc`.
        scalability_mode_idc: u8,
    },
    /// `METADATA_TYPE_ITUT_T35`: the country code; the payload is not read.
    ItutT35 {
        /// `itu_t_t35_country_code`.
        country_code: u8,
    },
    /// `METADATA_TYPE_TIMECODE`: `n_frames` and the time.
    Timecode {
        /// `n_frames`.
        n_frames: u16,
        /// `hours_value`, `minutes_value` and `seconds_value`, 0 when absent.
        time: (u8, u8, u8),
    },
    /// Any other `metadata_type`, whose OBU is ignored.
    Other(u32),
}

impl Metadata {
    /// `metadata_obu()` (5.8.1) and its trailing bits. The payload of an
    /// ITU-T T.35 or unknown type is not read.
    pub(crate) fn parse(r: &mut BitReader) -> Result<Metadata> {
        let (metadata_type, _) = r.leb128("metadata_type")?;
        let metadata = match metadata_type {
            1 => Metadata::HdrCll {
                max_cll: r.f(16, "max_cll")? as u16,
                max_fall: r.f(16, "max_fall")? as u16,
            },
            2 => {
                let mut primaries = [(0, 0); 3];
                for (i, p) in primaries.iter_mut().enumerate() {
                    *p = (
                        r.f(16, ("primary_chromaticity_x", i))? as u16,
                        r.f(16, ("primary_chromaticity_y", i))? as u16,
                    );
                }
                Metadata::HdrMdcv {
                    primaries,
                    white_point: (
                        r.f(16, "white_point_chromaticity_x")? as u16,
                        r.f(16, "white_point_chromaticity_y")? as u16,
                    ),
                    luminance_max: r.f(32, "luminance_max")?,
                    luminance_min: r.f(32, "luminance_min")?,
                }
            }
            3 => {
                let scalability_mode_idc = r.f(8, "scalability_mode_idc")? as u8;
                if scalability_mode_idc == 14 {
                    scalability_structure(r)?;
                }
                Metadata::Scalability {
                    scalability_mode_idc,
                }
            }
            4 => {
                let country_code = r.f(8, "itu_t_t35_country_code")? as u8;
                if country_code == 0xFF {
                    r.f(8, "itu_t_t35_country_code_extension_byte")?;
                }
                Metadata::ItutT35 { country_code }
            }
            5 => timecode(r)?,
            other => return Ok(Metadata::Other(other as u32)),
        };
        if !matches!(metadata, Metadata::ItutT35 { .. }) {
            r.trailing_bits()?;
        }
        Ok(metadata)
    }
}

/// `scalability_structure()` (5.8.5), read and dropped.
fn scalability_structure(r: &mut BitReader) -> Result<()> {
    let layers = r.f(2, "spatial_layers_cnt_minus_1")? as usize + 1;
    let dimensions = r.flag("spatial_layer_dimensions_present_flag")?;
    let description = r.flag("spatial_layer_description_present_flag")?;
    let temporal = r.flag("temporal_group_description_present_flag")?;
    r.f(3, "scalability_structure_reserved_3bits")?;
    if dimensions {
        for i in 0..layers {
            r.f(16, ("spatial_layer_max_width", i))?;
            r.f(16, ("spatial_layer_max_height", i))?;
        }
    }
    if description {
        for i in 0..layers {
            r.f(8, ("spatial_layer_ref_id", i))?;
        }
    }
    if temporal {
        let size = r.f(8, "temporal_group_size")? as usize;
        for i in 0..size {
            r.f(3, ("temporal_group_temporal_id", i))?;
            r.f(1, ("temporal_group_temporal_switching_up_point_flag", i))?;
            r.f(1, ("temporal_group_spatial_switching_up_point_flag", i))?;
            let refs = r.f(3, ("temporal_group_ref_cnt", i))? as usize;
            for j in 0..refs {
                r.f(8, ("temporal_group_ref_pic_diff", i, j))?;
            }
        }
    }
    Ok(())
}

/// `metadata_timecode()` (5.8.7).
fn timecode(r: &mut BitReader) -> Result<Metadata> {
    r.f(5, "counting_type")?;
    let full_timestamp_flag = r.flag("full_timestamp_flag")?;
    r.f(1, "discontinuity_flag")?;
    r.f(1, "cnt_dropped_flag")?;
    let n_frames = r.f(9, "n_frames")? as u16;
    let (mut hours, mut minutes, mut seconds) = (0, 0, 0);
    if full_timestamp_flag {
        seconds = r.f(6, "seconds_value")? as u8;
        minutes = r.f(6, "minutes_value")? as u8;
        hours = r.f(5, "hours_value")? as u8;
    } else if r.flag("seconds_flag")? {
        seconds = r.f(6, "seconds_value")? as u8;
        if r.flag("minutes_flag")? {
            minutes = r.f(6, "minutes_value")? as u8;
            if r.flag("hours_flag")? {
                hours = r.f(5, "hours_value")? as u8;
            }
        }
    }
    let time_offset_length = r.f(5, "time_offset_length")?;
    if time_offset_length > 0 {
        r.f(time_offset_length, "time_offset_value")?;
    }
    Ok(Metadata::Timecode {
        n_frames,
        time: (hours, minutes, seconds),
    })
}
