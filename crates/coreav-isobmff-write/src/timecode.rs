//! The timecode track of a copied video (`docs/design/remux.md`): one
//! sample, the frame number of the video's first frame, written from the
//! timecode media of the QuickTime File Format and the frame counting of
//! SMPTE ST 12-1.

use crate::moov::{overflow, rescale};
use crate::mux::{Edit, Muxer, RawBox, Sample, TrackHeader, TrackMedia};
use coreav_isobmff::{Error, FourCc, Rational};

/// The counter skips frame numbers to keep up with the clock.
const DROP_FRAME: u32 = 1;

/// Below this a frame lasts too few ticks for the entry to state its rate.
const MIN_TIMESCALE: u32 = 10_000;

/// The timecode of a video stream's first frame, for
/// [`RemuxOptions::timecodes`](crate::RemuxOptions::timecodes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timecode {
    frame_rate: Rational,
    frames: u8,
    drop_frame: bool,
    first: u32,
}

impl Timecode {
    /// Reads `HH:MM:SS:FF`, or `HH:MM:SS;FF` for drop-frame counting, of a
    /// video with this average frame rate. `None` for other text, and for a
    /// rate a timecode track cannot count: one that rounds to 0 or to more
    /// than 255 frames per second, or with drop-frame counting to other than
    /// a multiple of 30.
    pub fn parse(text: &str, frame_rate: Rational) -> Option<Self> {
        let frames = u8::try_from(frame_rate.round()).ok().filter(|n| *n > 0)?;
        let (clock, frame, drop_frame) = match text.rsplit_once(';') {
            Some((clock, frame)) => (clock, frame, true),
            None => {
                let (clock, frame) = text.rsplit_once(':')?;
                (clock, frame, false)
            }
        };
        if drop_frame && frames % 30 != 0 {
            return None;
        }
        let number = |digits: &str| {
            digits
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        };
        let mut parts = clock.split(':').map(number);
        let (hours, minutes, seconds) = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() || minutes > 59 || seconds > 59 {
            return None;
        }
        let minutes = hours.checked_mul(60)?.checked_add(minutes)?;
        let mut first = minutes
            .checked_mul(60)?
            .checked_add(seconds)?
            .checked_mul(u64::from(frames))?
            .checked_add(number(frame)?)?;
        if drop_frame {
            let skipped = minutes
                .checked_sub(minutes / 10)?
                .checked_mul(u64::from(frames / 30 * 2))?;
            first = first.checked_sub(skipped)?;
        }
        Some(Self {
            frame_rate,
            frames,
            drop_frame,
            first: i32::try_from(first).ok()?.unsigned_abs(),
        })
    }

    /// The one sample's bytes.
    pub(crate) fn sample(self) -> [u8; 4] {
        self.first.to_be_bytes()
    }

    /// Adds the track, which starts at 0 and lasts as long as `video`, and
    /// returns its index.
    pub(crate) fn add(self, muxer: &mut Muxer, video: usize) -> Result<usize, Error> {
        let movie_timescale = muxer.movie_timescale();
        let described = muxer.header(video).ok_or(Error::NoSuchTrack)?;
        let media = match described.media_duration {
            Some(duration) => duration,
            None => muxer.duration(video).ok_or(Error::NoSuchTrack)?,
        };
        let presented = u128::from(media)
            .checked_mul(u128::from(movie_timescale))
            .map(|ticks| ticks.div_ceil(u128::from(described.timescale)))
            .and_then(|ticks| u64::try_from(ticks).ok())
            .ok_or_else(overflow)?;
        let mut timescale = described.timescale;
        while timescale < MIN_TIMESCALE {
            timescale = timescale.checked_mul(2).ok_or_else(overflow)?;
        }
        let frame = i128::from(self.frame_rate.den)
            .checked_mul(i128::from(timescale))
            .and_then(|num| Rational::new(num, u64::try_from(self.frame_rate.num).ok()?))
            .and_then(|ticks| u32::try_from(ticks.round()).ok())
            .ok_or_else(overflow)?;
        let duration = rescale(media, described.timescale, timescale)?;
        let track = muxer.add_track(TrackHeader {
            media: TrackMedia::Timecode,
            timescale,
            language: *b"eng",
            creation_time: described.creation_time,
            media_creation_time: described.media_creation_time,
            flags: 2,
            layer: 0,
            alternate_group: 0,
            edits: vec![Edit {
                duration: presented,
                media_time: 0,
                rate: Edit::UNIT_RATE,
            }],
            duration: None,
            media_duration: None,
            sample_entry: self.entry(timescale, frame),
            sample_table_boxes: Vec::new(),
            boxes: Vec::new(),
        })?;
        muxer.push_sample(
            track,
            Sample {
                size: 4,
                duration: u32::try_from(duration).map_err(|_| overflow())?,
                sync: true,
                composition_offset: 0,
            },
        )?;
        Ok(track)
    }

    fn entry(self, timescale: u32, frame: u32) -> Vec<u8> {
        let mut entry = vec![0, 0, 0, 36, b't', b'm', b'c', b'd'];
        entry.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // data_reference_index 1
        entry.extend_from_slice(&[0; 4]);
        let flags = if self.drop_frame { DROP_FRAME } else { 0 };
        entry.extend_from_slice(&flags.to_be_bytes());
        entry.extend_from_slice(&timescale.to_be_bytes());
        entry.extend_from_slice(&frame.to_be_bytes());
        entry.extend_from_slice(&[self.frames, 0, 0, 0]);
        entry
    }
}

/// Adds to `video` the reference to its timecode `track`.
pub(crate) fn refer(muxer: &mut Muxer, video: usize, track: usize) -> Result<(), Error> {
    let described = muxer.header(video).ok_or(Error::NoSuchTrack)?;
    let mut boxes = described.boxes.clone();
    let id = u32::try_from(track)
        .ok()
        .and_then(|i| i.checked_add(1))
        .ok_or_else(overflow)?;
    let mut payload = vec![0, 0, 0, 12, b't', b'm', b'c', b'd'];
    payload.extend_from_slice(&id.to_be_bytes());
    boxes.push(RawBox {
        kind: FourCc(*b"tref"),
        payload,
    });
    muxer.set_boxes(video, boxes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn first(text: &str, num: i128, den: u64) -> Option<u32> {
        Timecode::parse(text, Rational::new(num, den).unwrap()).map(|t| t.first)
    }

    #[test]
    fn frame_numbers() {
        assert_eq!(first("01:00:00:00", 25, 1), Some(90_000));
        assert_eq!(first("10:00:00:29", 25, 1), Some(900_029));
        assert_eq!(first("01:00:00;02", 30_000, 1001), Some(107_894));
        assert_eq!(first("00:10:00;00", 30_000, 1001), Some(17_982));
        assert_eq!(first("01:00:03;41", 60_000, 1001), Some(216_005));
        assert_eq!(first("01:00:00:005", 120, 1), Some(432_005));
        assert_eq!(first("101:00:00:00", 25, 1), Some(9_090_000));
    }

    #[test]
    fn what_no_track_counts() {
        assert_eq!(first("01:00:00;02", 25, 1), None);
        assert_eq!(first("01:00:00:02", 2, 5), None);
        assert_eq!(first("01:00:00:02", 256, 1), None);
        for text in [
            "",
            "1:2:3",
            "a:00:00:00",
            "00:60:00:00",
            "00:00:61:00",
            "0:0:0:0:0",
            "00:00:00:",
            "-01:00:00:00",
            "+1:00:00:00",
            "99999999999999999999:00:00:00",
            "99999999:00:00:00",
            "00:01:00;00",
        ] {
            let expected = (text == "00:01:00;00").then_some(1_798);
            assert_eq!(first(text, 30, 1), expected, "{text}");
        }
    }
}
