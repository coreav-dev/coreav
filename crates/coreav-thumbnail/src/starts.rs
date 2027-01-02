//! What the start of a sync sample states about the pictures after it.

use coreav_decode::{Codec, ConfigKind, StreamConfig};
use std::ops::Range;

use coreav_frame::{Chroma, ColorInfo, Orientation, Picture, PixelFormat};
use coreav_isobmff::frames::FrameFormat;
use coreav_isobmff::{
    DisplayOrientation, SampleStart, Size, Source, configured_start, sample_start,
};

use crate::color::{following, keyframe_color, record_kind};
use crate::{Container, Error, Rational, StreamPacket, VideoStream};

/// Enough for the header of a picture without parameter sets before it.
const FIRST_BYTES: u64 = 64;
/// The most that is read when parameter sets or messages come first.
const MOST_BYTES: u64 = 4096;

/// The packets that FFmpeg decodes when it opens H.264 without reordered
/// pictures, and AV1, also in a Matroska track that doesn't state how long a
/// frame lasts. It stops earlier after so many bytes or seconds, but not before
/// the second packet.
const OPENING_PACKETS: usize = 7;
const OPENING_PACKETS_AV1: usize = 21;
const OPENING_PACKETS_AV1_UNTIMED: usize = 41;
const OPENING_BYTES: u64 = 5_000_000;
const OPENING_SECONDS: i128 = 5;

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
    /// The width and height of a pixel that H.264 states with its colour.
    pub pixel_aspect: Option<(u16, u16)>,
    /// How a message asks to show them.
    pub orientation: Option<DisplayOrientation>,
    /// Pictures are right only some time after a start here, in H.264 after so
    /// many reference pictures.
    pub refresh: u32,
    /// No later picture references the first one, in H.264.
    pub unreferenced: bool,
    /// Several parameter sets state different things, so that the rest is
    /// unknown.
    pub disagrees: bool,
}

/// What [`VideoStream::first_given`] finds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Given {
    /// The keyframe.
    pub packet: usize,
    /// The first picture comes before that keyframe, and keeps its own range.
    pub early: bool,
}

impl VideoStream {
    /// The colour that decoding applies before a sync sample states one.
    pub fn initial_color(&self) -> ColorInfo {
        let stream = self.stream.color;
        ColorInfo {
            matrix: match self.stream.codec {
                Codec::Av1 => stream.matrix.or(self.container_color.matrix),
                _ => stream.matrix,
            },
            ..stream
        }
    }

    /// The matrix that the container states for pictures that state none. Only VP9
    /// leaves it to the container (clause 7.2.2), which is the Matroska track, or the
    /// `colr` box of an MP4 file, else its `vpcC` box where that one has a conversion.
    pub fn unstated_matrix(&self) -> Option<u8> {
        if self.stream.codec != Codec::Vp9 {
            return None;
        }
        let config = self.stream.config.as_ref();
        let record = config.filter(|config| config.kind == ConfigKind::Vpcc);
        (self.container_color.matrix)
            .or(record
                .and_then(|config| config.data.get(9).copied())
                .filter(|matrix| converts(*matrix)))
            .filter(|matrix| !matches!(matrix, 0 | 2))
    }

    /// [`Self::initial_color`] with the matrix, primaries and transfer that
    /// FFmpeg gives H.264 whose pictures are `in_order` until a sync sample
    /// states them: it decodes the first packets when it opens the file, and
    /// starts with the last ones found there. It doesn't for an MP4 file whose
    /// movie box lists them, or where the container states a matrix. What the
    /// configuration states counts only where the first sync sample has no
    /// parameter set.
    pub fn opening_color<S: Source>(&self, source: &mut S, in_order: bool) -> ColorInfo {
        let ahead = in_order && !self.indexed && self.stream.codec == Codec::H264;
        self.opened(source, ahead).0
    }

    /// The colour that FFmpeg gives pictures until a sync sample states one, with
    /// the range that it names: the container's, or else the one it finds in the
    /// first packets. It decodes those of H.264 whose pictures are `in_order`, and
    /// of AV1, unless the file's header already gives it a frame rate. That is so
    /// where the packets that an MP4 file's movie box lists have a `common_rate`,
    /// and for AV1 in a Matroska track that states how long a frame lasts.
    pub fn opened_color<S: Source>(
        &self,
        source: &mut S,
        in_order: bool,
        common_rate: bool,
    ) -> ColorInfo {
        let rated = match self.stream.codec {
            Codec::Av1 if self.lasts => true,
            _ => self.indexed && common_rate,
        };
        let ahead = in_order && !rated;
        let (color, found) = self.opened(source, ahead);
        ColorInfo {
            full_range: self.container_color.full_range.or(found),
            ..color
        }
    }

    fn opened<S: Source>(&self, source: &mut S, ahead: bool) -> (ColorInfo, Option<bool>) {
        let untimed = self.container == Container::Matroska && !self.lasts;
        let most = match self.stream.codec {
            Codec::H264 => OPENING_PACKETS,
            Codec::Av1 if untimed => OPENING_PACKETS_AV1_UNTIMED,
            Codec::Av1 => OPENING_PACKETS_AV1,
            _ => 0,
        };
        if most == 0 || !ahead && self.stream.codec != Codec::H264 {
            let color = self.initial_color();
            return (color, color.full_range);
        }
        let container = self.container_color;
        let first = self.packets.iter().position(|packet| packet.keyframe);
        let start = self.read_start(source, first.unwrap_or(0));
        let start = start.unwrap_or_default();
        let color = match start.color {
            Some(_) => self.color_after(&start, container),
            None => self.configured_tags(container).0,
        };
        let stated = container.matrix.is_some_and(|matrix| matrix != 2);
        let opening = if stated { container } else { color };
        if !ahead {
            return (opening, color.full_range);
        }
        let packets = (self.packets.iter().enumerate()).skip_while(|(_, packet)| !packet.keyframe);
        // It counts from the first picture that it gives.
        let refresh = usize::try_from(start.refresh).unwrap_or(usize::MAX);
        let most = most.saturating_add(refresh);
        // H.264 pictures that the edit list hides don't count as such.
        let edit = self.presentation.map_or(i64::MIN, |window| window.start);
        let hidden = |packet: &StreamPacket| {
            self.stream.codec == Codec::H264 && (!packet.presented || packet.pts < edit)
        };
        let mut now = color;
        let (mut end, mut bytes, mut pictures) = (None, 0u64, 0usize);
        for (count, (index, packet)) in packets.enumerate() {
            let seconds = Rational::from_int(OPENING_SECONDS);
            let end = *end.get_or_insert(packet.time.and_then(|time| time.checked_add(seconds)));
            let late = (packet.time.zip(end))
                .is_some_and(|(time, end)| time.checked_lt(end) == Some(false));
            if pictures >= most || count > 1 && (late || bytes >= OPENING_BYTES) {
                break;
            }
            pictures = pictures.saturating_add(usize::from(!hidden(packet)));
            bytes = bytes.saturating_add(packet.size);
            if count > 0 && packet.keyframe {
                let start = self.read_start(source, index).unwrap_or_default();
                now = self.color_after(&start, now);
            }
        }
        let found = if stated { container } else { now };
        let color = ColorInfo {
            full_range: opening.full_range,
            ..found
        };
        (color, now.full_range)
    }

    /// The colour and the shape of a pixel that decoding applies where it starts
    /// at a sync sample without a parameter set, in a stream of colour `before`:
    /// those of the configuration.
    pub(crate) fn configured_tags(&self, before: ColorInfo) -> crate::Tags {
        let config = self.stream.config.as_ref();
        let record = config.and_then(|c| Some(configured_start(record_kind(c)?, &c.data)));
        let start = self.start(record.unwrap_or_default(), &[]);
        (self.color_after(&start, before), start.pixel_aspect)
    }

    /// The keyframe whose colours FFmpeg's first picture has when it starts to
    /// decode at packet `first`. That is a later one after an H.264 keyframe from
    /// which pictures become right only gradually, where another keyframe with
    /// its own parameter set comes before they are: FFmpeg gives none until then.
    /// The last `delay` pictures before that keyframe, as many as are reordered,
    /// have its matrix, primaries and transfer too where they state no matrix.
    pub fn first_given<S: Source>(&self, source: &mut S, first: usize, delay: usize) -> Given {
        let start = self.read_start(source, first).unwrap_or_default();
        let at_first = Given {
            packet: first,
            early: false,
        };
        if self.stream.codec != Codec::H264 || start.refresh == 0 {
            return at_first;
        }
        let color = start
            .color
            .or(self.configured_tags(self.container_color).0.into());
        let open = matches!(color.and_then(|color| color.matrix), None | Some(2));
        let delay = if open { delay } else { 0 };
        let mut left = start.refresh;
        // When the first right picture is shown, and how many are from then on.
        let mut right: Option<(i64, usize)> = None;
        for (index, packet) in self.packets.iter().enumerate().skip(first) {
            let now = self.read_start(source, index).unwrap_or_default();
            if packet.keyframe && now.refresh == 0 && now.color.is_some() {
                return Given {
                    packet: index,
                    early: right.is_some(),
                };
            }
            if now.unreferenced && right.is_none() {
                continue;
            }
            if left == 0 {
                let (time, count) = right.get_or_insert((packet.pts, 0));
                *count = count.saturating_add((packet.pts >= *time).into());
                if *count > delay {
                    break;
                }
            }
            left = left.saturating_sub(1);
        }
        at_first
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
            pixel_aspect: start.pixel_aspect,
            orientation: start.orientation,
            refresh: start.refresh,
            unreferenced: start.unreferenced,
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

/// Whether samples of this matrix can be converted to another one.
fn converts(matrix: u8) -> bool {
    let color = |full_range| ColorInfo {
        matrix: Some(matrix),
        full_range: Some(full_range),
        ..ColorInfo::default()
    };
    Picture::recolors(PixelFormat::YUV420P, &color(false), &color(true))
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
    use std::cell::{Cell, RefCell};

    use coreav_decode::{CodecConfig, Error, ErrorKind};
    use coreav_isobmff::SliceSource;

    use super::*;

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
            container_color: ColorInfo::default(),
            indexed: false,
            lasts: false,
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
    fn only_vp9_leaves_a_matrix_to_the_container() {
        let matrix = |codec, container, record: Option<u8>| {
            let mut stream = StreamConfig::new(codec);
            stream.config = record.map(|matrix| CodecConfig {
                kind: ConfigKind::Vpcc,
                data: vec![1, 0, 0, 0, 0, 10, 0x82, 2, 2, matrix, 0, 0],
            });
            let video = VideoStream {
                container_color: ColorInfo {
                    matrix: container,
                    ..ColorInfo::default()
                },
                indexed: false,
                lasts: false,
                container: crate::Container::Mp4,
                stream_index: 0,
                stream,
                pixel_aspect: None,
                orientation: Some(Orientation::UPRIGHT),
                time_base: crate::Rational::from_int(1),
                presentation: None,
                packets: Vec::new(),
                warnings: Vec::new(),
                prefix: Vec::new(),
                in_band: crate::InBand::default(),
            };
            video.unstated_matrix()
        };
        for (codec, container, record, expected) in [
            (Codec::Vp9, Some(1), None, Some(1)),
            (Codec::Vp9, Some(1), Some(9), Some(1)),
            (Codec::Vp9, None, Some(9), Some(9)),
            (Codec::Vp9, None, Some(2), None),
            (Codec::Vp9, None, Some(8), None),
            (Codec::Vp9, None, Some(10), None),
            (Codec::Vp9, Some(8), None, Some(8)),
            (Codec::Vp9, Some(0), None, None),
            (Codec::H264, Some(1), None, None),
            (Codec::Av1, Some(1), None, None),
        ] {
            assert_eq!(
                matrix(codec, container, record),
                expected,
                "{codec:?} {container:?}"
            );
        }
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
            container_color: ColorInfo::default(),
            indexed: false,
            lasts: false,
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
            container_color: ColorInfo::default(),
            indexed: false,
            lasts: false,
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

    /// An H.264 parameter set of Baseline profile, 16x16, with a matrix or
    /// without a colour description (ITU-T H.264, 7.3.2.1.1 and E.1.1).
    fn parameter_set(matrix: Option<u8>) -> Vec<u8> {
        sized_parameter_set("1", matrix)
    }

    /// The same with another code for the width.
    fn sized_parameter_set(width: &str, matrix: Option<u8>) -> Vec<u8> {
        let colour = matrix.map_or_else(
            || "0".into(),
            |matrix| format!("1 101 0 1 00000001 00000001 {matrix:08b}"),
        );
        let bits = format!("1 1 011 1 0 {width} 1 1 1 0 1 0 0 {colour} 0 0 0 0 0 0 1");
        let mut bits: Vec<u8> = bits.bytes().filter(|bit| *bit != b' ').collect();
        bits.resize(bits.len().next_multiple_of(8), b'0');
        let set = (bits.chunks(8)).map(|byte| byte.iter().fold(0, |n, bit| n << 1 | (bit & 1)));
        [0, 0, 1, 0x67, 66, 0, 30].into_iter().chain(set).collect()
    }

    fn h264(packets: Vec<StreamPacket>) -> VideoStream {
        VideoStream {
            container_color: ColorInfo::default(),
            indexed: false,
            lasts: false,
            container: crate::Container::Matroska,
            stream_index: 0,
            stream: StreamConfig::new(Codec::H264),
            pixel_aspect: None,
            orientation: None,
            time_base: Rational::from_int(1),
            presentation: None,
            packets,
            warnings: Vec::new(),
            prefix: Vec::new(),
            in_band: crate::InBand::default(),
        }
    }

    /// Keyframes with these parameter sets, and their file.
    fn keyframes(sets: [Option<Option<u8>>; 3]) -> (VideoStream, Vec<u8>) {
        let (mut file, mut packets) = (Vec::new(), Vec::new());
        for (time, set) in (0..).zip(sets) {
            let set = set.map(parameter_set).unwrap_or_default();
            let sample = [&set[..], &[0, 0, 1, 0x65, 0x88]].concat();
            packets.push(packet(file.len(), sample.len() as u64, time, true));
            file.extend(sample);
        }
        (h264(packets), file)
    }

    fn packet(offset: usize, size: u64, time: i64, keyframe: bool) -> StreamPacket {
        StreamPacket {
            offset: offset as u64,
            size,
            pts: time,
            time: Some(Rational::from_int(time.into())),
            dts: None,
            duration: None,
            keyframe,
            presented: true,
        }
    }

    #[test]
    fn a_sync_sample_states_its_colour_before_a_picture_beyond_what_is_read() {
        let message = [&[0, 0, 1, 6][..], &[0xFF; 5000], &[0x80]].concat();
        let sample = [
            &parameter_set(Some(1)),
            &message,
            &[0, 0, 1, 0x65, 0x88][..],
        ]
        .concat();
        let video = h264(vec![packet(0, sample.len() as u64, 0, true)]);
        let start = video.read_start(&mut SliceSource::new(&sample), 0).unwrap();
        assert_eq!(start.color.and_then(|color| color.matrix), Some(1));
        assert_eq!((start.size, start.format), (None, None));
    }

    fn at(packet: usize) -> Given {
        let early = false;
        Given { packet, early }
    }

    /// The matrix that H.264 starts with whose packets have these sizes, times
    /// in seconds and, at sync samples, matrices in a parameter set.
    fn opened(pictures: &[(u64, i64, Option<Option<u8>>)]) -> Option<u8> {
        let (mut file, mut packets) = (Vec::new(), Vec::new());
        for &(size, time, sync) in pictures {
            packets.push(packet(file.len(), size, time, sync.is_some()));
            let set = parameter_set(sync.flatten());
            file.extend([&set[..], &[0, 0, 1, 0x65, 0x88], &[0xFF; 64]].concat());
        }
        let video = h264(packets);
        let color = video.opening_color(&mut SliceSource::new(&file), true);
        color.matrix
    }

    #[test]
    fn h264_opens_with_a_matrix_only_from_its_first_packets() {
        const NO: Option<Option<u8>> = Some(None);
        const YES: Option<Option<u8>> = Some(Some(1));
        let third = |first, time| opened(&[(first, 0, NO), (64, 0, None), (64, time, YES)]);
        assert_eq!(third(64, 4), Some(1));
        assert_eq!(third(64, 5), None);
        assert_eq!(third(OPENING_BYTES - 65, 0), Some(1));
        assert_eq!(third(OPENING_BYTES - 64, 0), None);
        // Neither limit holds before the second packet.
        assert_eq!(opened(&[(OPENING_BYTES, 0, NO), (64, 9, YES)]), Some(1));
        // The packets count from the first sync sample on.
        for (between, matrix) in [(5, Some(1)), (6, None)] {
            let mut pictures = vec![(64, 0, None); 2];
            pictures.push((64, 0, NO));
            pictures.extend(vec![(64, 0, None); between]);
            pictures.push((64, 0, YES));
            assert_eq!(opened(&pictures), matrix, "{between}");
        }
    }

    /// FFmpeg gives the first picture after as many reference pictures as the
    /// recovery point says, here eight.
    #[test]
    fn h264_opens_later_where_pictures_become_right_gradually() {
        for (between, matrix) in [(13, Some(1)), (14, None)] {
            let recovery = [0, 0, 1, 6, 6, 2, 0x13, 0x10, 0x80, 0, 0, 1, 0x41, 0x9A];
            let (mut file, mut packets) = (recovery.to_vec(), Vec::new());
            packets.push(packet(0, file.len() as u64, 0, true));
            for _ in 0..between {
                packets.push(packet(file.len(), 5, 0, false));
                file.extend([0, 0, 1, 0x41, 0x9A]);
            }
            let set = [&parameter_set(Some(1))[..], &[0, 0, 1, 0x65, 0x88]].concat();
            packets.push(packet(file.len(), set.len() as u64, 0, true));
            file.extend(set);
            let video = h264(packets);
            let source = &mut SliceSource::new(&file);
            assert_eq!(video.read_start(source, 0).unwrap().refresh, 8);
            assert_eq!(
                video.opening_color(source, true).matrix,
                matrix,
                "{between}"
            );
        }
    }

    #[test]
    fn a_decoder_that_starts_in_the_first_colours_can_convert_to_them() {
        let (none, one, six) = (Some(None), Some(Some(1)), Some(Some(6)));
        for (sets, starts, expected) in [
            ([one, six, one], [0, 0], false),
            ([one, six, one], [0, 1], true),
            ([one, six, one], [0, 2], false),
            ([one, six, one], [1, 2], true),
            // The last one keeps the matrix before it.
            ([none, one, none], [0, 2], true),
        ] {
            let (video, file) = keyframes(sets);
            let source = &mut SliceSource::new(&file);
            let own = video.needs_own_colors(source, ColorInfo::default(), &starts, false);
            assert_eq!(own, expected, "{sets:?} {starts:?}");
        }
    }

    /// FFmpeg starts at the keyframe that a seek finds. CoreAV can decode from
    /// an earlier one, whose parameter set FFmpeg then hasn't read.
    #[test]
    fn a_seek_past_a_parameter_set_leaves_out_what_the_decoder_states() {
        let (video, file) = keyframes([Some(Some(6)), None, Some(Some(6))]);
        let source = &mut SliceSource::new(&file);
        let of = |matrix| ColorInfo {
            matrix: Some(matrix),
            ..ColorInfo::default()
        };
        let decoder = coreav_decode::DecoderInfo {
            backend: coreav_decode::BackendKind::Native,
            isolation: coreav_decode::Isolation::InProcess,
            decoder: String::new(),
        };
        for (first, expected) in [(0, [9, 9, 9]), (1, [9, 1, 9])] {
            let mut colors =
                crate::StatedColors::new(&video, source, &decoder, first, at(first), of(1));
            let applied = [0, 1, 2].map(|index| {
                colors.note(&video, source, index);
                let pixels = coreav_frame::PixelFormat::YUV420P;
                let mut frame = coreav_frame::Frame {
                    pts: Some(index as i64),
                    color: of(9),
                    pixels: coreav_frame::Picture::zeroed(16, 16, pixels)
                        .unwrap()
                        .into(),
                };
                colors.apply(&mut frame).unwrap();
                frame.color.matrix.unwrap()
            });
            assert_eq!(applied, expected, "{first}");
        }
    }

    /// A second keyframe can come before the decoder gives the picture of the
    /// first one.
    #[test]
    fn pictures_of_one_time_keep_their_own_colours() {
        let (mut video, file) = keyframes([Some(Some(1)), Some(Some(6)), Some(Some(9))]);
        video.packets[1].pts = 0;
        let source = &mut SliceSource::new(&file);
        let decoder = coreav_decode::DecoderInfo {
            backend: coreav_decode::BackendKind::Fallback,
            isolation: coreav_decode::Isolation::InProcess,
            decoder: String::new(),
        };
        let initial = ColorInfo::default();
        // A packet by its index, or the time of a frame that the decoder gives.
        type Step = Result<usize, i64>;
        let cases: [(&[Step], &[u8]); 2] = [
            (
                &[Ok(0), Ok(1), Ok(2), Err(0), Err(0), Err(0), Err(2)],
                &[1, 6, 6, 9],
            ),
            (
                &[Ok(0), Err(0), Ok(1), Err(0), Ok(2), Err(2), Err(2)],
                &[1, 6, 9, 9],
            ),
        ];
        for (steps, expected) in cases {
            let mut colors = crate::StatedColors::new(&video, source, &decoder, 0, at(0), initial);
            let mut applied = Vec::new();
            for step in steps {
                let pts = match *step {
                    Ok(index) => {
                        colors.note(&video, source, index);
                        continue;
                    }
                    Err(pts) => pts,
                };
                let pixels = coreav_frame::PixelFormat::YUV420P;
                let mut frame = coreav_frame::Frame {
                    pts: Some(pts),
                    color: ColorInfo::default(),
                    pixels: coreav_frame::Picture::zeroed(16, 16, pixels)
                        .unwrap()
                        .into(),
                };
                colors.apply(&mut frame).unwrap();
                applied.push(frame.color.matrix.unwrap());
            }
            assert_eq!(applied, expected);
        }
    }

    /// Pictures after a recovery point of two reference pictures, in one string:
    /// `s` for one that others reference, `b` for one that none does, `r` for
    /// another recovery point, and a keyframe with or without a parameter set.
    #[test]
    fn a_gradual_start_gives_pictures_at_a_keyframe_that_comes_before_they_are_right() {
        for (pictures, delay, expected) in [
            ("sK", 0, 2),
            ("bbK", 0, 3),
            ("sbbK", 0, 4),
            ("srK", 0, 0),
            ("rK", 0, 2),
            ("ssK", 0, 0),
            ("sk", 0, 0),
            ("s", 0, 0),
            // The last ones before the keyframe have its colours.
            ("ssK", 1, 3),
            ("ssbK", 1, 0),
            ("ssbK", 2, 4),
        ] {
            let (mut file, mut packets) = (Vec::new(), Vec::new());
            for (time, picture) in (0..).zip(["r", pictures].concat().chars()) {
                let recovery = [0, 0, 1, 6, 6, 1, 0b0111_0100, 0x80, 0, 0, 1, 0x41, 0x9A];
                let sample = match picture {
                    'K' => [&parameter_set(Some(6))[..], &[0, 0, 1, 0x65, 0x88]].concat(),
                    'k' => vec![0, 0, 1, 0x65, 0x88],
                    'r' => recovery.to_vec(),
                    's' => vec![0, 0, 1, 0x41, 0x9A],
                    _ => vec![0, 0, 1, 0x01, 0x9A],
                };
                let keyframe = !matches!(picture, 's' | 'b');
                packets.push(packet(file.len(), sample.len() as u64, time, keyframe));
                file.extend(sample);
            }
            let video = h264(packets);
            let source = &mut SliceSource::new(&file);
            let given = video.first_given(source, 0, delay);
            assert_eq!(given.packet, expected, "{pictures} {delay}");
            assert_eq!(given.early, expected > 0 && delay > 0, "{pictures} {delay}");
        }
    }

    #[test]
    fn h265_does_not_open_with_the_matrix_of_its_first_packets() {
        // A sequence parameter set of 64x64 that states BT.709, from x265.
        let set = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x1E, 0xA0, 0x20, 0x81, 0x05, 0x96, 0x56, 0x69, 0x24, 0xCA, 0xF0,
            0x16, 0xA0, 0x40, 0x40, 0x20, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x03,
            0x02, 0x84,
        ];
        let sample = [&[0, 0, 1][..], &set, &[0, 0, 1, 0x28, 1, 0xAF]].concat();
        let mut video = h264(vec![packet(0, sample.len() as u64, 0, true)]);
        video.stream = StreamConfig::new(Codec::Hevc);
        let source = &mut SliceSource::new(&sample);
        let stated = video.read_start(source, 0).unwrap().color;
        assert_eq!(stated.and_then(|color| color.matrix), Some(1));
        assert_eq!(video.opening_color(source, true).matrix, None);
    }

    /// Every keyframe has another matrix than the one before, or none, and the last
    /// one another size. The time grows with the number of packets, also where many
    /// pictures are reordered: with its square, this takes minutes.
    #[test]
    fn the_search_for_new_colours_reads_every_packet_once_and_ends_when_it_is_late() {
        const PACKETS: usize = 100_000;
        let (mut file, mut places) = (Vec::new(), Vec::new());
        let sets = [
            parameter_set(Some(1)),
            parameter_set(Some(6)),
            parameter_set(None),
            sized_parameter_set("010", Some(1)),
        ];
        for set in sets {
            let sample = [&set[..], &[0, 0, 1, 0x65, 0x88]].concat();
            places.push((file.len(), sample.len() as u64));
            file.extend(sample);
        }
        let search = |used: usize, delay, late: &dyn Fn() -> bool| {
            let packets = (0..PACKETS).map(|index| {
                let place = if index + 1 == PACKETS {
                    3
                } else {
                    index % used
                };
                let (offset, size) = places[place];
                packet(offset, size, index as i64, true)
            });
            let video = h264(packets.collect());
            let counting = crate::follow::Counting {
                delay,
                full_format: true,
                one_shape: true,
                reads_on: true,
            };
            let source = &mut SliceSource::new(&file);
            let initial = video.opening_color(source, false);
            video.color_changes(source, (0, at(0)), initial, counting, (0, 2), late)
        };
        let begun = std::time::Instant::now();
        let changes = search(2, 0, &|| false).unwrap();
        assert!(changes.len() > PACKETS - 5, "{}", changes.len());
        assert!(search(3, 32_766, &|| false).is_some());
        assert!(begun.elapsed().as_secs() < 30, "{:?}", begun.elapsed());
        let asked = Cell::new(0);
        let late = || asked.replace(asked.get() + 1) == PACKETS / 2;
        assert!(search(2, 0, &late).is_none());
        assert_eq!(asked.get(), PACKETS / 2 + 1);
        // While it looks for another size.
        asked.set(0);
        let late = || asked.replace(asked.get() + 1) == PACKETS + PACKETS / 2;
        assert!(search(2, 0, &late).is_none());
    }
}
