//! The `coreav.error/1` object printed on stderr (`docs/schema/probe-v1.md`).

use coreav_isobmff::{Error, LimitKind};
use serde_json::{Value, json};

/// Why a probe produced no output.
pub enum Failure {
    /// The library rejected the file or could not read it.
    Library(Error),
    /// The Matroska library rejected the file or could not read it.
    Matroska(coreav_mkv::Error),
    /// The transport stream library rejected the file or could not read it.
    Mpegts(coreav_mpegts::Error),
    /// The text library went past a limit of its own (`coreav_text::TextLimits`).
    TextLimit {
        /// The limit.
        limit: coreav_text::TextLimitKind,
        /// Offset of the sample at which it was exceeded.
        offset: u64,
    },
    /// The file could not be inspected before probing.
    Io(std::io::ErrorKind),
    /// The file cannot be processed as asked, for the reason given.
    Unsupported(String),
    /// The video stream breaks a rule of its codec's specification, the
    /// one given.
    Invalid(&'static str),
    /// A remote object could not be read, for the reason given (an I/O
    /// error: exit 3).
    Remote(String),
    /// The audio decoder rejected the stream: the `coreav.error/1` object
    /// built from its error (`crate::decode_audio`).
    Decode(Value),
    /// Video decoding failed, or no decoder backend could decode the
    /// stream (`coreav thumbnail`).
    VideoDecode(coreav_decode::Error),
    /// The encoder program of `coreav transcode` failed, was stopped at
    /// the deadline, or wrote a stream that does not match its frames.
    Encode(coreav_decode::Error),
    /// The time asked for is at or after the end of the video.
    OutOfRange,
    /// Strict-safe mode refused what would run an `ffmpeg` program, for
    /// the reason given, which names the way out (`crate::strict_safe`):
    /// exit status 4.
    StrictSafe(String),
}

impl Failure {
    /// Wraps a library error.
    pub fn library(error: Error) -> Self {
        Self::Library(error)
    }

    /// Wraps a transport stream library error.
    pub fn mpegts(error: coreav_mpegts::Error) -> Self {
        Self::Mpegts(error)
    }

    /// Wraps an I/O error from the standard library.
    pub fn io(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }

    /// The file could not be opened or read, as opposed to being rejected.
    pub fn is_io(&self) -> bool {
        matches!(
            self,
            Self::Io(_)
                | Self::Remote(_)
                | Self::Library(Error::Io(_))
                | Self::Matroska(coreav_mkv::Error::Io(_))
                | Self::Mpegts(coreav_mpegts::Error::Io(_))
        ) || matches!(self, Self::VideoDecode(e) | Self::Encode(e) if e.kind == coreav_decode::ErrorKind::Io)
    }

    /// The source is damaged or cut short, as opposed to one that is not
    /// supported, a limit or time limit reached, or an encoder that failed.
    pub fn is_damage(&self) -> bool {
        use coreav_decode::ErrorKind;
        match self {
            Self::Library(error) => matches!(
                error,
                Error::Truncated { .. } | Error::InvalidBox { .. } | Error::Overflow { .. }
            ),
            Self::Matroska(error) => matches!(
                error,
                coreav_mkv::Error::Truncated { .. }
                    | coreav_mkv::Error::InvalidElement { .. }
                    | coreav_mkv::Error::Overflow { .. }
            ),
            Self::Decode(object) => matches!(
                object.get("kind").and_then(Value::as_str),
                Some("invalid_structure" | "truncated_structure")
            ),
            Self::VideoDecode(error) => {
                matches!(error.kind, ErrorKind::InvalidData | ErrorKind::Backend)
            }
            _ => false,
        }
    }

    /// A decoder or an encoder reached its time limit.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::VideoDecode(e) | Self::Encode(e) if e.kind == coreav_decode::ErrorKind::Timeout)
    }

    /// The file is in no format that CoreAV reads.
    pub fn is_unrecognized(&self) -> bool {
        matches!(self, Self::Library(Error::NotIsobmff))
    }

    /// The file isn't there.
    pub fn is_not_found(&self) -> bool {
        use std::io::ErrorKind::NotFound;
        matches!(
            self,
            Self::Io(NotFound) | Self::Library(Error::Io(NotFound))
        )
    }

    /// Strict-safe mode's refusal: exit status 4.
    pub fn is_strict_safe(&self) -> bool {
        matches!(self, Self::StrictSafe(_))
    }

    /// The error object.
    pub fn to_json(&self) -> Value {
        match self {
            Self::StrictSafe(message) => object("unsupported_feature", None, None, message),
            Self::Io(kind) => object("io", None, None, &format!("I/O error: {kind}")),
            Self::Remote(reason) => object("io", None, None, &format!("remote: {reason}")),
            Self::Decode(value) => value.clone(),
            Self::Invalid(what) => object(
                "invalid_structure",
                None,
                None,
                &format!("invalid structure: {what}"),
            ),
            Self::OutOfRange => object(
                "out_of_range",
                None,
                None,
                "the time is at or after the end of the video",
            ),
            Self::VideoDecode(error) => {
                let (kind, limit) = decode_kind(error.kind);
                object(kind, limit, None, &format!("decoding: {}", error.message))
            }
            // A failed backend: `decode`, its message saying which side. Only
            // the deadline, a limit and I/O keep their kinds; never a
            // refusal's (`unsupported_feature`), so that a defect of the
            // encoding side cannot pass as one (`transcode-v1.md`).
            Self::Encode(error) => {
                use coreav_decode::ErrorKind as K;
                let (kind, limit) = match error.kind {
                    K::Limit | K::Timeout | K::Io => decode_kind(error.kind),
                    K::CodecNotAllowed | K::Unsupported | K::InvalidData | K::Backend => {
                        ("decode", None)
                    }
                };
                object(kind, limit, None, &format!("encoding: {}", error.message))
            }
            Self::Unsupported(message) => object(
                "unsupported_feature",
                None,
                None,
                &format!("unsupported: {message}"),
            ),
            Self::TextLimit { limit, offset } => object(
                "limit",
                Some(limit.name()),
                Some(*offset),
                &coreav_text::TextError::LimitExceeded {
                    limit: *limit,
                    offset: *offset,
                }
                .to_string(),
            ),
            Self::Library(error) => {
                let (kind, offset) = match error {
                    Error::Truncated { offset } => ("truncated_structure", Some(*offset)),
                    Error::InvalidBox { offset, .. } | Error::Overflow { offset } => {
                        ("invalid_structure", Some(*offset))
                    }
                    Error::LimitExceeded { offset, .. } => ("limit", Some(*offset)),
                    Error::NotIsobmff => ("unsupported_container", None),
                    Error::Unsupported { .. } => ("unsupported_feature", None),
                    Error::CodecNotAllowed { .. } => ("codec_not_allowed", None),
                    // Only the commands that write ask for a track: the file
                    // has none of the kind asked for, or no stream with the
                    // index given. A refusal like the other unsupported cases.
                    Error::NoSuchTrack => ("unsupported_feature", None),
                    Error::InvalidStream { .. } => ("invalid_structure", None),
                    Error::Io(_) => ("io", None),
                };
                let limit = match error {
                    Error::LimitExceeded { limit, .. } => Some(limit_name(*limit)),
                    _ => None,
                };
                object(kind, limit, offset, &error.to_string())
            }
            Self::Matroska(error) => {
                use coreav_mkv::Error as E;
                let (kind, offset) = match error {
                    E::Truncated { offset } => ("truncated_structure", Some(*offset)),
                    E::InvalidElement { offset, .. } | E::Overflow { offset } => {
                        ("invalid_structure", Some(*offset))
                    }
                    E::LimitExceeded { offset, .. } => ("limit", Some(*offset)),
                    E::NotMatroska => ("unsupported_container", None),
                    E::Unsupported { .. } => ("unsupported_feature", None),
                    E::CodecNotAllowed { .. } => ("codec_not_allowed", None),
                    E::Io(_) => ("io", None),
                };
                let limit = match error {
                    E::LimitExceeded { limit, .. } => Some(matroska_limit_name(*limit)),
                    _ => None,
                };
                object(kind, limit, offset, &error.to_string())
            }
            Self::Mpegts(error) => {
                use coreav_mpegts::Error as E;
                let (kind, offset) = match error {
                    E::Invalid { offset, .. } => ("invalid_structure", Some(*offset)),
                    E::LimitExceeded { offset, .. } => ("limit", Some(*offset)),
                    E::NotTransportStream => ("unsupported_container", None),
                    // No program table within `max_probe_bytes`: the bytes
                    // are shaped like a transport stream but name no stream.
                    E::NoPrograms => ("invalid_structure", None),
                    E::CodecNotAllowed { .. } => ("codec_not_allowed", None),
                    E::Io(_) => ("io", None),
                };
                let limit = match error {
                    E::LimitExceeded { limit, .. } => Some(mpegts_limit_name(*limit)),
                    _ => None,
                };
                object(kind, limit, offset, &error.to_string())
            }
        }
    }
}

/// The `coreav.error/1` kind (and limit) of a decode boundary error.
fn decode_kind(kind: coreav_decode::ErrorKind) -> (&'static str, Option<&'static str>) {
    use coreav_decode::ErrorKind as K;
    match kind {
        K::CodecNotAllowed => ("codec_not_allowed", None),
        K::Limit => ("limit", None),
        K::Timeout => ("limit", Some("timeout")),
        K::Unsupported => ("unsupported_feature", None),
        K::InvalidData | K::Backend => ("decode", None),
        K::Io => ("io", None),
    }
}

/// The name of the [`coreav_mpegts::Limits`] field.
pub fn mpegts_limit_name(limit: coreav_mpegts::LimitKind) -> &'static str {
    use coreav_mpegts::LimitKind as L;
    match limit {
        L::ProbeBytes => "max_probe_bytes",
        L::ResyncBytes => "max_resync_bytes",
        L::Programs => "max_programs",
        L::Streams => "max_streams",
        L::PacketBytes => "max_packet_bytes",
        L::BufferedBytes => "max_buffered_bytes",
        L::ListingPackets => "max_listing_packets",
    }
}

/// The name of the [`coreav_mkv::Limits`] field.
pub fn matroska_limit_name(limit: coreav_mkv::LimitKind) -> &'static str {
    use coreav_mkv::LimitKind as L;
    match limit {
        L::Elements => "max_elements",
        L::ElementBytes => "max_element_bytes",
        L::RetainedBytes => "max_retained_bytes",
        L::IndexBytes => "max_index_bytes",
        L::PacketBytes => "max_packet_bytes",
        L::PlanningBytes => "max_planning_bytes",
        L::BlockWork => "max_block_work",
        L::Tracks => "max_tracks",
    }
}

fn object(kind: &str, limit: Option<&str>, offset: Option<u64>, message: &str) -> Value {
    json!({
        "schema": "coreav.error/1",
        "kind": kind,
        "limit": limit,
        "offset": offset,
        "message": message,
    })
}

/// The name of the [`coreav_isobmff::Limits`] field, or of the remote
/// reader's counter.
pub fn limit_name(limit: LimitKind) -> &'static str {
    match limit {
        LimitKind::TopLevelBoxes => "max_top_level_boxes",
        LimitKind::Depth => "max_depth",
        LimitKind::TotalBoxes => "max_total_boxes",
        LimitKind::BoxBytes => "max_box_bytes",
        LimitKind::RetainedBytes => "max_retained_bytes",
        LimitKind::TableBytes => "max_table_bytes",
        LimitKind::PacketBytes => "max_packet_bytes",
        LimitKind::PlanningBytes => "max_planning_bytes",
        LimitKind::SampleWork => "max_sample_work",
        LimitKind::Fragments => "max_fragments",
        LimitKind::Tracks => "max_tracks",
        LimitKind::MovieBytes => "max_movie_bytes",
        LimitKind::MovieRatio => "max_movie_ratio",
        LimitKind::ReadBytes => "read_bytes",
        LimitKind::ReadRequests => "read_requests",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_is_a_broken_or_cut_source_and_nothing_else() {
        use coreav_decode::ErrorKind;
        let video = |kind| Failure::VideoDecode(coreav_decode::Error::new(kind, ""));
        let audio = |kind: &str| Failure::Decode(json!({ "kind": kind }));
        let element = coreav_mkv::Error::InvalidElement {
            offset: 0,
            id: 0,
            reason: "",
        };
        for failure in [
            Failure::Library(Error::Truncated { offset: 0 }),
            Failure::Library(Error::Overflow { offset: 0 }),
            Failure::Matroska(coreav_mkv::Error::Truncated { offset: 0 }),
            Failure::Matroska(coreav_mkv::Error::Overflow { offset: 0 }),
            Failure::Matroska(element),
            audio("invalid_structure"),
            audio("truncated_structure"),
            video(ErrorKind::InvalidData),
            video(ErrorKind::Backend),
        ] {
            assert!(failure.is_damage(), "{}", failure.to_json());
        }
        let encoder = coreav_decode::Error::new(ErrorKind::Backend, "");
        let reason = "";
        for failure in [
            Failure::Library(Error::NotIsobmff),
            Failure::Library(Error::Unsupported { reason }),
            Failure::Library(Error::Io(std::io::ErrorKind::UnexpectedEof)),
            Failure::Matroska(coreav_mkv::Error::NotMatroska),
            Failure::Matroska(coreav_mkv::Error::Unsupported { reason }),
            Failure::Matroska(coreav_mkv::Error::Io(std::io::ErrorKind::UnexpectedEof)),
            audio("unsupported"),
            audio("limit_exceeded"),
            audio("timeout"),
            video(ErrorKind::Unsupported),
            video(ErrorKind::CodecNotAllowed),
            video(ErrorKind::Limit),
            video(ErrorKind::Timeout),
            video(ErrorKind::Io),
            Failure::Encode(encoder),
            Failure::Io(std::io::ErrorKind::NotFound),
            Failure::OutOfRange,
        ] {
            assert!(!failure.is_damage(), "{}", failure.to_json());
        }
    }
}
