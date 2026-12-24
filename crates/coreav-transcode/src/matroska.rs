//! WebM and Matroska output of a checked Opus encode alone
//! (`docs/design/transcode.md`, "Opus in WebM and Matroska").

use std::io::Write;
use std::time::Instant;

use coreav_isobmff_write::ExtractError;
use coreav_mkv::DocType;
use coreav_mkv::write::{
    CodecId, Media, Metadata, Options, Packet, Tag, Track, plan_with_metadata,
};

use crate::audio::{EncodedAudio, MAX_TAG_BYTES};
use crate::ogg;
use crate::pipeline::Error;

const MS: i64 = 1_000_000;

/// Nanoseconds of `samples` at 48 kHz, to the nearest.
fn ns(samples: i64) -> i64 {
    (samples * 125_000 + 3).div_euclid(6)
}

/// Milliseconds of `samples` at 48 kHz, to the nearest, halves away from
/// zero, as the pinned FFmpeg rounds a time before it adds the delay.
fn ms(samples: i64) -> i64 {
    let magnitude = (samples.abs() + 24) / 48;
    if samples < 0 { -magnitude } else { magnitude }
}

/// Block times in Segment Ticks, and the tick the last block ends at.
fn times(audio: &EncodedAudio) -> Option<(Vec<Packet>, u64)> {
    let skip = i64::from(audio.summary.pre_skip);
    let start = i64::try_from(audio.start).ok()?;
    let samples = i64::try_from(audio.summary.samples).ok()?;
    let end = start.checked_add(samples)?;
    // Every time below is within one packet of these, so none overflows.
    end.checked_add(1 << 20)?.checked_mul(125_000)?;
    let mut at = start - skip;
    let mut last = 0;
    let mut packets = Vec::with_capacity(audio.samples.len());
    for sample in &audio.samples {
        let duration = i64::from(sample.duration);
        let padding = (at + duration - end).clamp(0, duration);
        let tick = ms(at) + ms(skip);
        let shown = (ns(duration) - ns(padding) + MS / 2) / MS;
        last = tick + shown;
        packets.push(Packet {
            track: 0,
            pts_ns: tick * MS - ns(skip),
            duration_ns: Some(u64::try_from(ns(duration)).ok()?),
            size: u64::from(sample.size),
            keyframe: true,
            invisible: false,
            discard_padding_ns: (padding != 0).then(|| ns(padding)),
        });
        at += duration;
    }
    Some((packets, u64::try_from(last).ok()?))
}

/// The title of a tag list and its other tags under the names the pinned
/// FFmpeg gives them in Matroska.
fn named(
    track: Option<usize>,
    tags: &[(String, String)],
    left_out: &[&str],
) -> (Option<String>, Vec<Tag>) {
    let mut title = None;
    let mut out = Vec::new();
    for (key, value) in tags {
        let name = key.to_ascii_uppercase().replace(' ', "_");
        if name == "TITLE" {
            title = Some(value.clone());
        } else if !left_out.contains(&name.as_str()) {
            out.push(Tag {
                track,
                name: match name.as_str() {
                    "TRACK" => "PART_NUMBER".to_owned(),
                    "PERFORMER" => "LEAD_PERFORMER".to_owned(),
                    _ => name,
                },
                value: value.clone(),
            });
        }
    }
    (title, out)
}

fn failed(error: coreav_mkv::Error) -> Error {
    match error {
        coreav_mkv::Error::Io(kind) => Error::Remux(ExtractError::Write(kind)),
        error => Error::Matroska(error),
    }
}

impl EncodedAudio {
    /// Writes this checked Opus stream alone as Matroska or WebM, with the
    /// source's stream and file tags. The stream's `language` tag, in
    /// any case, must be three lowercase letters. The audio keeps its start, and its last
    /// packet is trimmed to the last submitted sample. A partial output must
    /// be discarded if writing fails.
    pub fn write_matroska<W: Write + ?Sized>(
        &self,
        doc_type: DocType,
        default: bool,
        stream_tags: &[(String, String)],
        file_tags: &[(String, String)],
        deadline: Instant,
        out: &mut W,
    ) -> Result<(), Error> {
        if !self.is_opus() {
            return Err(Error::Unsupported("non-Opus audio in this output".into()));
        }
        let overflow = || Error::Matroska(coreav_mkv::Error::Overflow { offset: 0 });
        let (packets, end) = times(self).ok_or_else(overflow)?;
        let language = stream_tags
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("language"));
        let (title, mut tags) = named(
            None,
            file_tags,
            &[
                "CREATION_TIME",
                "ENCODER",
                "DURATION",
                "ENCODING_TOOL",
                "STEREO_MODE",
            ],
        );
        let (name, stream) = named(
            Some(0),
            stream_tags,
            &[
                "CREATION_TIME",
                "ENCODER",
                "DURATION",
                "LANGUAGE",
                "STEREO_MODE",
            ],
        );
        let own = |name: &str, value: String| Tag {
            track: Some(0),
            name: name.to_owned(),
            value,
        };
        tags.push(own("ENCODER", self.encoder_tag()));
        tags.extend(stream);
        let (minutes, seconds) = (end / 60_000, end % 60_000);
        tags.push(own(
            "DURATION",
            format!(
                "{:02}:{:02}:{:02}.{:03}000000",
                minutes / 60,
                minutes % 60,
                seconds / 1000,
                seconds % 1000
            ),
        ));
        let delay = u64::try_from(ns(i64::from(self.summary.pre_skip))).map_err(|_| overflow())?;
        let tracks = [Track {
            codec: CodecId::Opus,
            private: ogg::head(
                self.summary.channels,
                self.summary.pre_skip,
                self.input_rate,
            ),
            media: Media::Audio {
                sample_rate: 48_000,
                channels: u32::from(self.summary.channels),
                bit_depth: None,
            },
            default_duration_ns: packets.first().and_then(|packet| packet.duration_ns),
            codec_delay_ns: delay,
            seek_pre_roll_ns: 80_000_000,
            language: language.map_or_else(|| "und".to_owned(), |(_, value)| value.clone()),
            name,
            default,
        }];
        let plan = plan_with_metadata(
            &tracks,
            &packets,
            Options {
                doc_type,
                ..Options::default()
            },
            &Metadata {
                title,
                tags,
                duration_ns: Some(end.checked_mul(1_000_000).ok_or_else(overflow)?),
            },
            // The encode has bounded the packets it keeps.
            &coreav_mkv::Limits {
                max_element_bytes: MAX_TAG_BYTES as u64,
                max_retained_bytes: MAX_TAG_BYTES as u64,
                max_index_bytes: u64::MAX,
                ..coreav_mkv::Limits::default()
            },
        )
        .map_err(failed)?;
        let mut source = self.packets(deadline)?;
        let mut stopped = None;
        plan.write(out, |_, out| {
            match source.read() {
                Ok(Some((_, packet))) => out.write_all(packet).map_err(|e| e.kind()),
                Ok(None) => Err(std::io::ErrorKind::UnexpectedEof),
                Err(error) => {
                    stopped = Some(error);
                    Err(std::io::ErrorKind::Other)
                }
            }
            .map_err(coreav_mkv::Error::Io)
        })
        .map_err(|error| stopped.take().unwrap_or_else(|| failed(error)))?;
        Ok(())
    }
}
