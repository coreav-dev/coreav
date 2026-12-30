//! Transcoding to H.264 in MP4 (`docs/design/transcode.md`; experimental for
//! sources other than H.264):
//! one video stream decoded through CoreAV's decode boundary, encoded by an
//! operator-provided encoder program (an `x264` binary, or `ffmpeg -c:v
//! libx264`) run as a separate, resource-limited process, and muxed with
//! the source's audio copied.
//!
//! - [`annexb`] reads the encoder's H.264 byte stream back into MP4
//!   samples: access units, picture order counts and presentation order,
//!   and the `avcC` record.
//! - [`timing`] gives the samples' decode and presentation times from the
//!   source frames' timestamps and the pictures' presentation order.
//! - [`encoder`] runs the encoder program: its command line, the frames to
//!   its standard input and its byte stream from its standard output.
//! - [`rawmkv`] writes the frames with their times as Matroska, for
//!   `ffmpeg -c:v libx264`, which cannot read times with raw video.
//! - [`x264mkv`] reads the byte stream from the Matroska that x264 writes
//!   where its rate control must not count the parameter sets.
//! - [`scale`] reads `--scale W:H` and gives the output size.
//! - [`pipeline`] is the whole transcode: [`transcode`] decodes the source's
//!   video stream, encodes its presented frames and writes the MP4 with the
//!   source's audio copied.
//! - [`ffv1`] encodes unconverted planar samples natively and writes one
//!   video track through the Matroska packet writer.

#![forbid(unsafe_code)]

pub mod aac;
pub mod annexb;
pub mod audio;
#[cfg(feature = "svt-av1")]
pub mod av1;
#[cfg(feature = "input-capture")]
pub mod capture;
pub mod contract;
pub mod encoder;
pub mod ffv1;
mod matroska;
pub mod mp3;
#[cfg(feature = "h264-native")]
pub mod native_h264;
#[cfg(feature = "opus-native")]
mod native_opus;
mod ogg;
pub mod pcm;
pub mod pipeline;
pub mod progress;
pub mod rawmkv;
pub mod scale;
pub mod selection;
pub mod timing;
pub mod x264mkv;

pub use aac::AacAudio;
pub use audio::{AudioSummary, OpusAudio};
pub use coreav_frame::PixelFormat;
pub use coreav_isobmff_write::Rotation;
pub use pcm::{PcmAudio, PcmWriter};
pub use pipeline::{
    AudioMode, Error, Numbered, OutputLimit, OutputStart, Place, Remuxed, SourceKind, Summary,
    TranscodeOptions, VideoSummary, transcode,
};
pub use pipeline::{Frames, Idle, RawFrames, RawSummary, RawVideo, encode_raw};
pub use progress::{Progress, TimeLimit};
pub use scale::{Scale, Side, parse_scale};

#[cfg(feature = "svt-av1")]
pub use pipeline::{
    Av1Encoding, Av1Options, Av1Summary, Av1Transcode, Av1VideoSummary, CommonOptions,
};
