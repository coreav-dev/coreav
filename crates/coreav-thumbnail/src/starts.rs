//! What the start of a sync sample states about the pictures after it.

use coreav_decode::Codec;
use coreav_isobmff::frames::FrameFormat;
use coreav_isobmff::{SampleStart, Size, Source, describe_config_record, sample_start};

use crate::color::record_kind;
use crate::{Error, VideoStream};

/// Enough for the header of a picture without parameter sets before it.
const FIRST_BYTES: u64 = 64;
/// The most that is read when parameter sets or messages come first.
const MOST_BYTES: u64 = 4096;

impl VideoStream {
    /// The picture size the decoder's configuration states, if any.
    pub fn configured_size(&self) -> Option<Size> {
        let config = self.stream.config.as_ref()?;
        describe_config_record(record_kind(config)?, &config.data)?.parameter_set_display_size
    }

    /// What packet `index`, a sync sample, states before its first picture.
    /// Reads 64 bytes of it, or 4,096 if the picture starts later; what comes
    /// after those stays unknown, as it does for other codecs than H.264,
    /// HEVC, AV1, VP8, VP9 and ProRes.
    pub fn read_start<S: Source>(
        &self,
        source: &mut S,
        index: usize,
    ) -> Result<SampleStart, Error> {
        let (Some(format), Some(packet)) = (self.start_format(), self.packets.get(index)) else {
            return Ok(SampleStart::default());
        };
        let mut start = SampleStart::default();
        for bytes in [FIRST_BYTES, MOST_BYTES] {
            let mut head = self.prefix_of(index).to_vec();
            let size = packet.size.min(bytes);
            // At most `MOST_BYTES`.
            source.read_append(packet.offset, usize::try_from(size).unwrap_or(0), &mut head)?;
            start = sample_start(format, &head);
            if !start.cut || size == packet.size {
                break;
            }
        }
        Ok(start)
    }

    fn start_format(&self) -> Option<FrameFormat> {
        let config = self.stream.config.as_ref();
        let record = config.and_then(|c| FrameFormat::from_record(&record_kind(c)?.0, &c.data));
        Some(match self.stream.codec {
            Codec::H264 => record.unwrap_or(FrameFormat::H264AnnexB),
            Codec::Hevc => record.unwrap_or(FrameFormat::HevcAnnexB),
            Codec::Av1 => FrameFormat::Av1,
            Codec::Vp8 => FrameFormat::Vp8,
            Codec::Vp9 => FrameFormat::Vp9,
            Codec::ProRes => FrameFormat::ProRes,
            _ => return None,
        })
    }
}
