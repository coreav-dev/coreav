//! WebM and Matroska output of a checked Opus encode alone
//! (`docs/design/transcode.md`, "Opus in WebM and Matroska").

use std::io::Write;

use coreav_isobmff_write::ExtractError;
use coreav_mkv::DocType;
use coreav_mkv::write::{
    CodecId, Flags, Media, Metadata, Options, Packet, Tag, Target, Track, duration_tag,
    plan_with_metadata, source_tags,
};

use crate::audio::{EncodedAudio, MAX_TAG_BYTES};
use crate::ogg;
use crate::pipeline::Error;
use crate::progress::TimeLimit;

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
    let duration = i64::from(audio.packet_samples);
    let mut left = audio.samples.len();
    for sample in &audio.samples {
        left -= 1;
        let padding = if left == 0 {
            (at + duration - end).clamp(0, duration)
        } else {
            0
        };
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
        at += i64::from(sample.duration);
    }
    Some((packets, u64::try_from(last).ok()?))
}

fn failed(error: coreav_mkv::Error) -> Error {
    match error {
        coreav_mkv::Error::Io(kind) => Error::Remux(ExtractError::Write(kind)),
        error => Error::Matroska(error),
    }
}

/// The title, the stream's name and the tags of a file with one stream, which
/// `encoder` wrote and which ends at `end` milliseconds, if that is known.
pub(crate) fn tags_of_one(
    file_tags: &[(String, String)],
    stream_tags: &[(String, String)],
    encoder: String,
    end: Option<u64>,
) -> (Option<String>, Option<String>, Vec<Tag>) {
    let left_out = ["CREATION_TIME", "ENCODER", "DURATION", "STEREO_MODE"];
    let with = |name| [&left_out[..], &[name]].concat();
    let (title, mut tags) = source_tags(Target::File, file_tags, &with("ENCODING_TOOL"));
    let (name, stream) = source_tags(Target::Track(0), stream_tags, &with("LANGUAGE"));
    tags.push(Tag {
        target: Target::Track(0),
        name: "ENCODER".to_owned(),
        language: None,
        value: encoder,
    });
    tags.extend(stream);
    tags.extend(end.map(|end| duration_tag(0, end)));
    (title, name, tags)
}

impl EncodedAudio {
    /// Writes this checked Opus stream alone as Matroska or WebM, with the
    /// source's stream and file tags. The stream's `language` tag, in
    /// any case, must be three lowercase letters. The audio keeps its start, and its last
    /// packet is trimmed to the last submitted sample. Returns
    /// [`Metadata::replaced_texts`] of the output. A partial output must
    /// be discarded if writing fails.
    pub fn write_matroska<W: Write + ?Sized>(
        &self,
        doc_type: DocType,
        default: bool,
        stream_tags: &[(String, String)],
        file_tags: &[(String, String)],
        limit: impl Into<TimeLimit>,
        out: &mut W,
    ) -> Result<usize, Error> {
        let limit = limit.into();
        if !self.is_opus() {
            return Err(Error::Unsupported("non-Opus audio in this output".into()));
        }
        let overflow = || Error::Matroska(coreav_mkv::Error::Overflow { offset: 0 });
        let (packets, end) = times(self).ok_or_else(overflow)?;
        let language = stream_tags
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("language"));
        let (title, name, tags) =
            tags_of_one(file_tags, stream_tags, self.encoder_tag(), Some(end));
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
            flags: Flags {
                default,
                ..Flags::default()
            },
        }];
        let metadata = Metadata {
            title,
            tags,
            chapters: Vec::new(),
            duration_ns: Some(end.checked_mul(1_000_000).ok_or_else(overflow)?),
        };
        let plan = plan_with_metadata(
            &tracks,
            &packets,
            Options {
                doc_type,
                ..Options::default()
            },
            &metadata,
            // The encode has bounded the packets it keeps.
            &coreav_mkv::Limits {
                max_element_bytes: MAX_TAG_BYTES as u64,
                max_retained_bytes: MAX_TAG_BYTES as u64,
                max_index_bytes: u64::MAX,
                ..coreav_mkv::Limits::default()
            },
        )
        .map_err(failed)?;
        let mut source = self.packets(&limit)?;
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
        Ok(metadata.replaced_texts(&tracks))
    }
}
