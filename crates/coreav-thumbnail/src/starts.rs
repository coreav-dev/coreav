//! What the start of a sync sample states about the pictures after it.

use coreav_decode::{Codec, StreamConfig};
use std::ops::Range;

use coreav_frame::{Chroma, ColorInfo, Orientation, PixelFormat};
use coreav_isobmff::frames::FrameFormat;
use coreav_isobmff::{
    DisplayOrientation, SampleStart, Size, Source, configured_start, sample_start,
};

use crate::color::{following, keyframe_color, record_kind};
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
    /// Their colour as the coded data states it; [`VideoStream::color_after`]
    /// gives the one that decoding applies.
    pub color: Option<ColorInfo>,
    /// How a message asks to show them.
    pub orientation: Option<DisplayOrientation>,
    /// Pictures are right only some time after a start here.
    pub gradual: bool,
    /// Several parameter sets state different things, so that the rest is
    /// unknown.
    pub disagrees: bool,
}

impl VideoStream {
    /// The colour that decoding applies before a sync sample states one.
    pub fn initial_color(&self) -> ColorInfo {
        let stream = self.stream.color;
        ColorInfo {
            matrix: match self.stream.codec {
                Codec::Av1 => stream.matrix.or(self.container_matrix),
                _ => stream.matrix,
            },
            ..stream
        }
    }

    /// The colour that decoding applies from `start` on, after `before`.
    pub fn color_after(&self, start: &Start, before: ColorInfo) -> ColorInfo {
        let stream = &self.stream;
        (start.color).map_or(before, |own| {
            following(stream.codec, own, stream.color, before)
        })
    }

    /// What the decoder's configuration states.
    pub fn configured_start(&self) -> Start {
        let config = self.stream.config.as_ref();
        let start = config.and_then(|c| Some(configured_start(record_kind(c)?, &c.data)));
        Start {
            color: Some(self.initial_color()),
            ..self.start(start.unwrap_or_default(), &[])
        }
    }

    /// What packet `index`, a sync sample, states before its first picture.
    /// Reads 64 bytes of it, or 4,096 if the picture starts later; what comes
    /// after those stays unknown, as it does for other codecs than H.264,
    /// HEVC, AV1, VP8, VP9 and ProRes.
    pub fn read_start<S: Source>(&self, source: &mut S, index: usize) -> Result<Start, Error> {
        let Some(packet) = self.packets.get(index) else {
            return Ok(Start::default());
        };
        let place = (packet.offset, packet.size);
        let (start, head) = read_head(source, &self.stream, place, self.prefix_of(index))?;
        Ok(self.start(start, &head))
    }

    /// How the H.264 and HEVC messages ask to show the pictures of `range`,
    /// which starts where decoding does; `shown_at` tells when the container
    /// presents a packet's picture, if it does. FFmpeg turns every picture as
    /// the last message before it asks, and a message that cancels it or states
    /// no turn changes nothing. Upright unless every picture is turned the same
    /// way, by quarter turns, or where a packet can't be read. Reads what
    /// [`Self::read_start`] does of every packet, but only of the first when
    /// that one asks for no turn, and only as long as `go_on` allows.
    pub fn coded_orientation<S: Source>(
        &self,
        source: &mut S,
        range: Range<usize>,
        shown_at: impl Fn(usize) -> Option<i64>,
        go_on: impl Fn() -> bool,
    ) -> Orientation {
        let first = self.read_start(source, range.start).unwrap_or_default();
        let asked = first.orientation.and_then(of_message);
        let Some(asked) = asked.filter(|asked| !asked.is_upright()) else {
            return Orientation::UPRIGHT;
        };
        // The H.264 decoder passes on a message with its picture, and the HEVC
        // decoder from then on.
        let shown = (range.clone()).filter_map(|index| Some((shown_at(index)?, index)));
        let shown_first = shown.min().map(|(_, index)| index);
        let mut agree = range.skip(1).map(|index| {
            if !go_on() {
                return None;
            }
            let start = self.read_start(source, index).ok()?;
            // A message without a turn or mirror counts as none.
            let own = (start.orientation).filter(|own| *own != DisplayOrientation::default());
            let needed = self.stream.codec == Codec::H264 && shown_first == Some(index);
            Some(own.map_or(!needed, |own| of_message(own) == Some(asked)))
        });
        if agree.all(|agrees| agrees == Some(true)) {
            asked
        } else {
            Orientation::UPRIGHT
        }
    }

    /// Whether the decoder's configuration and the sync samples state more
    /// than one size, as far as [`Self::read_start`] reads. A sample that
    /// can't be read states none; decoding reports it. `go_on` is asked before
    /// the first sample and after each, with whether one was read.
    pub(crate) fn several_sizes<S: Source>(
        &self,
        source: &mut S,
        go_on: impl Fn(bool) -> Result<(), coreav_decode::Error>,
    ) -> Result<bool, coreav_decode::Error> {
        let mut first = None;
        let mut other = |start: Start| {
            let size = start.size;
            start.disagrees || size.is_some_and(|size| *first.get_or_insert(size) != size)
        };
        if other(self.configured_start()) {
            return Ok(true);
        }
        go_on(false)?;
        for (index, _) in (self.packets.iter().enumerate()).filter(|(_, p)| p.keyframe) {
            let start = self.read_start(source, index);
            go_on(start.is_ok())?;
            if other(start.unwrap_or_default()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The largest size, by its area, that the container, the decoder's
    /// configuration or a sync sample states, as far as [`Self::read_start`]
    /// reads. `go_on` is asked as in [`Self::several_sizes`].
    pub fn largest_size<S: Source>(
        &self,
        source: &mut S,
        go_on: impl Fn(bool) -> Result<(), coreav_decode::Error>,
    ) -> Result<Option<Size>, coreav_decode::Error> {
        let area = |&(width, height): &Size| u64::from(width) * u64::from(height);
        let declared = self.stream.width.zip(self.stream.height);
        let mut largest = [declared, self.configured_start().size]
            .into_iter()
            .flatten()
            .max_by_key(area);
        go_on(false)?;
        for (index, _) in (self.packets.iter().enumerate()).filter(|(_, p)| p.keyframe) {
            let start = self.read_start(source, index);
            go_on(start.is_ok())?;
            let stated = start.unwrap_or_default().size;
            largest = largest.into_iter().chain(stated).max_by_key(area);
        }
        Ok(largest)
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
            color: keyframe_color(self.stream.codec, start.color, head),
            orientation: start.orientation,
            gradual: start.gradual,
            disagrees: start.disagrees,
        }
    }
}

/// How the packet at `place`, an offset and a size, asks to show its picture;
/// upright if it doesn't, or not by quarter turns.
pub(crate) fn packet_orientation<S: Source>(
    source: &mut S,
    stream: &StreamConfig,
    place: (u64, u64),
    prefix: &[u8],
) -> Orientation {
    let read = read_head(source, stream, place, prefix);
    let message = read.ok().and_then(|(start, _)| start.orientation);
    message.and_then(of_message).unwrap_or_default()
}

/// The same for a packet that was read: `packet` holds `prefix` bytes and then
/// the file's. Allocates nothing.
#[cfg(any(test, feature = "native-h264"))]
pub(crate) fn read_orientation(stream: &StreamConfig, packet: &[u8], prefix: usize) -> Orientation {
    let most = prefix.saturating_add(MOST_BYTES as usize);
    let head = packet.get(..most).unwrap_or(packet);
    let start = start_format(stream).and_then(|format| sample_start(format, head).ok());
    let message = start.and_then(|start| start.orientation);
    message.and_then(of_message).unwrap_or_default()
}

/// What a packet states before its first picture, and the bytes read for it
/// after `prefix`.
fn read_head<S: Source>(
    source: &mut S,
    stream: &StreamConfig,
    (offset, size): (u64, u64),
    prefix: &[u8],
) -> Result<(SampleStart, Vec<u8>), Error> {
    let (mut start, mut head) = (SampleStart::default(), Vec::new());
    let Some(format) = start_format(stream) else {
        return Ok((start, head));
    };
    for bytes in [FIRST_BYTES, MOST_BYTES] {
        head = prefix.to_vec();
        let part = size.min(bytes);
        // At most `MOST_BYTES`.
        source.read_append(offset, usize::try_from(part).unwrap_or(0), &mut head)?;
        start = sample_start(format, &head)?;
        if !start.cut || part == size {
            break;
        }
    }
    Ok((start, head))
}

fn of_message(message: DisplayOrientation) -> Option<Orientation> {
    Orientation::from_message(message.mirrored, message.flipped, message.anticlockwise)
}

fn start_format(stream: &StreamConfig) -> Option<FrameFormat> {
    let config = stream.config.as_ref();
    let record = config.and_then(|c| FrameFormat::from_record(&record_kind(c)?.0, &c.data));
    Some(match stream.codec {
        Codec::H264 => record.unwrap_or(FrameFormat::H264AnnexB),
        Codec::Hevc => record.unwrap_or(FrameFormat::HevcAnnexB),
        Codec::Av1 => FrameFormat::Av1,
        Codec::Vp8 => FrameFormat::Vp8,
        Codec::Vp9 => FrameFormat::Vp9,
        Codec::ProRes => FrameFormat::ProRes,
        _ => return None,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_wrap
)]
mod tests {
    use std::cell::RefCell;

    use coreav_decode::{Error, ErrorKind};
    use coreav_isobmff::SliceSource;

    use super::*;
    use crate::StreamPacket;

    /// Half a turn, a quarter one, a cancelled one, and none at all.
    const HALF: &[u8] = &[47, 3, 0x10, 0, 0x14];
    const QUARTER: &[u8] = &[47, 3, 0x08, 0, 0x14];
    const ODD: &[u8] = &[47, 3, 0x04, 0, 0x14];
    const CANCEL: &[u8] = &[47, 1, 0xC0];
    const ZERO: &[u8] = &[47, 3, 0, 0, 0x14];
    /// Half a turn, mirrored both ways: upright.
    const BACK: &[u8] = &[47, 3, 0x70, 0, 0x14];
    const NONE: &[u8] = &[];

    /// What the messages of pictures ask for, each given with the time it is
    /// shown at, if it is.
    fn asked(codec: Codec, pictures: &[(&[u8], Option<i64>)]) -> Orientation {
        asked_in_part(codec, pictures, 0)
    }

    /// The same where the file ends `missing` bytes early.
    fn asked_in_part(
        codec: Codec,
        pictures: &[(&[u8], Option<i64>)],
        missing: usize,
    ) -> Orientation {
        let mut file = Vec::new();
        let mut packets = Vec::new();
        for (index, (message, _)) in pictures.iter().enumerate() {
            let offset = file.len() as u64;
            let (header, picture) = match codec {
                Codec::H264 => (&[6][..], &[0x65, 0x88][..]),
                _ => (&[0x4E, 1][..], &[0x26, 1][..]),
            };
            if !message.is_empty() {
                file.extend([&[0, 0, 1], header, message, &[0x80]].concat());
            }
            file.extend([&[0, 0, 1], picture].concat());
            packets.push(StreamPacket {
                offset,
                size: file.len() as u64 - offset,
                pts: index as i64,
                time: None,
                dts: None,
                duration: None,
                keyframe: index == 0,
                presented: true,
            });
        }
        let video = VideoStream {
            container_matrix: None,
            container: crate::Container::Mp4,
            stream_index: 0,
            stream: StreamConfig::new(codec),
            pixel_aspect: None,
            orientation: Some(Orientation::UPRIGHT),
            time_base: crate::Rational::from_int(1),
            presentation: None,
            packets,
            warnings: Vec::new(),
            prefix: Vec::new(),
            in_band: crate::InBand::default(),
        };
        let shown_at = |index: usize| pictures[index].1;
        let mut source = SliceSource::new(&file[..file.len() - missing]);
        video.coded_orientation(&mut source, 0..pictures.len(), shown_at, || true)
    }

    #[test]
    fn the_largest_size_counts_later_keyframes_and_the_container() {
        let sizes = [(64u16, 48u16), (320, 240), (96, 64)];
        let (mut file, mut packets) = (Vec::new(), Vec::new());
        for (index, (width, height)) in sizes.into_iter().enumerate() {
            packets.push(StreamPacket {
                offset: file.len() as u64,
                size: 10,
                pts: index as i64,
                time: None,
                dts: None,
                duration: None,
                keyframe: true,
                presented: true,
            });
            // The start of a VP8 key frame (RFC 6386, 9.1).
            file.extend([0x10, 0, 0, 0x9D, 1, 0x2A]);
            file.extend([width.to_le_bytes(), height.to_le_bytes()].concat());
        }
        let mut stream = StreamConfig::new(Codec::Vp8);
        (stream.width, stream.height) = (Some(64), Some(48));
        let mut video = VideoStream {
            container_matrix: None,
            container: crate::Container::Matroska,
            stream_index: 0,
            stream,
            pixel_aspect: None,
            orientation: Some(Orientation::UPRIGHT),
            time_base: crate::Rational::from_int(1),
            presentation: None,
            packets,
            warnings: Vec::new(),
            prefix: Vec::new(),
            in_band: crate::InBand::default(),
        };
        let mut source = SliceSource::new(&file);
        let largest = video.largest_size(&mut source, |_| Ok(())).unwrap();
        assert_eq!(largest, Some((320, 240)));
        (video.stream.width, video.stream.height) = (Some(640), Some(360));
        let largest = video.largest_size(&mut source, |_| Ok(())).unwrap();
        assert_eq!(largest, Some((640, 360)));
        let late = || Error::new(ErrorKind::Limit, "late");
        let read = video.largest_size(&mut source, |read| if read { Err(late()) } else { Ok(()) });
        assert!(read.is_err());
    }

    #[test]
    fn pictures_that_agree_are_turned() {
        let half = Orientation::clockwise(2);
        for codec in [Codec::H264, Codec::Hevc] {
            let asked = |messages: [&[u8]; 3]| {
                let shown = [messages[0], messages[1], messages[2]];
                asked(
                    codec,
                    &[
                        (shown[0], Some(0)),
                        (shown[1], Some(2)),
                        (shown[2], Some(1)),
                    ],
                )
            };
            for later in [NONE, HALF, CANCEL, ZERO] {
                assert_eq!(asked([HALF, NONE, later]), half, "{codec:?} {later:?}");
            }
            for later in [QUARTER, ODD, BACK] {
                for messages in [[HALF, NONE, later], [HALF, later, NONE]] {
                    let unsettled = asked(messages);
                    assert!(unsettled.is_upright(), "{codec:?} {later:?}");
                }
            }
            for first in [NONE, CANCEL, ZERO, ODD, BACK] {
                let unsettled = asked([first, HALF, HALF]);
                assert!(unsettled.is_upright(), "{codec:?} {first:?}");
            }
        }
    }

    #[test]
    fn a_picture_that_cannot_be_read_leaves_the_turn_unsettled() {
        for codec in [Codec::H264, Codec::Hevc] {
            let pictures = [(HALF, Some(0)), (NONE, Some(1))];
            assert_eq!(
                asked_in_part(codec, &pictures, 0),
                Orientation::clockwise(2)
            );
            assert!(asked_in_part(codec, &pictures, 1).is_upright());
        }
    }

    #[test]
    fn a_packet_in_memory_is_read_behind_its_parameter_sets() {
        // A filler unit longer than what is read of the file's own bytes.
        let sets = [&[0, 0, 1, 12][..], &[0xFF; 5000]].concat();
        let picture = [&[0, 0, 1, 6][..], HALF, &[0x80, 0, 0, 1, 0x65, 0x88]].concat();
        let packet = [&sets[..], &picture].concat();
        let stream = StreamConfig::new(Codec::H264);
        let asked = read_orientation(&stream, &packet, sets.len());
        assert_eq!(asked, Orientation::clockwise(2));
    }

    #[test]
    fn the_message_of_a_hidden_h264_picture_does_not_count() {
        let hidden =
            |codec, later| asked(codec, &[(HALF, None), (NONE, Some(5)), (later, Some(4))]);
        let half = Orientation::clockwise(2);
        assert_eq!(hidden(Codec::Hevc, NONE), half);
        assert_eq!(hidden(Codec::H264, HALF), half);
        for later in [NONE, ZERO] {
            assert!(hidden(Codec::H264, later).is_upright());
        }
    }

    /// Reads three keyframes, one of them past the end of the file, and stops
    /// after `most` answers. Gives the result and what was told each time.
    fn look(most: usize) -> (Result<bool, Error>, Vec<bool>) {
        const FILE: &[u8] = &[0, 0, 1, 0x65, 0x88];
        let packets = [0, 100, 0].map(|offset| StreamPacket {
            offset,
            size: FILE.len() as u64,
            pts: 0,
            time: None,
            dts: None,
            duration: None,
            keyframe: true,
            presented: true,
        });
        let video = VideoStream {
            container_matrix: None,
            container: crate::Container::Mp4,
            stream_index: 0,
            stream: StreamConfig::new(Codec::H264),
            pixel_aspect: None,
            orientation: None,
            time_base: crate::Rational::from_int(1),
            presentation: None,
            packets: packets.to_vec(),
            warnings: Vec::new(),
            prefix: Vec::new(),
            in_band: crate::InBand::default(),
        };
        let told = RefCell::new(Vec::new());
        let several = video.several_sizes(&mut SliceSource::new(FILE), |read| {
            told.borrow_mut().push(read);
            if told.borrow().len() > most {
                return Err(Error::new(ErrorKind::Timeout, "late"));
            }
            Ok(())
        });
        (several, told.into_inner())
    }

    #[test]
    fn a_look_for_several_sizes_can_end_before_and_after_every_read() {
        let (several, told) = look(usize::MAX);
        assert!(!several.unwrap());
        // A failed read is told as none.
        assert_eq!(told, [false, true, false, true]);
        for most in 0..told.len() {
            let (several, told) = look(most);
            assert_eq!(several.unwrap_err().kind, ErrorKind::Timeout);
            assert_eq!(told.len(), most + 1);
        }
    }
}
