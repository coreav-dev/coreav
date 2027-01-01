//! What a sync sample states before its first picture: its size, how it is
//! stored, its colour, and a turn or mirror for display. Unlike [`crate::frames::read_frame`], which bounds
//! every size of a whole frame, this reads only the bytes given.

use crate::access::sei_value;
use crate::bitstream::{Samples, leb128, with_parameter_set_rbsp};
use crate::bytes::Bits;
use crate::codec::Color;
use crate::frames::FrameFormat;
use crate::size::{
    Sequence, Size, Vp9Size, av1_key_frame_size, av1_sequence, av1_stored, avc_sequence,
    configured_sequences, hevc_sequence, prores_size, vp8_size, vp9_samples, vp9_size,
};
use crate::{Error, FourCc};

/// How a message asks to show a picture (ITU-T H.264 D.2.27, ITU-T H.265
/// D.3.17): mirrored, then turned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayOrientation {
    /// Left and right change places.
    pub mirrored: bool,
    /// Top and bottom change places.
    pub flipped: bool,
    /// The turn anticlockwise after that, in 1/65536 of a full one.
    pub anticlockwise: u16,
}

/// What a sync sample states before its first picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SampleStart {
    /// The size of the pictures from here on: an H.264 or HEVC sequence
    /// parameter set's after cropping, or a key frame's. `None` when the
    /// sample doesn't state one, or states several.
    pub size: Option<Size>,
    /// How the pictures are stored. ProRes doesn't give it.
    pub samples: Option<Samples>,
    /// The colour of a sequence parameter set or an AV1 sequence header.
    pub color: Option<Color>,
    /// The width and height of a pixel that the first H.264 set states.
    pub pixel_aspect: Option<(u16, u16)>,
    /// What the last H.264 or HEVC display orientation message asks for,
    /// unless it cancels earlier ones.
    pub orientation: Option<DisplayOrientation>,
    /// An H.264 or HEVC message says that decoding from here gives right
    /// pictures only some pictures later (ITU-T H.264 D.2.8, ITU-T H.265
    /// D.3.8, a recovery point): in H.264 after so many reference pictures. 0
    /// if they are right at once.
    pub refresh: u32,
    /// No later picture references the first one, in H.264.
    pub unreferenced: bool,
    /// Several parameter sets state different things, so that `size`,
    /// `samples` and `color` are unknown.
    pub disagrees: bool,
    /// The bytes given end before the first picture. `size` and `samples` are
    /// then unknown.
    pub cut: bool,
}

impl SampleStart {
    /// Which of several sets a picture uses isn't known.
    fn with(self, sequences: &[Sequence]) -> Self {
        let first = sequences.first().copied().unwrap_or_default();
        let disagrees = sequences.iter().any(|other| !first.agrees(other));
        let stated = if disagrees {
            Sequence::default()
        } else {
            first
        };
        Self {
            size: stated.size,
            samples: stated.samples,
            color: stated.color,
            pixel_aspect: stated.pixel_aspect,
            disagrees,
            ..self
        }
    }
}

/// What an `avcC`, `hvcC` or `av1C` record states for the pictures until a
/// sample states it again.
pub fn configured_start(kind: FourCc, record: &[u8]) -> SampleStart {
    SampleStart::default().with(&configured_sequences(&kind.0, record))
}

/// Reads the first bytes of a sync sample, `head`. NAL units after a length
/// of other than 1 to 4 bytes are an error.
pub fn sample_start(format: FrameFormat, head: &[u8]) -> Result<SampleStart, Error> {
    if let FrameFormat::H264 { length_size } | FrameFormat::Hevc { length_size } = format {
        if !(1..=4).contains(&length_size) {
            return Err(Error::Unsupported {
                reason: "NAL unit lengths of other than 1 to 4 bytes",
            });
        }
    }
    let frame = |size: Option<Option<Size>>, samples: Option<Samples>| SampleStart {
        size: size.flatten(),
        samples,
        cut: size.is_none(),
        ..SampleStart::default()
    };
    Ok(match format {
        FrameFormat::H264 { length_size } => nal_start(head, Some(length_size), avc_unit),
        FrameFormat::H264AnnexB => nal_start(head, None, avc_unit),
        FrameFormat::Hevc { length_size } => nal_start(head, Some(length_size), hevc_unit),
        FrameFormat::HevcAnnexB => nal_start(head, None, hevc_unit),
        FrameFormat::Av1 => av1_start(head),
        FrameFormat::Vp8 => {
            let samples = Samples {
                chroma_format: 1,
                depth: 8,
            };
            frame(vp8_size(head), Some(samples))
        }
        FrameFormat::Vp9 => {
            let size = vp9_size(head).map(|size| match size {
                Vp9Size::Coded(size) => Some(size),
                Vp9Size::Earlier => None,
            });
            frame(size, vp9_samples(head))
        }
        FrameFormat::ProRes => frame(prores_size(head).map(Some), None),
    })
}

const CUT: SampleStart = SampleStart {
    size: None,
    samples: None,
    color: None,
    pixel_aspect: None,
    orientation: None,
    refresh: 0,
    unreferenced: false,
    disagrees: false,
    cut: true,
};

/// What [`nal_start`] does with a NAL unit.
enum Unit {
    /// Whether no other picture references it, as far as its header tells.
    Picture(bool),
    Sequence(fn(&[u8]) -> Sequence),
    /// Supplemental enhancement information after so many header bytes.
    Messages(usize),
    Other,
}

fn avc_unit(header: u8) -> Unit {
    match header & 0x1f {
        1..=5 => Unit::Picture(header & 0x60 == 0),
        6 => Unit::Messages(1),
        7 => Unit::Sequence(avc_sequence),
        _ => Unit::Other,
    }
}

fn hevc_unit(header: u8) -> Unit {
    match (header >> 1) & 0x3f {
        0..=31 => Unit::Picture(false),
        33 => Unit::Sequence(hevc_sequence),
        39 => Unit::Messages(2),
        _ => Unit::Other,
    }
}

fn nal_start(head: &[u8], length_size: Option<u8>, kind: fn(u8) -> Unit) -> SampleStart {
    let mut start = SampleStart::default();
    // The first one, and the last that differs from it.
    let mut sequences: Option<[Sequence; 2]> = None;
    let mut rest = head;
    while let Some((unit, after)) = next_unit(rest, length_size) {
        match unit.first().map(|header| kind(*header)) {
            None | Some(Unit::Other) => {}
            Some(Unit::Picture(unreferenced)) => {
                start.unreferenced = unreferenced;
                return start.with(sequences.as_ref().map_or(&[], |both| both));
            }
            // A unit that ends with the bytes given may go on after them.
            Some(_) if after.is_none() => break,
            Some(Unit::Sequence(read)) => {
                let sequence = read(unit);
                let [first, other] = sequences.get_or_insert([sequence; 2]);
                if !first.agrees(&sequence) {
                    *other = sequence;
                }
            }
            Some(Unit::Messages(header)) => {
                let messages = unit.get(header..).unwrap_or_default();
                with_parameter_set_rbsp(messages, |messages| asked(messages, &mut start));
            }
        }
        let Some(after) = after else { break };
        rest = after;
    }
    // Whole parameter sets before the cut still state the colour.
    let stated = start.with(sequences.as_ref().map_or(&[], |both| both));
    SampleStart {
        size: None,
        samples: None,
        cut: true,
        ..stated
    }
}

/// The first NAL unit of `data`, and what follows it if `data` holds that.
fn next_unit(data: &[u8], length_size: Option<u8>) -> Option<(&[u8], Option<&[u8]>)> {
    let Some(length_size) = length_size else {
        let code = |data: &[u8]| data.windows(3).position(|code| code == [0, 0, 1]);
        let unit = data.get(code(data)?.checked_add(3)?..)?;
        return Some(match code(unit) {
            Some(end) => (unit.get(..end)?, unit.get(end..)),
            None => (unit, None),
        });
    };
    let (length, rest) = data.split_at_checked(usize::from(length_size))?;
    let length = (length.iter()).fold(0usize, |length, b| (length << 8) | usize::from(*b));
    Some(match rest.split_at_checked(length) {
        Some((unit, after)) => (unit, Some(after)),
        None => (rest, None),
    })
}

/// Reads the display orientation messages (type 47) and the recovery point
/// messages (type 6) of supplemental enhancement information into `start`. A
/// recovery point starts with an Exp-Golomb code of how many pictures come
/// before the first right one.
fn asked(messages: &[u8], start: &mut SampleStart) {
    let mut at = 0usize;
    while messages.get(at).is_some_and(|b| *b != 0x80) {
        let Some(kind) = sei_value(messages, &mut at) else {
            break;
        };
        let Some(size) = sei_value(messages, &mut at) else {
            break;
        };
        let next = usize::try_from(size).ok().and_then(|n| at.checked_add(n));
        let Some(next) = next else {
            break;
        };
        // One that goes on after the bytes given is read as far as it is here.
        let end = next.min(messages.len());
        let payload = messages.get(at..end).unwrap_or_default();
        match kind {
            47 => start.orientation = orientation(payload),
            6 if !payload.is_empty() => {
                let pictures = Bits::new(payload).ue().unwrap_or(u32::MAX);
                start.refresh = start.refresh.max(pictures);
            }
            _ => {}
        }
        at = next;
    }
}

/// A cancel flag, two mirror flags and 16 bits of angle.
fn orientation(payload: &[u8]) -> Option<DisplayOrientation> {
    let [a, b, c, ..] = *payload else {
        return None;
    };
    (a & 0x80 == 0).then_some(DisplayOrientation {
        mirrored: a & 0x40 != 0,
        flipped: a & 0x20 != 0,
        anticlockwise: u16::from_be_bytes([(a << 3) | (b >> 5), (b << 3) | (c >> 5)]),
    })
}

/// AV1 specification 5.3 and 5.9.1: the sequence header, then the frame.
fn av1_start(head: &[u8]) -> SampleStart {
    let mut sequence = None;
    let mut stored = Vec::new();
    let mut at = 0usize;
    loop {
        let Some(header) = head.get(at) else {
            return CUT;
        };
        let extension = usize::from(header & 0x04 != 0);
        let Some(mut payload) = at.checked_add(1 + extension) else {
            return CUT;
        };
        let end = if header & 0x02 == 0 {
            None
        } else {
            let size = leb128(head, &mut payload).and_then(|size| usize::try_from(size).ok());
            let Some(end) = size.and_then(|size| payload.checked_add(size)) else {
                return CUT;
            };
            Some(end)
        };
        let bytes = head.get(payload..).unwrap_or_default();
        let bytes = end.map_or(bytes, |end| head.get(payload..end).unwrap_or(bytes));
        match (header >> 3) & 0x0f {
            1 => {
                sequence = av1_sequence(bytes);
                stored.push(av1_stored(bytes));
            }
            3 | 6 => {
                let size = (sequence.as_ref()).and_then(|s| av1_key_frame_size(s, bytes));
                return SampleStart {
                    size,
                    cut: size.is_none() && sequence.is_some(),
                    ..SampleStart::default().with(&stored)
                };
            }
            _ => {}
        }
        let Some(end) = end else { return CUT };
        at = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::size::tests::{F, avc_sps, pack};

    fn sized(units: &[&[u8]]) -> Vec<u8> {
        let unit = |unit: &&[u8]| {
            let length = u32::try_from(unit.len()).unwrap().to_be_bytes();
            [&length[..], unit].concat()
        };
        units.iter().flat_map(unit).collect()
    }

    fn sample_start(format: FrameFormat, head: &[u8]) -> SampleStart {
        super::sample_start(format, head).unwrap()
    }

    #[test]
    fn nal_unit_lengths_have_one_to_four_bytes() {
        let bytes = [0, 0, 0, 1, 0x65];
        for length_size in 0..=u8::MAX {
            for format in [
                FrameFormat::H264 { length_size },
                FrameFormat::Hevc { length_size },
            ] {
                let read = super::sample_start(format, &bytes);
                assert_eq!(read.is_ok(), (1..=4).contains(&length_size), "{format:?}");
            }
        }
    }

    #[test]
    fn nal_units_before_the_first_picture_are_read() {
        let format = FrameFormat::H264 { length_size: 4 };
        let (small, large) = (avc_sps(20, 15, true, None), avc_sps(40, 30, true, None));
        let (slice, delimiter) = ([0x65, 0x88].as_slice(), [0x09, 0x10].as_slice());
        let stated = |size: Option<Size>| (size, false, false);
        let sample_start = |format, head: &[u8]| {
            let start = super::sample_start(format, head).unwrap();
            (start.size, start.orientation.is_some(), start.cut)
        };
        let both = sized(&[delimiter, &small, slice, &large]);
        assert_eq!(sample_start(format, &both), stated(Some((320, 240))));
        assert_eq!(sample_start(format, &sized(&[slice])), stated(None));
        // Which of two sets the picture uses isn't known.
        let several = sized(&[&small, &large, slice]);
        assert_eq!(sample_start(format, &several), stated(None));
        let again = sized(&[&small, &small, slice]);
        assert_eq!(sample_start(format, &again), stated(Some((320, 240))));
        let bytes = [&[0, 0, 0, 1][..], &small, &[0, 0, 1], slice].concat();
        let stream = FrameFormat::H264AnnexB;
        assert_eq!(sample_start(stream, &bytes), stated(Some((320, 240))));
        // Every shorter start is told apart from a whole one.
        let whole = both.len() - large.len() - 4 - slice.len() + 1;
        for length in 0..whole {
            assert!(sample_start(format, &both[..length]).2, "{length}");
        }
        assert!(!sample_start(format, &both[..whole]).2);
    }

    #[test]
    fn parameter_sets_that_disagree_state_nothing() {
        let (small, large) = (avc_sps(20, 15, true, None), avc_sps(40, 30, true, None));
        let slice = [0x65, 0x88].as_slice();
        let record = |sets: &[&[u8]]| {
            let mut record = vec![1, 66, 0, 30, 0xFF, 0xE0 | u8::try_from(sets.len()).unwrap()];
            for set in sets {
                record.extend(u16::try_from(set.len()).unwrap().to_be_bytes());
                record.extend(*set);
            }
            configured_start(FourCc(*b"avcC"), &record)
        };
        let sample = |sets: &[&[u8]]| {
            let units = [sets, &[slice]].concat();
            sample_start(FrameFormat::H264 { length_size: 4 }, &sized(&units))
        };
        let nothing = SampleStart {
            disagrees: true,
            ..SampleStart::default()
        };
        for sets in [
            &[&small[..], &large][..],
            &[&small, &small, &large],
            &[&small, &large, &small],
        ] {
            assert_eq!((record(sets), sample(sets)), (nothing, nothing));
        }
        let twice = [&small[..], &small];
        for start in [record(&twice), sample(&twice)] {
            assert_eq!((start.size, start.disagrees), (Some((320, 240)), false));
        }
        assert_eq!(record(&[]), SampleStart::default());
        // The picture starts after the bytes given.
        let cut = sample_start(
            FrameFormat::H264 { length_size: 4 },
            &sized(&[&small, &large]),
        );
        assert!(cut.disagrees && cut.cut);
    }

    #[test]
    fn a_later_sequence_states_its_samples_and_colour() {
        let samples = |chroma_format, depth| {
            Some(Samples {
                chroma_format,
                depth,
            })
        };
        // High 4:2:2 at 10 bits, 320x240, with a full-range colour
        // description of matrix 14.
        let sps = pack(&[
            F::U(0x67, 8),
            F::U(122, 8),
            F::U(30, 16),
            F::Ue(0),
            F::Ue(2),
            F::Ue(2),
            F::Ue(2),
            F::U(0, 2),
            F::Ue(0),
            F::Ue(2),
            F::Ue(1),
            F::U(0, 1),
            F::Ue(19),
            F::Ue(14),
            F::U(0b110, 3),
            F::U(0b1001, 4),
            F::U(0b1_0111, 5),
            F::U(9, 8),
            F::U(16, 8),
            F::U(14, 8),
            F::U(1, 8),
        ]);
        let format = FrameFormat::H264 { length_size: 4 };
        let start = sample_start(format, &sized(&[&sps, &[0x65, 0x88]]));
        assert_eq!(start.size, Some((320, 240)));
        assert_eq!(start.samples, samples(2, 10));
        let color = start.color.unwrap();
        assert_eq!((color.matrix, color.full_range), (Some(14), Some(true)));
        // The bytes end before the picture.
        let cut = SampleStart {
            size: None,
            samples: None,
            cut: true,
            ..start
        };
        assert_eq!(sample_start(format, &sized(&[&sps])), cut);
        let mut record = vec![
            1,
            122,
            0,
            30,
            0xFF,
            0xE1,
            0,
            u8::try_from(sps.len()).unwrap(),
        ];
        record.extend(&sps);
        let configured = configured_start(FourCc(*b"avcC"), &record);
        assert_eq!(
            configured,
            SampleStart {
                cut: false,
                ..start
            }
        );

        let plain = sample_start(format, &sized(&[&avc_sps(20, 15, true, None), &[0x65]]));
        assert_eq!(plain.samples, samples(1, 8));
        assert_eq!(plain.color.unwrap().matrix, None);

        // Key frames of VP9: profile bits, 0 for the reserved bit of profile
        // 3, frame type, sync code and `color_config`.
        let vp9 = |profile: &[F], color: &[F]| {
            let start = [F::U(2, 2)];
            let frame = [F::U(0, 2), F::U(0b10, 2), F::U(0x49_8342, 24)];
            let size = [F::U(319, 16), F::U(239, 16)];
            let fields = [&start[..], profile, &frame, color, &size].concat();
            let start = sample_start(FrameFormat::Vp9, &pack(&fields));
            assert_eq!(start.size, Some((320, 240)));
            start.samples
        };
        assert_eq!(
            vp9(&[F::U(0b00, 2)], &[F::U(1, 3), F::U(0, 1)]),
            samples(1, 8)
        );
        let sub = |bits| [F::U(1, 3), F::U(0, 1), F::U(bits, 3)];
        assert_eq!(vp9(&[F::U(0b10, 2)], &sub(0b000)), samples(3, 8));
        assert_eq!(vp9(&[F::U(0b10, 2)], &sub(0b100)), samples(2, 8));
        assert_eq!(vp9(&[F::U(0b10, 2)], &sub(0b010)), None);
        assert_eq!(
            vp9(&[F::U(0b10, 2)], &[F::U(7, 3), F::U(0, 1)]),
            samples(3, 8)
        );
        let deep = [F::U(1, 1), F::U(1, 3), F::U(0, 1)];
        assert_eq!(vp9(&[F::U(0b01, 2)], &deep), samples(1, 12));
        let deep = [&[F::U(0, 1)][..], &sub(0b100)].concat();
        assert_eq!(vp9(&[F::U(0b110, 3)], &deep), samples(2, 10));
    }

    #[test]
    fn av1_sequences_state_their_samples_and_colour() {
        let sequence = |profile: u64, color: &[F]| {
            // A reduced still picture header of 320x240.
            let head = [F::U(profile, 3), F::U(0b11, 2), F::U(0, 5)];
            let size = [F::U(8, 4), F::U(8, 4), F::U(319, 9), F::U(239, 9)];
            // use_128x128_superblock to enable_restoration
            let tools = [F::U(0, 3 + 3)];
            let payload = pack(&[&head[..], &size, &tools, color, &[F::U(0, 8)]].concat());
            let mut data = vec![0x0A, u8::try_from(payload.len()).unwrap()];
            data.extend(payload);
            data.extend([0x32, 1, 0]);
            let start = sample_start(FrameFormat::Av1, &data);
            assert_eq!((start.size, start.cut), (Some((320, 240)), false));
            let samples = start.samples.map(|s| (s.chroma_format, s.depth));
            let color = start.color.unwrap();
            (samples, color.matrix, color.full_range)
        };
        let described = |matrix| [F::U(1, 1), F::U(9, 8), F::U(16, 8), F::U(matrix, 8)];
        // high_bitdepth, mono_chrome, no description, color_range
        assert_eq!(
            sequence(0, &[F::U(0b0001, 4)]),
            (Some((1, 8)), None, Some(true))
        );
        assert_eq!(
            sequence(0, &[F::U(0b1100, 4)]),
            (Some((0, 10)), None, Some(false))
        );
        let of = |bits, count, matrix, end: &[F]| {
            [&[F::U(bits, count)][..], &described(matrix), end].concat()
        };
        let whole = of(0, 1, 14, &[F::U(0, 1)]);
        assert_eq!(sequence(1, &whole), (Some((3, 8)), Some(14), Some(false)));
        let half = of(0b00, 2, 9, &[F::U(1, 1)]);
        assert_eq!(sequence(2, &half), (Some((2, 8)), Some(9), Some(true)));
        for (bits, count, format) in [(0b11, 2, 1), (0b10, 2, 2), (0b0, 1, 3)] {
            let deep = of(0b110, 3, 9, &[F::U(0, 1), F::U(bits, count)]);
            assert_eq!(sequence(2, &deep).0, Some((format, 12)));
        }
        let rgb = [F::U(0, 1), F::U(1, 1), F::U(1, 8), F::U(13, 8), F::U(0, 8)];
        assert_eq!(sequence(1, &rgb), (Some((3, 8)), Some(0), Some(true)));
    }

    #[test]
    fn a_recovery_point_counts_the_pictures_up_to_the_first_right_one() {
        let gradual = |format, header: &[u8], message: &[u8], picture: &[u8]| {
            let unit = [header, &[5, 2, 0xAA, 0xBB], message, &[0x80]].concat();
            sample_start(format, &sized(&[&unit, picture])).refresh > 0
        };
        let avc = FrameFormat::H264 { length_size: 4 };
        let hevc = FrameFormat::Hevc { length_size: 4 };
        for (format, header, picture) in [
            (avc, &[0x06][..], &[0x41][..]),
            (hevc, &[0x4E, 0x01], &[0x02, 0x01]),
        ] {
            let gradual = |message: &[u8]| gradual(format, header, message, picture);
            // Exp-Golomb codes for 0 and for 24.
            assert!(!gradual(&[6, 1, 0xC4]));
            assert!(gradual(&[6, 2, 0x0C, 0xA0]));
            assert!(!gradual(&[45, 2, 0x0C, 0xA0]));
            assert!(gradual(&[6, 2, 0x0C, 0xA0, 6, 1, 0xC4]));
            assert!(!gradual(&[]));
        }
    }

    #[test]
    fn the_last_display_orientation_message_counts() {
        let format = FrameFormat::H264 { length_size: 4 };
        let asked = |messages: &[u8]| {
            let unit = [&[0x06, 5, 2, 0xAA, 0xBB], messages, &[0x80]].concat();
            sample_start(format, &sized(&[&unit, &[0x65]])).orientation
        };
        let turn = |mirrored, flipped, anticlockwise| {
            Some(DisplayOrientation {
                mirrored,
                flipped,
                anticlockwise,
            })
        };
        // The angle's bits cross both byte borders.
        assert_eq!(asked(&[47, 3, 0x48, 0, 0x14]), turn(true, false, 0x4000));
        assert_eq!(asked(&[47, 3, 0x35, 0x5F, 0xF4]), turn(false, true, 0xAAFF));
        let earlier = [6, 1, 0xC4, 47, 3, 0x48, 0, 0x14];
        assert_eq!(asked(&earlier), turn(true, false, 0x4000));
        let again = [&earlier[..], &[47, 3, 0x10, 0, 0x14]].concat();
        assert_eq!(asked(&again), turn(false, false, 0x8000));
        assert_eq!(asked(&[&earlier[..], &[47, 1, 0xC0]].concat()), None);
        assert_eq!(asked(&[47, 1, 0x80]), None);
        // One that cancels, whatever follows its flag, and one cut short.
        assert_eq!(asked(&[47, 3, 0xC8, 0, 0x14]), None);
        assert_eq!(asked(&[47, 1, 0x48, 5, 2, 0xAA, 0xBB]), None);
        assert_eq!(asked(&[45, 3, 0x48, 0, 0x14]), None);
        assert_eq!(asked(&[]), None);
        // A unit that the bytes given cut is left out.
        let unit = sized(&[&[0x06, 47, 3, 0x48, 0, 0x14, 0x80]]);
        let cut = |by| sample_start(format, &unit[..unit.len() - by]).orientation;
        assert_eq!((cut(0), cut(1)), (turn(true, false, 0x4000), None));
        let hevc = FrameFormat::Hevc { length_size: 4 };
        let unit = [0x4E, 0x01, 47, 3, 0x48, 0, 0x14, 0x80];
        let start = sample_start(hevc, &sized(&[&unit, &[0x26, 0x01]]));
        assert_eq!(start.orientation, turn(true, false, 0x4000));
    }

    #[test]
    fn av1_key_frames_state_a_size_of_their_own() {
        // `operating_points`, 9 bits a size, frame ids of 15 bits, order
        // hints of 7 bits; screen content and integer vectors by frame.
        let sequence = pack(&[
            F::U(0, 5),
            F::U(0, 2),
            F::U(0, 5 + 12 + 5),
            F::U(8, 4),
            F::U(8, 4),
            F::U(319, 9),
            F::U(239, 9),
            F::U(1, 1),
            F::U(12, 4),
            F::U(0, 3),
            F::U(0, 7),
            F::U(1, 1),
            F::U(0, 2),
            F::U(1, 1),
            F::U(1, 1),
            F::U(6, 3),
        ]);
        let frame = |own: bool, screen: bool| {
            let mut fields = vec![F::U(1, 4), F::U(0, 1), F::U(u64::from(screen), 1)];
            fields.extend(screen.then_some(F::U(0, 1)));
            fields.extend([F::U(77, 15), F::U(u64::from(own), 1), F::U(5, 7)]);
            if own {
                fields.extend([F::U(159, 9), F::U(119, 9)]);
            }
            pack(&fields)
        };
        let sample = |frame: &[u8]| {
            let size = |data: &[u8]| u8::try_from(data.len()).unwrap();
            let mut data = vec![0x12, 0, 0x0A, size(&sequence)];
            data.extend(&sequence);
            data.extend([0x32, size(frame)]);
            data.extend(frame);
            data
        };
        for screen in [false, true] {
            for (own, size) in [(false, (320, 240)), (true, (160, 120))] {
                let start = sample_start(FrameFormat::Av1, &sample(&frame(own, screen)));
                assert_eq!(
                    (start.size, start.cut),
                    (Some(size), false),
                    "{own} {screen}"
                );
            }
        }
        let whole = sample(&frame(true, false));
        assert!(sample_start(FrameFormat::Av1, &whole[..whole.len() - 4]).cut);
        // A frame that repeats an earlier one, and an inter frame.
        for header in [F::U(8, 4), F::U(3, 4)] {
            let start = sample_start(FrameFormat::Av1, &sample(&pack(&[header, F::U(0, 40)])));
            assert_eq!(start.size, None);
        }
    }
}
