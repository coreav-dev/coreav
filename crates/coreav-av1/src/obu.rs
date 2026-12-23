//! OBU headers and sizes (sections 5.3 and 6.2).

use crate::bits::BitReader;
use crate::error::{Error, Result};

/// `obu_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObuType {
    /// `OBU_SEQUENCE_HEADER`.
    SequenceHeader,
    /// `OBU_TEMPORAL_DELIMITER`.
    TemporalDelimiter,
    /// `OBU_FRAME_HEADER`.
    FrameHeader,
    /// `OBU_TILE_GROUP`.
    TileGroup,
    /// `OBU_METADATA`.
    Metadata,
    /// `OBU_FRAME`.
    Frame,
    /// `OBU_REDUNDANT_FRAME_HEADER`.
    RedundantFrameHeader,
    /// `OBU_TILE_LIST`.
    TileList,
    /// `OBU_PADDING`.
    Padding,
    /// A reserved value (0 and 9 to 14).
    Reserved(u8),
}

impl ObuType {
    fn from_bits(v: u32) -> ObuType {
        match v {
            1 => ObuType::SequenceHeader,
            2 => ObuType::TemporalDelimiter,
            3 => ObuType::FrameHeader,
            4 => ObuType::TileGroup,
            5 => ObuType::Metadata,
            6 => ObuType::Frame,
            7 => ObuType::RedundantFrameHeader,
            8 => ObuType::TileList,
            15 => ObuType::Padding,
            other => ObuType::Reserved(other as u8),
        }
    }
}

/// `obu_header()` with `obu_size` (5.3.1 to 5.3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObuHeader {
    /// `obu_type`.
    pub obu_type: ObuType,
    /// `temporal_id` and `spatial_id` when `obu_extension_flag` is 1.
    pub extension: Option<(u8, u8)>,
    /// `obu_has_size_field`.
    pub has_size_field: bool,
    /// Bytes of the header and the size field.
    pub header_bytes: usize,
    /// `obu_size`: bytes of the payload.
    pub obu_size: usize,
}

impl ObuHeader {
    /// Bytes of the whole OBU.
    pub fn total_bytes(&self) -> usize {
        self.header_bytes + self.obu_size
    }

    /// Reads the header of the OBU at the start of `data`, which fills
    /// `data` when it has no size field.
    pub fn read(data: &[u8]) -> Result<ObuHeader> {
        Self::parse(&mut BitReader::new(data, None), data.len())
    }

    /// Reads the header of the OBU at the start of `r`'s data, which is
    /// `sz` bytes long when the OBU has no size field.
    pub(crate) fn parse(r: &mut BitReader, sz: usize) -> Result<ObuHeader> {
        if r.f(1, "obu_forbidden_bit")? != 0 {
            return Err(Error::Invalid("obu_forbidden_bit is 1"));
        }
        let obu_type = ObuType::from_bits(r.f(4, "obu_type")?);
        let extension_flag = r.flag("obu_extension_flag")?;
        let has_size_field = r.flag("obu_has_size_field")?;
        r.f(1, "obu_reserved_1bit")?;
        let mut extension = None;
        if extension_flag {
            let temporal_id = r.f(3, "temporal_id")? as u8;
            let spatial_id = r.f(2, "spatial_id")? as u8;
            r.f(3, "extension_header_reserved_3bits")?;
            extension = Some((temporal_id, spatial_id));
        }
        let mut header_bytes = r.position() / 8;
        let obu_size = if has_size_field {
            let (size, bytes) = r.leb128("obu_size")?;
            header_bytes += bytes;
            usize::try_from(size).map_err(|_| Error::Invalid("obu_size"))?
        } else {
            sz.checked_sub(header_bytes)
                .ok_or(Error::Truncated("obu_header"))?
        };
        if sz
            .checked_sub(header_bytes)
            .is_none_or(|rest| obu_size > rest)
        {
            return Err(Error::Truncated("an OBU's payload"));
        }
        Ok(ObuHeader {
            obu_type,
            extension,
            has_size_field,
            header_bytes,
            obu_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Result<ObuHeader> {
        ObuHeader::read(data)
    }

    #[test]
    fn a_sized_temporal_delimiter() {
        let h = parse(&[0x12, 0x00]).unwrap();
        assert_eq!(h.obu_type, ObuType::TemporalDelimiter);
        assert_eq!((h.header_bytes, h.obu_size, h.extension), (2, 0, None));
    }

    #[test]
    fn an_extension_carries_the_layer() {
        let h = parse(&[0x36, 0b0110_1000, 0x01, 0xAA]).unwrap();
        assert_eq!(h.obu_type, ObuType::Frame);
        assert_eq!(h.extension, Some((3, 1)));
        assert_eq!((h.header_bytes, h.obu_size), (3, 1));
    }

    #[test]
    fn without_a_size_field_the_obu_fills_the_data() {
        let h = parse(&[0x30, 1, 2, 3]).unwrap();
        assert_eq!(h.obu_type, ObuType::Frame);
        assert!(!h.has_size_field);
        assert_eq!((h.header_bytes, h.obu_size), (1, 3));
    }

    #[test]
    fn malformed_headers_are_refused() {
        assert!(matches!(parse(&[0x92, 0x00]), Err(Error::Invalid(_))));
        assert!(matches!(
            parse(&[0x32, 0x05, 0x00]),
            Err(Error::Truncated(_))
        ));
        assert!(matches!(parse(&[0x32]), Err(Error::Truncated(_))));
        assert!(matches!(parse(&[0x34]), Err(Error::Truncated(_))));
        assert_eq!(parse(&[0x02, 0x00]).unwrap().obu_type, ObuType::Reserved(0));
    }
}
