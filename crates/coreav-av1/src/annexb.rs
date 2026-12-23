//! The length-delimited bitstream format of Annex B: a bitstream of
//! temporal units, each of frame units, each of OBUs, every one of them
//! preceded by its length in a `leb128()`.

use crate::bits::BitReader;
use crate::error::{Error, Result};

/// The units of one level of the Annex B format, in order: the temporal
/// units of a bitstream (`bitstream( )`), the frame units of a temporal
/// unit (`temporal_unit( sz )`) or the OBUs of a frame unit
/// (`frame_unit( sz )`). Each item is a unit's bytes without its length.
/// A length past the end of the data is an error, after which the
/// iterator ends.
#[derive(Clone, Debug)]
pub struct LengthDelimited<'a> {
    rest: &'a [u8],
    name: &'static str,
}

impl<'a> LengthDelimited<'a> {
    /// The temporal units of a whole Annex B bitstream.
    pub fn temporal_units(bitstream: &'a [u8]) -> Self {
        LengthDelimited {
            rest: bitstream,
            name: "temporal_unit_size",
        }
    }

    /// The frame units of one temporal unit.
    pub fn frame_units(temporal_unit: &'a [u8]) -> Self {
        LengthDelimited {
            rest: temporal_unit,
            name: "frame_unit_size",
        }
    }

    /// The OBUs of one frame unit, each to be read whole with
    /// [`crate::Parser::read_whole_obu`].
    pub fn obus(frame_unit: &'a [u8]) -> Self {
        LengthDelimited {
            rest: frame_unit,
            name: "obu_length",
        }
    }

    /// The OBUs of one temporal unit, across its frame units.
    pub fn temporal_unit_obus(temporal_unit: &'a [u8]) -> impl Iterator<Item = Result<&'a [u8]>> {
        LengthDelimited::frame_units(temporal_unit).flat_map(|frame_unit| {
            let (units, error) = match frame_unit {
                Ok(f) => (Some(LengthDelimited::obus(f)), None),
                Err(e) => (None, Some(Err(e))),
            };
            units.into_iter().flatten().chain(error)
        })
    }
}

impl<'a> Iterator for LengthDelimited<'a> {
    type Item = Result<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let mut r = BitReader::new(self.rest, None);
        let unit = r.leb128(self.name).and_then(|(size, bytes)| {
            let end = usize::try_from(size)
                .ok()
                .and_then(|size| bytes.checked_add(size))
                .ok_or(Error::Truncated(self.name))?;
            self.rest
                .get(bytes..end)
                .map(|unit| (unit, end))
                .ok_or(Error::Truncated(self.name))
        });
        match unit {
            Ok((unit, end)) => {
                self.rest = self.rest.get(end..).unwrap_or_default();
                Some(Ok(unit))
            }
            Err(e) => {
                self.rest = &[];
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(data: &[u8]) -> Vec<Result<&[u8]>> {
        LengthDelimited::frame_units(data).collect()
    }

    #[test]
    fn each_unit_is_the_bytes_its_length_names() {
        let data = [2, 0x12, 0x00, 0, 0x81, 0x00, 0xAA];
        assert_eq!(
            units(&data),
            vec![Ok(&[0x12, 0x00][..]), Ok(&[][..]), Ok(&[0xAA][..])]
        );
    }

    #[test]
    fn a_length_past_the_end_is_an_error_that_ends_the_units() {
        assert_eq!(
            units(&[1, 7, 3, 1]),
            vec![Ok(&[7][..]), Err(Error::Truncated("frame_unit_size"))]
        );
        assert_eq!(
            units(&[0x80]),
            vec![Err(Error::Truncated("frame_unit_size"))]
        );
    }

    #[test]
    fn a_temporal_unit_flattens_its_frame_units() {
        let tu = [3, 2, 0x12, 0x00, 4, 1, 0x7F, 1, 0x7E];
        let obus: Vec<_> = LengthDelimited::temporal_unit_obus(&tu).collect();
        assert_eq!(
            obus,
            vec![Ok(&[0x12, 0x00][..]), Ok(&[0x7F][..]), Ok(&[0x7E][..])]
        );
        let broken = [3, 5, 0x12, 0x00];
        let obus: Vec<_> = LengthDelimited::temporal_unit_obus(&broken).collect();
        assert_eq!(obus, vec![Err(Error::Truncated("obu_length"))]);
    }
}
