//! FLV output of one encoded H.264 stream and at most one encoded AAC
//! stream (Adobe Flash Video File Format Specification 10.1, Annex E, and
//! Action Message Format AMF 0). `docs/design/flv-output.md` has the choices
//! that the specification leaves open.

use std::io::Write;

use coreav_isobmff::{Error, Limits, Rational, Source};
use coreav_mkv::write::Media;

use crate::mkv_output::replacement_entry;
use crate::replace::{EntryCodec, durations, mp4_audio_samples, validate, validate_audio};
use crate::{ExtractError, Replacements};

/// The names `onMetaData` gives the output's own properties. A tag of the
/// source with one of these names cannot be kept beside them.
pub const OWN_NAMES: [&str; 12] = [
    "duration",
    "width",
    "height",
    "videodatarate",
    "framerate",
    "videocodecid",
    "audiodatarate",
    "audiosamplerate",
    "audiosamplesize",
    "stereo",
    "audiocodecid",
    "filesize",
];

/// The longest name or value of a tag, in bytes (AMF 0's string).
pub const MAX_TEXT_BYTES: usize = u16::MAX as usize;

/// What `onMetaData` states that the packets do not.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// The seconds of one tick of the video replacement's times.
    pub time_base: Rational,
    /// The video's frames a second, as a fraction.
    pub frame_rate: (u32, u32),
    /// The video's bits a second; 0 when it is not encoded for a rate.
    pub video_bit_rate: u64,
    /// The audio's bits a second.
    pub audio_bit_rate: u64,
    /// The source's tags, in order.
    pub tags: Vec<(String, String)>,
}

/// What was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The size of the file.
    pub bytes_written: u64,
}

const AUDIO: u8 = 8;
const VIDEO: u8 = 9;
const SCRIPT: u8 = 18;
/// A tag's header and the size after it.
const TAG_BYTES: u64 = 11 + 4;
/// AAC; the rate, size and channel bits are fixed for it (E.4.2.1).
const AAC: u8 = 0xaf;
/// H.264 in a keyframe, and in another frame (E.4.3.1).
const KEYFRAME: u8 = 0x17;
const INTER_FRAME: u8 = 0x27;

/// A packet of a stream: its times in milliseconds and where its bytes are.
#[derive(Clone, Copy, Debug)]
struct Packet {
    decode: i64,
    presentation: i64,
    end: i64,
    key: bool,
    offset: u64,
    size: u32,
}

/// Writes the replacements as FLV. The video's first presented frame is at
/// time 0; when the decode times begin before it, all times move until the
/// first is 0. Nothing is written when the streams do not fit the format, or
/// when the list of packets takes more than [`Limits::max_table_bytes`].
pub fn write_output<R: Source, W: Write>(
    options: &Options,
    limits: &Limits,
    mut replacements: Replacements<'_, R>,
    mut out: W,
) -> Result<Summary, ExtractError> {
    let Some(video) = &mut replacements.video else {
        return Err(unsupported("FLV output without video"));
    };
    if validate(video, limits)? != EntryCodec::H264 {
        return Err(unsupported("FLV output of video other than H.264"));
    }
    let heard = replacements.audio.as_ref().map_or(0, |a| a.samples.len());
    let packets = video.samples.len().saturating_add(heard);
    let table = packets.saturating_mul(size_of::<Packet>());
    if u64::try_from(table).unwrap_or(u64::MAX) > limits.max_table_bytes {
        return Err(unsupported(
            "more packets in FLV than the table limit holds",
        ));
    }
    let picture = entry(video.sample_entry, false)?;
    let Media::Video { width, height, .. } = picture.media else {
        return Err(unsupported("a video description without a picture size"));
    };
    // On a frame clock the video can start late.
    let shown = video.samples.iter().map(|s| s.presentation_time);
    let origin = match video.clock {
        Some(_) => 0,
        None => shown.min().unwrap_or(0),
    };
    let (num, den) = (options.time_base.num, i128::from(options.time_base.den));
    let ticks = |ticks: i64| {
        let ticks = i128::from(ticks).checked_mul(num).ok_or_else(overflow)?;
        milliseconds(ticks, den)
    };
    let since = |time: i64| ticks(time.checked_sub(origin).ok_or_else(overflow)?);
    let mut offset = 0u64;
    let mut pictures = Vec::with_capacity(video.samples.len());
    let stated = video.clock.map_or(&[][..], |clock| clock.durations);
    let lasts = durations(video.samples, video.last_duration).enumerate();
    for (index, (sample, duration)) in lasts {
        let duration = stated.get(index).copied().unwrap_or(duration);
        let presentation = since(sample.presentation_time)?;
        pictures.push(Packet {
            decode: since(sample.decode_time)?,
            presentation,
            end: presentation
                .checked_add(ticks(i64::from(duration))?)
                .ok_or_else(overflow)?,
            key: sample.sync,
            offset,
            size: sample.size,
        });
        offset = offset
            .checked_add(u64::from(sample.size))
            .ok_or_else(overflow)?;
    }
    let mut sound = None;
    let mut blocks = Vec::new();
    if let Some(audio) = &mut replacements.audio {
        if validate_audio(audio, limits)? != EntryCodec::Aac {
            return Err(unsupported("FLV output of audio other than AAC"));
        }
        let description = entry(audio.sample_entry, true)?;
        let Media::Audio {
            sample_rate,
            channels: channels @ 1..=2,
            ..
        } = description.media
        else {
            return Err(unsupported("FLV output of more than two audio channels"));
        };
        sound = Some((description.private, sample_rate, channels));
        let rate = i128::from(audio.timescale);
        let end = u64::from(audio.priming).checked_add(audio.presented);
        let mut time = i128::from(audio.start) - i128::from(audio.priming);
        let mut offset = 0u64;
        for sample in mp4_audio_samples(audio.samples, end) {
            let at = milliseconds(time, rate)?;
            blocks.push(Packet {
                decode: at,
                presentation: at,
                end: at
                    .checked_add(milliseconds(i128::from(sample.duration), rate)?)
                    .ok_or_else(overflow)?,
                key: true,
                offset,
                size: sample.size,
            });
            time += i128::from(sample.duration);
            offset = offset
                .checked_add(u64::from(sample.size))
                .ok_or_else(overflow)?;
        }
    }
    let first = pictures
        .first()
        .into_iter()
        .chain(blocks.first())
        .map(|p| p.decode)
        .min()
        .unwrap_or(0);
    let last = pictures.last().map_or(0, |p| p.decode);
    let end = pictures
        .iter()
        .chain(&blocks)
        .map(|p| p.end)
        .max()
        .unwrap_or(0);

    let mut size = 13u64;
    let mut fits = |body: u64| -> Result<(), ExtractError> {
        if body > 0xff_ffff {
            return Err(unsupported("a packet or tags over 16 MiB in FLV"));
        }
        size = size.checked_add(body + TAG_BYTES).ok_or_else(overflow)?;
        Ok(())
    };
    let mut metadata = Metadata::new();
    metadata.number("duration", seconds(end, first)?);
    metadata.number("width", f64::from(width));
    metadata.number("height", f64::from(height));
    metadata.number("videodatarate", options.video_bit_rate as f64 / 1024.0);
    let (frames, per) = options.frame_rate;
    metadata.number("framerate", f64::from(frames) / f64::from(per.max(1)));
    metadata.number("videocodecid", 7.0);
    if let Some((_, sample_rate, channels)) = &sound {
        metadata.number("audiodatarate", options.audio_bit_rate as f64 / 1024.0);
        metadata.number("audiosamplerate", f64::from(*sample_rate));
        metadata.number("audiosamplesize", 16.0);
        metadata.boolean("stereo", *channels == 2);
        metadata.number("audiocodecid", 10.0);
    }
    for (name, value) in &options.tags {
        metadata.text(name, value)?;
    }
    metadata.text("encoder", "CoreAV")?;
    fits(metadata.len_with_file_size())?;
    fits(5 + picture.private.len() as u64)?;
    if let Some((config, ..)) = &sound {
        fits(2 + config.len() as u64)?;
    }
    for packet in &pictures {
        fits(5 + u64::from(packet.size))?;
    }
    for packet in &blocks {
        fits(2 + u64::from(packet.size))?;
    }
    fits(5)?;
    let time = |decode: i64| -> Result<u32, ExtractError> {
        decode
            .checked_sub(first.min(0))
            .and_then(|t| i32::try_from(t).ok())
            .and_then(|t| u32::try_from(t).ok())
            .ok_or_else(|| unsupported("a time past the end of FLV's clock"))
    };
    for packet in pictures.iter().chain(&blocks) {
        time(packet.decode)?;
        composition(packet)?;
    }

    let flags = 1 | if sound.is_some() { 4 } else { 0 };
    out.write_all(&[b'F', b'L', b'V', 1, flags, 0, 0, 0, 9, 0, 0, 0, 0])?;
    tag(&mut out, SCRIPT, 0, &metadata.finish(size as f64), None)?;
    let head = [&[KEYFRAME, 0, 0, 0, 0][..], &picture.private].concat();
    tag(&mut out, VIDEO, 0, &head, None)?;
    if let Some((config, ..)) = &sound {
        tag(&mut out, AUDIO, 0, &[&[AAC, 0][..], config].concat(), None)?;
    }
    let (mut pictures, mut blocks) = (
        pictures.iter().copied().peekable(),
        blocks.iter().copied().peekable(),
    );
    loop {
        let picture = match (pictures.peek(), blocks.peek()) {
            (None, None) => break,
            (Some(picture), Some(block)) => picture.decode <= block.decode,
            (picture, _) => picture.is_some(),
        };
        if picture {
            let (Some(p), Some(video)) = (pictures.next(), &mut replacements.video) else {
                return Err(overflow());
            };
            let kind = if p.key { KEYFRAME } else { INTER_FRAME };
            let [_, a, b, c] = composition(&p)?.to_be_bytes();
            let data = Some((&mut video.data as &mut dyn Source, p.offset, p.size));
            tag(&mut out, VIDEO, time(p.decode)?, &[kind, 1, a, b, c], data)?;
        } else {
            let (Some(p), Some(audio)) = (blocks.next(), &mut replacements.audio) else {
                return Err(overflow());
            };
            let data = Some((&mut audio.data as &mut dyn Source, p.offset, p.size));
            tag(&mut out, AUDIO, time(p.decode)?, &[AAC, 1], data)?;
        }
    }
    tag(&mut out, VIDEO, time(last)?, &[KEYFRAME, 2, 0, 0, 0], None)?;
    Ok(Summary {
        bytes_written: size,
    })
}

/// Writes one tag: its header, `head`, the bytes of `data`, and its size.
fn tag<W: Write>(
    out: &mut W,
    kind: u8,
    time: u32,
    head: &[u8],
    data: Option<(&mut dyn Source, u64, u32)>,
) -> Result<(), ExtractError> {
    let size = u32::try_from(head.len())
        .ok()
        .and_then(|n| n.checked_add(data.as_ref().map_or(0, |(_, _, size)| *size)))
        .ok_or_else(overflow)?;
    let [_, a, b, c] = size.to_be_bytes();
    let [high, x, y, z] = time.to_be_bytes();
    out.write_all(&[kind, a, b, c, x, y, z, high, 0, 0, 0])?;
    out.write_all(head)?;
    if let Some((source, mut offset, size)) = data {
        let mut left = u64::from(size);
        let mut buffer = [0u8; 65_536];
        while left > 0 {
            let count = usize::try_from(left.min(buffer.len() as u64)).map_err(|_| overflow())?;
            let bytes = buffer.get_mut(..count).ok_or_else(overflow)?;
            source.read_exact_at(offset, bytes)?;
            out.write_all(bytes)?;
            offset += count as u64;
            left -= count as u64;
        }
    }
    out.write_all(&size.checked_add(11).ok_or_else(overflow)?.to_be_bytes())?;
    Ok(())
}

/// The presentation time after the decode time, in the 24 bits it has.
fn composition(packet: &Packet) -> Result<i32, ExtractError> {
    packet
        .presentation
        .checked_sub(packet.decode)
        .and_then(|t| i32::try_from(t).ok())
        .filter(|t| (-0x80_0000..0x80_0000).contains(t))
        .ok_or_else(|| unsupported("a composition time over 24 bits in FLV"))
}

/// `ticks` of 1 / `rate` seconds in milliseconds, to the nearest, and away
/// from zero from the middle.
fn milliseconds(ticks: i128, rate: i128) -> Result<i64, ExtractError> {
    let rate = Some(rate).filter(|rate| *rate > 0).ok_or_else(overflow)?;
    let thousand = ticks.checked_mul(1000).ok_or_else(overflow)?;
    let (size, rate) = (thousand.unsigned_abs(), rate.unsigned_abs());
    let nearest = i64::try_from((size + rate / 2) / rate).map_err(|_| overflow())?;
    Ok(if thousand < 0 { -nearest } else { nearest })
}

fn seconds(end: i64, first: i64) -> Result<f64, ExtractError> {
    Ok(end.checked_sub(first).ok_or_else(overflow)? as f64 / 1000.0)
}

/// The `onMetaData` script data: its name and an ECMA array.
struct Metadata {
    bytes: Vec<u8>,
    count: u32,
}

const ON_METADATA: &[u8] = b"\x02\x00\x0aonMetaData\x08";

impl Metadata {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            count: 0,
        }
    }

    fn name(&mut self, name: &str, kind: u8) {
        self.count += 1;
        let size = u16::try_from(name.len()).unwrap_or(u16::MAX);
        self.bytes.extend_from_slice(&size.to_be_bytes());
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes.push(kind);
    }

    fn number(&mut self, name: &str, value: f64) {
        self.name(name, 0);
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn boolean(&mut self, name: &str, value: bool) {
        self.name(name, 1);
        self.bytes.push(u8::from(value));
    }

    fn text(&mut self, name: &str, value: &str) -> Result<(), ExtractError> {
        let size = u16::try_from(value.len()).ok();
        let Some(size) = size.filter(|_| name.len() <= MAX_TEXT_BYTES) else {
            return Err(unsupported("a tag over 65,535 bytes in FLV"));
        };
        self.name(name, 2);
        self.bytes.extend_from_slice(&size.to_be_bytes());
        self.bytes.extend_from_slice(value.as_bytes());
        Ok(())
    }

    fn len_with_file_size(&self) -> u64 {
        let file_size = 2 + "filesize".len() + 1 + 8;
        (ON_METADATA.len() + 4 + self.bytes.len() + file_size + 3) as u64
    }

    fn finish(mut self, file_size: f64) -> Vec<u8> {
        self.number("filesize", file_size);
        [
            ON_METADATA,
            &self.count.to_be_bytes(),
            &self.bytes,
            &[0, 0, 9],
        ]
        .concat()
    }
}

fn entry(bytes: &[u8], audio: bool) -> Result<coreav_mkv::write::Track, ExtractError> {
    replacement_entry(bytes, audio)
        .map_err(|_| unsupported("a sample description that FLV cannot carry"))
}

fn unsupported(reason: &'static str) -> ExtractError {
    ExtractError::Source(Error::Unsupported { reason })
}

fn overflow() -> ExtractError {
    ExtractError::Source(Error::Overflow { offset: 0 })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::{Replacement, ReplacementSample};

    const AVC: [u8; 7] = [1, 100, 0, 30, 255, 224, 0];

    /// This many bytes of `7`.
    struct Sevens(u64);

    impl Source for Sevens {
        fn len(&mut self) -> Result<u64, Error> {
            Ok(self.0)
        }

        fn read_exact_at(&mut self, _: u64, bytes: &mut [u8]) -> Result<(), Error> {
            bytes.fill(7);
            Ok(())
        }
    }

    /// Writes samples of these decode times, presentation times and sizes, in
    /// ticks of 1 / `rate` seconds.
    fn write(
        rate: u64,
        samples: &[(i64, i64, u32)],
        tags: &[(&str, &str)],
    ) -> (Result<Summary, ExtractError>, Vec<u8>) {
        let clock = Rational::new(1, rate).unwrap();
        write_at(clock, samples, 1, tags, &Limits::default())
    }

    fn write_at(
        time_base: Rational,
        samples: &[(i64, i64, u32)],
        last_duration: u32,
        tags: &[(&str, &str)],
        limits: &Limits,
    ) -> (Result<Summary, ExtractError>, Vec<u8>) {
        let entry = crate::mux::avc1_sample_entry(16, 32, &AVC, None, None).unwrap();
        let bytes = samples.iter().map(|s| u64::from(s.2)).sum();
        let samples: Vec<_> = samples
            .iter()
            .enumerate()
            .map(
                |(index, &(decode_time, presentation_time, size))| ReplacementSample {
                    size,
                    sync: index == 0,
                    decode_time,
                    presentation_time,
                },
            )
            .collect();
        let options = Options {
            time_base,
            frame_rate: (25, 1),
            video_bit_rate: 200_000,
            audio_bit_rate: 0,
            tags: tags
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect(),
        };
        let replacements = Replacements {
            video: Some(Replacement {
                stream_index: 0,
                sample_entry: &entry,
                width: 16 << 16,
                height: 32 << 16,
                samples: &samples,
                last_duration,
                rotation: crate::Rotation::Follow,
                own_timeline: None,
                clock: None,
                origin_ns: 0,
                data: Sevens(bytes),
            }),
            audio: None,
        };
        let mut out = Vec::new();
        let result = write_output(&options, limits, replacements, &mut out);
        (result, out)
    }

    /// Adobe Flash Video File Format Specification 10.1, E.2 to E.4.4.
    #[test]
    fn a_file_has_the_layout_of_the_specification() {
        // Decoding starts 80 ms before the first picture is shown.
        let samples = [(-2, 0, 3), (-1, 2, 1), (0, 1, 1)];
        let (summary, bytes) = write(25, &samples, &[("title", "T")]);
        assert_eq!(summary.unwrap().bytes_written, bytes.len() as u64);

        let mut data = b"\x02\x00\x0aonMetaData\x08\x00\x00\x00\x09".to_vec();
        for (name, value) in [
            ("duration", 0.2),
            ("width", 16.0),
            ("height", 32.0),
            ("videodatarate", 195.3125),
            ("framerate", 25.0),
            ("videocodecid", 7.0),
        ] {
            data.extend([0, name.len() as u8]);
            data.extend(name.as_bytes());
            data.push(0);
            data.extend(f64::to_be_bytes(value));
        }
        data.extend(b"\x00\x05title\x02\x00\x01T\x00\x07encoder\x02\x00\x06CoreAV");
        data.extend(b"\x00\x08filesize\x00");
        data.extend((bytes.len() as f64).to_be_bytes());
        data.extend([0, 0, 9]);
        let mut expected = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        for (kind, time, data) in [
            (18, 0, data),
            (9, 0, [&[0x17, 0, 0, 0, 0][..], &AVC].concat()),
            (9, 0, vec![0x17, 1, 0, 0, 80, 7, 7, 7]),
            (9, 40, vec![0x27, 1, 0, 0, 120, 7]),
            (9, 80, vec![0x27, 1, 0, 0, 40, 7]),
            (9, 80, vec![0x17, 2, 0, 0, 0]),
        ] {
            expected.extend([kind, 0, 0, data.len() as u8, 0, 0, time, 0, 0, 0, 0]);
            expected.extend(&data);
            expected.extend((data.len() as u32 + 11).to_be_bytes());
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn times_go_over_24_bits_and_round_to_the_nearest_millisecond() {
        let (summary, bytes) = write(10_000, &[(0, 0, 1), (300_000_005, 300_000_024, 1)], &[]);
        summary.unwrap();
        // 30,000,000.5 ms is 0x1c9c381 rounded away from zero, and the picture
        // is shown at 30,000,002.4 ms.
        let second = [0xc9, 0xc3, 0x81, 1, 0, 0, 0, 0x27, 1, 0, 0, 1, 7];
        assert!(bytes.windows(second.len()).any(|bytes| bytes == second));
    }

    #[test]
    fn a_time_base_too_large_for_the_arithmetic_is_refused() {
        // Four ticks of the first are 2^128, and one of the second passes
        // 2^127 only when half the rate is added.
        for (num, den, ticks) in [(1 << 126, 1, 4), (i128::MAX / 1000, 65_537, 1)] {
            let samples = [(0, 0, 1), (i64::from(ticks), i64::from(ticks), 1)];
            let clock = Rational { num, den };
            let (result, bytes) = write_at(clock, &samples, ticks, &[], &Limits::default());
            assert!(result.is_err() && bytes.is_empty(), "{num}/{den}");
        }
    }

    #[test]
    fn the_list_of_packets_stays_within_the_table_limit() {
        let samples = [(0, 0, 1), (1, 1, 1)];
        let clock = Rational::new(1, 25).unwrap();
        let table = 2 * size_of::<Packet>() as u64;
        let write = |max_table_bytes| {
            let limits = Limits {
                max_table_bytes,
                ..Limits::default()
            };
            write_at(clock, &samples, 1, &[], &limits)
        };
        assert!(write(table).0.is_ok());
        let (result, bytes) = write(table - 1);
        let error = result.unwrap_err();
        assert!(
            matches!(error, ExtractError::Source(Error::Unsupported { .. })),
            "{error}"
        );
        assert!(bytes.is_empty());
    }

    #[test]
    fn what_does_not_fit_is_refused_before_anything_is_written() {
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        for (rate, samples, tags, fits) in [
            (1000, [(0, 0, 1), (1, 1, 0xff_fffa)], [("a", "b")], true),
            (1000, [(0, 0, 1), (1, 1, 0xff_fffb)], [("a", "b")], false),
            (
                1,
                [(0, 0, 1), (2_147_483, 2_147_483, 1)],
                [("a", "b")],
                true,
            ),
            (
                1,
                [(0, 0, 1), (2_147_484, 2_147_484, 1)],
                [("a", "b")],
                false,
            ),
            (1000, [(0, 0, 1), (1, 0x80_0000, 1)], [("a", "b")], true),
            (1000, [(0, 0, 1), (1, 0x80_0001, 1)], [("a", "b")], false),
            (1000, [(0, 0, 1), (1, 1, 1)], [("a", &long[1..])], true),
            (1000, [(0, 0, 1), (1, 1, 1)], [("a", &long)], false),
            (1000, [(0, 0, 1), (1, 1, 1)], [(&long, "b")], false),
        ] {
            let (result, bytes) = write(rate, &samples, &tags);
            if fits {
                assert_eq!(result.unwrap().bytes_written, bytes.len() as u64);
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, ExtractError::Source(Error::Unsupported { .. })),
                    "{samples:?}: {error}"
                );
                assert!(bytes.is_empty(), "{samples:?}");
            }
        }
    }
}
