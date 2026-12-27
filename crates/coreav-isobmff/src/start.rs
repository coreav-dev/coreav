//! What a sync sample states before its first picture: its size, and a turn
//! or mirror for display. Unlike [`crate::frames::read_frame`], which bounds
//! every size of a whole frame, this reads only the bytes given.

use crate::access::sei_value;
use crate::bitstream::{leb128, with_parameter_set_rbsp};
use crate::frames::FrameFormat;
use crate::size::{
    Size, Vp9Size, av1_key_frame_size, av1_sequence, avc_sps_display_size, hevc_sps_display_size,
    prores_size, vp8_size, vp9_size,
};

/// What a sync sample states before its first picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SampleStart {
    /// The size of the pictures from here on: an H.264 or HEVC sequence
    /// parameter set's after cropping, or a key frame's. `None` when the
    /// sample doesn't state one, or states several.
    pub size: Option<Size>,
    /// An H.264 or HEVC message asks to turn or mirror the picture for
    /// display (ITU-T H.264 D.1.27, ITU-T H.265 D.2.17).
    pub turned: bool,
    /// The bytes given end before the first picture.
    pub cut: bool,
}

/// Reads the first bytes of a sync sample, `head`.
pub fn sample_start(format: FrameFormat, head: &[u8]) -> SampleStart {
    let frame = |size: Option<Option<Size>>| SampleStart {
        size: size.flatten(),
        turned: false,
        cut: size.is_none(),
    };
    match format {
        FrameFormat::H264 { length_size } => nal_start(head, Some(length_size), avc_unit),
        FrameFormat::H264AnnexB => nal_start(head, None, avc_unit),
        FrameFormat::Hevc { length_size } => nal_start(head, Some(length_size), hevc_unit),
        FrameFormat::HevcAnnexB => nal_start(head, None, hevc_unit),
        FrameFormat::Av1 => av1_start(head),
        FrameFormat::Vp8 => frame(vp8_size(head)),
        FrameFormat::Vp9 => frame(vp9_size(head).map(|size| match size {
            Vp9Size::Coded(size) => Some(size),
            Vp9Size::Earlier => None,
        })),
        FrameFormat::ProRes => frame(prores_size(head).map(Some)),
    }
}

const CUT: SampleStart = SampleStart {
    size: None,
    turned: false,
    cut: true,
};

/// What [`nal_start`] does with a NAL unit.
enum Unit {
    Picture,
    Sequence(fn(&[u8]) -> Option<Size>),
    /// Supplemental enhancement information after so many header bytes.
    Messages(usize),
    Other,
}

fn avc_unit(header: u8) -> Unit {
    match header & 0x1f {
        1..=5 => Unit::Picture,
        6 => Unit::Messages(1),
        7 => Unit::Sequence(avc_sps_display_size),
        _ => Unit::Other,
    }
}

fn hevc_unit(header: u8) -> Unit {
    match (header >> 1) & 0x3f {
        0..=31 => Unit::Picture,
        33 => Unit::Sequence(hevc_sps_display_size),
        39 => Unit::Messages(2),
        _ => Unit::Other,
    }
}

fn nal_start(head: &[u8], length_size: Option<u8>, kind: fn(u8) -> Unit) -> SampleStart {
    let mut start = SampleStart::default();
    let mut several = false;
    let mut rest = head;
    while let Some((unit, after)) = next_unit(rest, length_size) {
        match unit.first().map(|header| kind(*header)) {
            None | Some(Unit::Other) => {}
            Some(Unit::Picture) => {
                start.size = start.size.filter(|_| !several);
                return start;
            }
            // A unit that ends with the bytes given may go on after them.
            Some(_) if after.is_none() => break,
            Some(Unit::Sequence(size)) => {
                let size = size(unit);
                several |= start.size.is_some() && start.size != size;
                start.size = size;
            }
            Some(Unit::Messages(header)) => {
                let messages = unit.get(header..).unwrap_or_default();
                start.turned |= with_parameter_set_rbsp(messages, turns);
            }
        }
        let Some(after) = after else { break };
        rest = after;
    }
    start.size = start.size.filter(|_| !several);
    start.cut = true;
    start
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

/// Whether supplemental enhancement information holds a display orientation
/// message (type 47) that doesn't cancel an earlier one.
fn turns(messages: &[u8]) -> bool {
    let mut at = 0usize;
    while messages.get(at).is_some_and(|b| *b != 0x80) {
        let Some(kind) = sei_value(messages, &mut at) else {
            break;
        };
        if kind == 47 {
            let body = sei_value(messages, &mut at).and_then(|_| messages.get(at));
            return body.is_some_and(|flags| flags & 0x80 == 0);
        }
        let size = sei_value(messages, &mut at).and_then(|size| usize::try_from(size).ok());
        let Some(next) = size.and_then(|size| at.checked_add(size)) else {
            break;
        };
        at = next;
    }
    false
}

/// AV1 specification 5.3 and 5.9.1: the sequence header, then the frame.
fn av1_start(head: &[u8]) -> SampleStart {
    let mut sequence = None;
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
            1 => sequence = av1_sequence(bytes),
            3 | 6 => {
                let size = (sequence.as_ref()).and_then(|s| av1_key_frame_size(s, bytes));
                return SampleStart {
                    size,
                    turned: false,
                    cut: size.is_none() && sequence.is_some(),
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

    #[test]
    fn nal_units_before_the_first_picture_are_read() {
        let format = FrameFormat::H264 { length_size: 4 };
        let (small, large) = (avc_sps(20, 15, true, None), avc_sps(40, 30, true, None));
        let (slice, delimiter) = ([0x65, 0x88].as_slice(), [0x09, 0x10].as_slice());
        let stated = |size| SampleStart {
            size,
            ..SampleStart::default()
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
            assert!(sample_start(format, &both[..length]).cut, "{length}");
        }
        assert!(!sample_start(format, &both[..whole]).cut);
    }

    #[test]
    fn a_display_orientation_turns_the_picture_unless_it_cancels() {
        let format = FrameFormat::H264 { length_size: 4 };
        let turned = |message: &[u8]| {
            let unit = [&[0x06, 5, 2, 0xAA, 0xBB], message, &[0x80]].concat();
            sample_start(format, &sized(&[&unit, &[0x65]])).turned
        };
        assert!(turned(&[47, 3, 0x48, 0, 0x14]));
        assert!(!turned(&[47, 1, 0x80]));
        assert!(!turned(&[45, 3, 0x48, 0, 0x14]));
        assert!(!turned(&[]));
        let hevc = FrameFormat::Hevc { length_size: 4 };
        let unit = [0x4E, 0x01, 47, 3, 0x48, 0, 0x14, 0x80];
        assert!(sample_start(hevc, &sized(&[&unit, &[0x26, 0x01]])).turned);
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
