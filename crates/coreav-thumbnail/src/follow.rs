//! The colours of a stream whose matrix or range changes, and those that FFmpeg
//! converts all its pictures to (`docs/design/frame-output.md`, "A change of
//! matrix or range").

use std::collections::BTreeMap;

use coreav_decode::{Codec, DecoderInfo};
use coreav_frame::{ColorInfo, Frame, Picture, PixelFormat};
use coreav_isobmff::Source;

use crate::VideoStream;

/// The colours of a picture, and the width and height of a pixel in H.264.
pub type Tags = (ColorInfo, Option<(u16, u16)>);

/// Whether only the container states the matrix or range in `applied`, where the
/// video itself states `own`. HEVC without a range is limited whatever the
/// container says (ITU-T H.265, E.3.1).
fn container_states(codec: Codec, own: ColorInfo, applied: ColorInfo) -> bool {
    let unstated = |color: ColorInfo| matches!(color.matrix, None | Some(2));
    let ranged = own.full_range.is_none() && applied.full_range.is_some();
    codec != Codec::Hevc && ranged || unstated(own) && !unstated(applied)
}

/// Whether a decoder states with each picture what its parameter sets do. FFmpeg
/// names the colours of the first picture for all of them.
fn states_colors(codec: Codec, decoder: &DecoderInfo) -> bool {
    codec == Codec::H264 && !decoder.fell_back()
}

impl VideoStream {
    /// Whether FFmpeg as the decoder doesn't know the colours that every frame
    /// is converted to: only the container states them, or decoding starts at a
    /// later packet of `starts` that doesn't state those of the first one. For
    /// what it `encodes`, FFmpeg takes an unstated range for limited, which it
    /// doesn't as the decoder. `initial` is [`Self::opening_color`].
    /// Never for a codec whose colours the sync samples aren't read for.
    pub fn needs_own_colors<S: Source>(
        &self,
        source: &mut S,
        initial: ColorInfo,
        starts: &[usize],
        encodes: bool,
    ) -> bool {
        let codec = self.stream.codec;
        let read = matches!(
            codec,
            Codec::H264 | Codec::Hevc | Codec::Av1 | Codec::Vp9 | Codec::Vp8 | Codec::ProRes
        );
        let first = self.read_start(source, 0).unwrap_or_default();
        let applied = self.color_after(&first, initial);
        let container = |own| container_states(codec, own, applied);
        let open = encodes && applied.full_range.is_none();
        let late = starts.iter().filter(|&&index| index > 0).any(|&index| {
            let start = self.read_start(source, index).unwrap_or_default();
            let matrix = start.color.and_then(|color| color.matrix);
            matches!(matrix, None | Some(2)) || start.color != first.color
        });
        read && (late || open || first.color.is_some_and(container))
    }
}

/// The matrix and range that FFmpeg applies to each picture, which the sync
/// samples state.
pub struct StatedColors {
    /// By the time at which the picture is shown and its packet, and whether the
    /// colours that the decoder states for it count.
    all: BTreeMap<(i64, usize), (Tags, bool)>,
    /// Those before the first sync sample states any.
    initial: ColorInfo,
    /// Those until a sync sample states others.
    tags: Tags,
    /// The packet that FFmpeg starts to decode at, where no other has stated any.
    first: usize,
    /// As [`states_colors`] says.
    by_decoder: bool,
    /// The decoder got a parameter set that FFmpeg, starting at a later packet,
    /// hasn't read.
    ahead: bool,
}

impl StatedColors {
    /// For the frames of `decoder`, where FFmpeg decodes `video` from packet
    /// `first` on and starts with the colours `initial`.
    pub fn new(
        video: &VideoStream,
        decoder: &DecoderInfo,
        first: usize,
        initial: ColorInfo,
    ) -> Self {
        Self {
            all: BTreeMap::new(),
            initial,
            tags: (initial, None),
            first,
            by_decoder: states_colors(video.stream.codec, decoder),
            ahead: false,
        }
    }

    /// Whether the decoder states the colours of each picture itself. Another
    /// one can name those of the first picture for all of them.
    pub fn by_decoder(&self) -> bool {
        self.by_decoder
    }

    /// Notes the colours of the picture of packet `index`, which is about to be
    /// decoded, and returns them.
    pub fn note<S: Source>(&mut self, video: &VideoStream, source: &mut S, index: usize) -> Tags {
        let Some(packet) = video.packets.get(index) else {
            return self.tags;
        };
        if index == self.first {
            self.tags = (self.initial, None);
            self.ahead = index > 0;
        }
        if packet.keyframe {
            // Decoding reports a sample that can't be read.
            let start = video.read_start(source, index).unwrap_or_default();
            self.tags.0 = video.color_after(&start, self.tags.0);
            if start.color.is_some() {
                self.tags.1 = start.pixel_aspect;
                self.ahead = false;
            }
        }
        if packet.presented {
            self.all
                .insert((packet.pts, index), (self.tags, !self.ahead));
        }
        self.tags
    }

    /// Gives `frame` the matrix and range of its picture, and returns what the
    /// file states for it. Pictures of one time come in the order of their
    /// packets.
    pub fn apply(&mut self, frame: &mut Frame) -> Option<Tags> {
        let pts = frame.pts?;
        let mut same = self.all.range((pts, 0)..=(pts, usize::MAX));
        let (&key, &(tags, counts)) = same.next()?;
        if same.next().is_some() {
            self.all.remove(&key);
        }
        let (color, _) = tags;
        if self.by_decoder && !counts {
            frame.color.matrix = None;
            frame.color.full_range = None;
        }
        if !self.by_decoder || frame.color.matrix.is_none() {
            frame.color.matrix = color.matrix;
        }
        if !self.by_decoder || frame.color.full_range.is_none() {
            frame.color.full_range = color.full_range.or(frame.color.full_range);
        }
        Some(tags)
    }
}

/// The matrix and range that FFmpeg converts every frame to: those of the first
/// decoded frame, or the first ones stated after it.
pub struct FirstColors {
    codec: Codec,
    /// Whether the decoder has converted the frames.
    converted: bool,
    /// The colours of the frame decoded last, and the shape of its pixels.
    before: Tags,
    target: Option<ColorInfo>,
}

impl FirstColors {
    /// For a stream of `codec`, whose frames the decoder may have `converted`.
    pub fn new(codec: Codec, converted: bool) -> Self {
        Self {
            codec,
            converted,
            before: Tags::default(),
            target: None,
        }
    }

    /// The colours of the next decoded frame, which states `tags`, and those that
    /// FFmpeg converts it to.
    pub fn follow(&mut self, tags: Tags, format: PixelFormat) -> [ColorInfo; 2] {
        let ((before, shape), (mut now, pixels)) = (self.before, tags);
        let target = self.target.get_or_insert(now);
        if matches!(target.matrix, None | Some(2)) {
            target.matrix = now.matrix;
        }
        target.full_range = target.full_range.or(now.full_range);
        // FFmpeg misses this change of 8-bit H.264 if nothing else changes.
        let matrix = |color: ColorInfo| color.matrix.filter(|matrix| *matrix != 2);
        let missed = self.codec == Codec::H264
            && format.depth() == 8
            && matrix(before) == matrix(now)
            && shape == pixels
            && (before.full_range, now.full_range) == (Some(true), Some(false))
            && !Picture::recolors(format, &before, target);
        if missed {
            now = before;
        }
        self.before = (now, pixels);
        [if self.converted { *target } else { now }, *target]
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use coreav_decode::{BackendKind, Isolation};
    use coreav_frame::Chroma;

    #[test]
    fn only_a_container_states_what_the_decoder_cannot_know() {
        let color = |matrix, full_range| ColorInfo {
            matrix,
            full_range,
            ..ColorInfo::default()
        };
        let limited = color(None, Some(false));
        let stated = color(Some(1), Some(false));
        for (codec, own, applied, expected) in [
            (Codec::H264, color(None, None), limited, true),
            (Codec::Hevc, color(None, None), limited, false),
            (Codec::Hevc, color(Some(1), None), stated, false),
            (Codec::H264, limited, limited, false),
            (Codec::H264, limited, stated, true),
        ] {
            let states = container_states(codec, own, applied);
            assert_eq!(states, expected, "{codec:?} {own:?} {applied:?}");
        }
    }

    #[test]
    fn raw_frames_follow_the_first_matrix_and_range_that_the_video_states() {
        let color = |(matrix, full)| ColorInfo {
            matrix,
            full_range: Some(full),
            ..ColorInfo::default()
        };
        let (tv, pc) = (false, true);
        // The colours that the pictures state, and those they have and get.
        let followed = |codec, depth, stated: &[(Option<u8>, bool)]| {
            let mut first = FirstColors::new(codec, false);
            let format = PixelFormat::Yuv {
                chroma: Chroma::Cs420,
                depth,
            };
            let follow = |stated: &_| {
                let colors = first.follow((color(*stated), None), format);
                colors.map(|c| (c.matrix, c.full_range.unwrap()))
            };
            stated.iter().map(follow).collect::<Vec<_>>()
        };
        let (one, six, open) = (Some(1), Some(6), Some(2));
        let changes = [(one, tv), (six, tv), (one, pc)];
        let all = changes.map(|own| [own, (one, tv)]);
        assert_eq!(followed(Codec::H264, 8, &changes), all);
        // The first matrix stated counts, and the start stays.
        assert_eq!(
            followed(Codec::Vp9, 8, &[(open, tv), (one, tv), (six, tv)]),
            [
                [(open, tv), (open, tv)],
                [(one, tv), (one, tv)],
                [(six, tv), (one, tv)]
            ]
        );
        // FFmpeg misses only this change of 8-bit H.264.
        let limited = [(one, pc), (one, tv), (one, tv)];
        let missed = [[(one, pc), (one, pc)]; 3];
        let seen = [missed[0], [(one, tv), (one, pc)], [(one, tv), (one, pc)]];
        assert_eq!(followed(Codec::H264, 8, &limited), missed);
        assert_eq!(followed(Codec::H264, 10, &limited), seen);
        assert_eq!(followed(Codec::Hevc, 8, &limited), seen);
        let back = [(one, tv), (one, pc), (one, tv)];
        assert_eq!(
            followed(Codec::H264, 8, &back),
            back.map(|own| [own, (one, tv)])
        );
        // Neither part names a matrix.
        assert_eq!(
            followed(Codec::H264, 8, &[(None, pc), (open, tv)]),
            [[(None, pc), (None, pc)], [(None, pc), (open, pc)]]
        );
        let both = [(one, pc), (six, tv)];
        assert_eq!(
            followed(Codec::H264, 8, &both),
            [missed[0], [(six, tv), (one, pc)]]
        );
    }

    /// The parameter sets of a picture can lie where the start of its keyframe
    /// isn't read.
    #[test]
    fn colours_that_a_decoder_states_come_before_those_read_from_the_file() {
        let of = |matrix, range| ColorInfo {
            matrix: Some(matrix),
            full_range: Some(range),
            ..ColorInfo::default()
        };
        for (backend, codec, matrix) in [
            (BackendKind::Native, Codec::H264, 1),
            (BackendKind::Native, Codec::Hevc, 6),
            (BackendKind::Fallback, Codec::H264, 6),
        ] {
            let info = DecoderInfo {
                backend,
                isolation: Isolation::InProcess,
                decoder: String::new(),
            };
            let mut colors = StatedColors {
                all: BTreeMap::from([((0, 0), ((of(6, true), Some((4, 3))), true))]),
                initial: ColorInfo::default(),
                tags: Tags::default(),
                first: 0,
                by_decoder: states_colors(codec, &info),
                ahead: false,
            };
            let mut frame = Frame {
                pts: Some(0),
                color: of(1, true),
                pixels: Picture::zeroed(16, 16, PixelFormat::YUV420P)
                    .unwrap()
                    .into(),
            };
            assert_eq!(colors.apply(&mut frame), Some((of(6, true), Some((4, 3)))));
            assert_eq!(frame.color, of(matrix, true));
        }
    }
}
