//! The colours of a stream whose matrix or range changes, and those that FFmpeg
//! converts all its pictures to (`docs/design/frame-output.md`, "A change of
//! matrix or range").

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use coreav_decode::{Codec, DecoderInfo};
use coreav_frame::{ColorInfo, Frame, Picture, PixelFormat};
use coreav_isobmff::Source;

use crate::{Given, StreamPacket, VideoStream};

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

/// What [`VideoStream::color_changes`] has to know of the video and the output.
#[derive(Clone, Copy, Debug)]
pub struct Counting {
    /// As many pictures are reordered.
    pub delay: usize,
    /// FFmpeg names another pixel format for full range: 8-bit H.264 and HEVC.
    pub full_format: bool,
    /// The output can't follow pictures of another size or pixel format.
    pub one_shape: bool,
    /// The output decodes one picture past the end.
    pub reads_on: bool,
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
        let applied = match first.color {
            Some(_) => self.color_after(&first, initial),
            None => self.configured_tags(initial).0,
        };
        let container = |own| container_states(codec, own, applied);
        let open = encodes && applied.full_range.is_none();
        let late = starts.iter().filter(|&&index| index > 0).any(|&index| {
            let start = self.read_start(source, index).unwrap_or_default();
            let matrix = start.color.and_then(|color| color.matrix);
            matches!(matrix, None | Some(2)) || start.color != first.color
        });
        read && (late || open || first.color.is_some_and(container))
    }

    /// The packets whose pictures FFmpeg gives in another matrix or range than
    /// the pictures shown before them, where it starts as
    /// [`StatedColors::new`] says. It then counts a limit of the input anew.
    /// The last `delay` pictures before a change, as many as are reordered, have
    /// the new matrix and range already where they state none.
    /// Only those that can move the end of the pictures from `start` ticks
    /// after the first one on that `length` ticks hold, and for an output of
    /// `one_shape` only those that don't move it past the first picture of
    /// another one. `None` where it is `late` before all are found.
    ///
    /// Until a picture states a matrix or range, FFmpeg has those that it found
    /// when it opened the file. How many packets it decodes for that depends on
    /// every track, in AV1 and in H.264 without reordered pictures, so the first
    /// ones stated there are never a change.
    pub fn color_changes<S: Source>(
        &self,
        source: &mut S,
        (first, given): (usize, Given),
        counting: Counting,
        (start, length): (i128, i128),
        late: &dyn Fn() -> bool,
    ) -> Option<BTreeSet<usize>> {
        // FFmpeg drops a first frame that starts before the edit list does.
        let edit = self.presentation.map_or(i64::MIN, |window| window.start);
        let shown = |packet: &&StreamPacket| packet.presented && packet.pts >= edit;
        let times = || self.packets.iter().filter(shown).map(|p| i128::from(p.pts));
        let from = times().min().unwrap_or(0).saturating_add(start);
        let from = times().filter(|pts| *pts >= from).min().unwrap_or(from);
        let mut end = from.saturating_add(length);
        let Counting {
            delay, full_format, ..
        } = counting;
        let unsure = match self.stream.codec {
            Codec::Av1 => true,
            codec => codec == Codec::H264 && delay == 0,
        };
        let initial = match unsure {
            true => self.container_color,
            false => self.opened_color(source),
        };
        let mut colors = StatedColors::read(self, source, false, first, given, initial);
        let counted = |color: ColorInfo| (color.matrix, color.full_range);
        let mut before = counted(colors.tags.0);
        // The last pictures before a change can lie past the end.
        let mut past = 0usize;
        // FFmpeg gives the pictures before a keyframe first, also where joined
        // parts overlap and some of them have a later time.
        let (mut run, mut latest) = (0usize, None);
        let mut runs = BTreeMap::new();
        let (mut changed, mut read) = (false, first);
        for (index, packet) in self.packets.iter().enumerate().skip(first) {
            if packet.keyframe && past > delay {
                break;
            }
            if packet.keyframe && late() {
                return None;
            }
            read = index;
            let (now, _) = colors.note(self, source, index);
            if packet.keyframe && counted(now) != std::mem::replace(&mut before, counted(now)) {
                end = end.max(i128::from(packet.pts).saturating_add(length));
                past = 0;
                changed = true;
            }
            if packet.keyframe && latest >= Some(packet.pts) {
                run = run.saturating_add(1);
                latest = None;
            }
            if packet.presented {
                latest = latest.max(Some(packet.pts));
                runs.insert(index, run);
                if i128::from(packet.pts) >= end {
                    past = past.saturating_add(1);
                }
            }
        }
        let other = match counting.one_shape && changed {
            true => self.another_shape(source, first..=read, late)?,
            false => None,
        };
        // The last picture before the first one of another shape.
        let before_other = other.and_then(|other| times().filter(|pts| *pts < other).max());
        let stated = |color: ColorInfo| color.matrix.filter(|matrix| *matrix != 2);
        let given = |(key, (tags, _)): (&(i64, usize), &(Tags, bool))| {
            (*key, stated(tags.0), tags.0.full_range, tags.0.matrix)
        };
        let mut shown: Vec<_> = colors.all.iter().map(given).collect();
        shown.sort_by_key(|(key, ..)| runs.get(&key.1));
        // What the next picture that states a matrix or range has, as far as
        // `delay` pictures on.
        let mut ahead = Vec::with_capacity(shown.len());
        let (mut matrices, mut ranges) = (None, None);
        for (place, &(_, matrix, range, _)) in shown.iter().enumerate().rev() {
            matrices = matrix.map(|matrix| (place, matrix)).or(matrices);
            ranges = range.map(|range| (place, range)).or(ranges);
            let near = |at: usize| at.saturating_sub(place) <= delay;
            ahead.push((
                matrices.filter(|(at, _)| near(*at)).map(|found| found.1),
                ranges.filter(|(at, _)| near(*at)).map(|found| found.1),
            ));
        }
        let mut before: Option<(Option<u8>, Option<bool>, Option<bool>)> = None;
        let mut unknown = (unsure, unsure);
        let (mut last, mut full) = (2, None);
        let mut changes = BTreeSet::new();
        let (mut end, mut ended) = (from.saturating_add(length), false);
        let pictures = shown.iter().zip(ahead.into_iter().rev());
        for (&((time, index), _, range, code), (next_matrix, next_range)) in pictures {
            // H.264 takes the other format on only with another matrix,
            // also with one that is named as unspecified.
            let renewed = code.is_some_and(|code| code != last);
            if full.is_none() || renewed || self.stream.codec != Codec::H264 {
                full = Some(range == Some(true));
            }
            last = code.unwrap_or(last);
            let now = (next_matrix, next_range, full.filter(|_| full_format));
            let found = (unknown.0 && now.0.is_some(), unknown.1 && now.1.is_some());
            unknown = (unknown.0 && !found.0, unknown.1 && !found.1);
            if before.replace(now).is_some_and(|before| {
                before.0 != now.0 && !found.0
                    || before.1 != now.1 && !found.1
                    || before.2 != now.2 && found == (false, false)
            }) {
                let until = i128::from(time).saturating_add(length);
                if !ended {
                    let reached =
                        |other| until > other || counting.reads_on && before_other < Some(until);
                    if other.is_some_and(reached) {
                        break;
                    }
                    end = until;
                }
                changes.insert(index);
            } else {
                ended |= i128::from(time) >= end;
            }
        }
        Some(changes)
    }

    /// When the first picture from that one of `packets` on is shown whose sync
    /// sample states another size or pixel format than the one before. `None`
    /// where it is `late` before that is known.
    fn another_shape<S: Source>(
        &self,
        source: &mut S,
        packets: RangeInclusive<usize>,
        late: &dyn Fn() -> bool,
    ) -> Option<Option<i128>> {
        let mut shape = self.configured_start();
        for index in packets.clone() {
            if !self
                .packets
                .get(index)
                .is_some_and(|packet| packet.keyframe)
            {
                continue;
            }
            if late() {
                return None;
            }
            let start = self.read_start(source, index).unwrap_or_default();
            let now = (start.size.or(shape.size), start.format.or(shape.format));
            let changed = now.0 != shape.size && shape.size.is_some()
                || now.1 != shape.format && shape.format.is_some();
            if index > *packets.start() && changed {
                let rest = self.packets.iter().skip(index);
                let rest = rest.filter(|packet| packet.presented);
                return Some(rest.map(|packet| i128::from(packet.pts)).min());
            }
            (shape.size, shape.format) = now;
        }
        Some(None)
    }

    /// The times of the pictures of `packets`, each with how many others of its
    /// time come before it from packet `first` on.
    pub fn among_equal_times(
        &self,
        packets: &BTreeSet<usize>,
        first: usize,
    ) -> BTreeSet<(i64, usize)> {
        let mut before = BTreeMap::<i64, usize>::new();
        let shown = self.packets.iter().enumerate().skip(first);
        let shown = shown.filter(|(_, packet)| !packets.is_empty() && packet.presented);
        shown
            .filter_map(|(index, packet)| {
                let count = before.entry(packet.pts).or_default();
                let place = (packet.pts, *count);
                *count = count.saturating_add(1);
                packets.contains(&index).then_some(place)
            })
            .collect()
    }
}

/// The matrix and range that FFmpeg applies to each picture, which the sync
/// samples state.
pub struct StatedColors {
    /// By the time at which the picture is shown and its packet, and whether the
    /// colours that the decoder states for it count.
    all: BTreeMap<(i64, usize), (Tags, bool)>,
    /// The entry of `all` for the frame that came last. A packet can give
    /// several frames of its time.
    last: Option<((i64, usize), (Tags, bool))>,
    /// Those before the first sync sample states any.
    initial: ColorInfo,
    /// Those where decoding starts at a sync sample that states none.
    configured: Tags,
    /// Those until a sync sample states others.
    tags: Tags,
    /// The packet that FFmpeg starts to decode at, where no other has stated any.
    first: usize,
    /// [`VideoStream::first_given`] after it, and the colours here and there.
    given: usize,
    later: Option<[Tags; 2]>,
    /// As [`states_colors`] says.
    by_decoder: bool,
    /// The decoder got a parameter set that FFmpeg, starting at a later packet,
    /// hasn't read.
    ahead: bool,
}

impl StatedColors {
    /// For the frames of `decoder`, where FFmpeg decodes `video` from
    /// packet `first` on, gives pictures as `given` says, and starts with the
    /// colours `initial`.
    pub fn new<S: Source>(
        video: &VideoStream,
        source: &mut S,
        decoder: &DecoderInfo,
        first: usize,
        given: Given,
        initial: ColorInfo,
    ) -> Self {
        let by_decoder = states_colors(video.stream.codec, decoder);
        Self::read(video, source, by_decoder, first, given, initial)
    }

    fn read<S: Source>(
        video: &VideoStream,
        source: &mut S,
        by_decoder: bool,
        first: usize,
        given: Given,
        initial: ColorInfo,
    ) -> Self {
        let configured = video.configured_tags(initial);
        let later = (given.packet > first).then(|| {
            let start = video.read_start(source, given.packet).unwrap_or_default();
            let color = video.color_after(&start, initial);
            let own = video.read_start(source, first).unwrap_or_default();
            let (before, pixels) = match own.color {
                Some(_) => (video.color_after(&own, initial), own.pixel_aspect),
                None => configured,
            };
            let full_range = before.full_range;
            let there = match given.early {
                true => (
                    ColorInfo {
                        full_range,
                        ..color
                    },
                    pixels,
                ),
                false => (color, start.pixel_aspect),
            };
            [(before, pixels), there]
        });
        Self {
            all: BTreeMap::new(),
            last: None,
            initial,
            configured,
            tags: configured,
            first,
            given: given.packet,
            later,
            by_decoder,
            ahead: false,
        }
    }

    /// Whether the decoder states the colours of each picture itself. Another
    /// one can name those of the first picture for all of them.
    pub fn by_decoder(&self) -> bool {
        self.by_decoder
    }

    /// The colours where decoding starts, and those of the first picture that
    /// FFmpeg gives, where that is a later one.
    pub fn later(&self) -> Option<[Tags; 2]> {
        self.later
    }

    /// Notes the colours of the picture of packet `index`, which is about to be
    /// decoded, and returns them.
    pub fn note<S: Source>(&mut self, video: &VideoStream, source: &mut S, index: usize) -> Tags {
        let Some(packet) = video.packets.get(index) else {
            return self.tags;
        };
        if index == self.first {
            self.tags = self.configured;
            self.ahead = index > 0;
        }
        if packet.keyframe {
            // Decoding reports a sample that can't be read.
            let start = video.read_start(source, index).unwrap_or_default();
            if index == self.first && start.color.is_some() {
                self.tags = (self.initial, None);
            }
            self.tags.0 = video.color_after(&start, self.tags.0);
            if start.color.is_some() {
                self.tags.1 = start.pixel_aspect;
                self.ahead = false;
            }
        }
        let open = matches!(self.tags.0.matrix, None | Some(2));
        let before = open && (self.first..self.given).contains(&index);
        let later = self.later.filter(|_| before).map(|[_, later]| later);
        let tags = later.unwrap_or(self.tags);
        if packet.presented {
            let counts = !self.ahead && later.is_none();
            self.all.insert((packet.pts, index), (tags, counts));
        }
        tags
    }

    /// Gives `frame` the matrix and range of its picture, and returns what the
    /// file states for it, and whether its packet comes before the one that
    /// FFmpeg gives pictures from. Pictures of one time come in the order of their packets.
    pub fn apply(&mut self, frame: &mut Frame) -> Option<(Tags, bool)> {
        let pts = frame.pts?;
        let mut same = self.all.range((pts, 0)..=(pts, usize::MAX));
        if let Some((&key, &value)) = same.next() {
            self.all.remove(&key);
            self.last = Some((key, value));
        }
        let (key, (tags, counts)) = self.last.filter(|(key, _)| key.0 == pts)?;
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
        Some((tags, key.1 < self.given))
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

    /// Starts with the frame of the second colours, which comes after undecoded
    /// ones of the first, as [`StatedColors::later`] says.
    pub fn start(&mut self, [before, first]: [Tags; 2], format: PixelFormat) {
        self.before = before;
        self.target = Some(before.0);
        self.follow(first, format);
        self.target = Some(self.before.0);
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
                last: None,
                initial: ColorInfo::default(),
                configured: Tags::default(),
                tags: Tags::default(),
                first: 0,
                given: 0,
                later: None,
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
            let tags = (of(6, true), Some((4, 3)));
            assert_eq!(colors.apply(&mut frame), Some((tags, false)));
            assert_eq!(frame.color, of(matrix, true));
        }
    }
}
