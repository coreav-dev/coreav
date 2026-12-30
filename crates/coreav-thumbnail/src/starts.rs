//! What the start of a sync sample states about the pictures after it.

use coreav_decode::Codec;
use coreav_frame::{Chroma, ColorInfo, PixelFormat};
use coreav_isobmff::frames::FrameFormat;
use coreav_isobmff::{SampleStart, Size, Source, configured_start, sample_start};

use crate::color::{keyframe_color, record_kind};
use crate::{Error, VideoStream};

/// Enough for the header of a picture without parameter sets before it.
const FIRST_BYTES: u64 = 64;
/// The most that is read when parameter sets or messages come first.
const MOST_BYTES: u64 = 4096;

/// What a stream states about its pictures from some place on; `None` where
/// it states nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Start {
    /// The size of the pictures.
    pub size: Option<Size>,
    /// How they are stored. Planes of green, blue and red count as 4:4:4.
    pub format: Option<PixelFormat>,
    /// The colour that decoding applies to them.
    pub color: Option<ColorInfo>,
    /// A message asks to turn or mirror them for display.
    pub turned: bool,
    /// Pictures are right only some time after a start here.
    pub gradual: bool,
    /// Several parameter sets state different things, so that the rest is
    /// unknown.
    pub disagrees: bool,
}

impl VideoStream {
    /// What the decoder's configuration states.
    pub fn configured_start(&self) -> Start {
        let config = self.stream.config.as_ref();
        let start = config.and_then(|c| Some(configured_start(record_kind(c)?, &c.data)));
        Start {
            color: Some(self.stream.color),
            ..self.start(start.unwrap_or_default(), &[])
        }
    }

    /// What packet `index`, a sync sample, states before its first picture.
    /// Reads 64 bytes of it, or 4,096 if the picture starts later; what comes
    /// after those stays unknown, as it does for other codecs than H.264,
    /// HEVC, AV1, VP8, VP9 and ProRes.
    pub fn read_start<S: Source>(&self, source: &mut S, index: usize) -> Result<Start, Error> {
        let (Some(format), Some(packet)) = (self.start_format(), self.packets.get(index)) else {
            return Ok(Start::default());
        };
        let mut start = Start::default();
        for bytes in [FIRST_BYTES, MOST_BYTES] {
            let mut head = self.prefix_of(index).to_vec();
            let size = packet.size.min(bytes);
            // At most `MOST_BYTES`.
            source.read_append(packet.offset, usize::try_from(size).unwrap_or(0), &mut head)?;
            let read = sample_start(format, &head)?;
            start = self.start(read, &head);
            if !read.cut || size == packet.size {
                break;
            }
        }
        Ok(start)
    }

    /// Whether the decoder's configuration and the sync samples state more
    /// than one size, as far as [`Self::read_start`] reads. A sample that
    /// can't be read states none; decoding reports it. `go_on` is asked before
    /// each sample.
    pub(crate) fn several_sizes<S: Source>(
        &self,
        source: &mut S,
        go_on: impl Fn() -> Result<(), coreav_decode::Error>,
    ) -> Result<bool, coreav_decode::Error> {
        let mut first = None;
        let mut other = |start: Start| {
            let size = start.size;
            start.disagrees || size.is_some_and(|size| *first.get_or_insert(size) != size)
        };
        if other(self.configured_start()) {
            return Ok(true);
        }
        for (index, _) in (self.packets.iter().enumerate()).filter(|(_, p)| p.keyframe) {
            go_on()?;
            if other(self.read_start(source, index).unwrap_or_default()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn start(&self, start: SampleStart, head: &[u8]) -> Start {
        let format = start.samples.and_then(|samples| {
            let chroma = match samples.chroma_format {
                0 => Chroma::Mono,
                1 => Chroma::Cs420,
                2 => Chroma::Cs422,
                3 => Chroma::Cs444,
                _ => return None,
            };
            Some(PixelFormat::Yuv {
                chroma,
                depth: samples.depth,
            })
        });
        Start {
            size: start.size,
            format,
            color: keyframe_color(self.stream.codec, start.color, head, self.stream.color),
            turned: start.turned,
            gradual: start.gradual,
            disagrees: start.disagrees,
        }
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
