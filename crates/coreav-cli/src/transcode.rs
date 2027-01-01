//! `coreav transcode` (`docs/design/transcode.md`; experimental for sources
//! other than H.264): the
//! request from the command's arguments, the decoder backends and the
//! encoder's sandbox launcher of this build, and the `coreav.transcode/1`
//! summary (`docs/schema/transcode-v1.md`).
//!
//! Built only with the `transcode` feature, which every decoder backend
//! feature turns on: a build without a decoder cannot transcode.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use coreav_isobmff::Source;
use coreav_isobmff_write::mkv_output::SourceMetadata;
use coreav_transcode::encoder::{FrameRate, RateControl};
use coreav_transcode::mp3::Mp3Audio;
use coreav_transcode::{
    AacAudio, AudioMode, OpusAudio, PixelFormat, Remuxed, Scale, SourceKind, Summary, TimeLimit,
    TranscodeOptions, parse_scale,
};
use coreav_worker::{EXEC_ARG, ExecLauncher, WorkerCommand};
use serde_json::{Value, json};

use crate::error::Failure;
use crate::output::WriteFailure;
use crate::strict_safe::{Encoder, StrictSafe};

pub mod av1;
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiagnosticHost {
    Sandbox,
    InProcess,
}

fn diagnostic_host(
    value: Option<std::ffi::OsString>,
    strict: StrictSafe,
) -> Result<Option<DiagnosticHost>, WriteFailure> {
    let Some(value) = value else {
        return Ok(None);
    };
    let host = if value == "0" {
        DiagnosticHost::Sandbox
    } else if value == "1" {
        DiagnosticHost::InProcess
    } else {
        return Err(WriteFailure::Rejected(Failure::Unsupported(
            "COREAV_DIAG_TRANSCODE_IN_PROCESS must be 0 or 1".into(),
        )));
    };
    if host == DiagnosticHost::InProcess {
        if strict.on() {
            return Err(WriteFailure::Rejected(Failure::StrictSafe(
                "in-process decoder diagnostics are unavailable in strict-safe mode".into(),
            )));
        }
        if !cfg!(any(feature = "dav1d", feature = "libvpx")) {
            return Err(WriteFailure::Rejected(Failure::Unsupported(
                "in-process decoder diagnostics need the dav1d or libvpx feature".into(),
            )));
        }
    }
    Ok(Some(host))
}

fn diagnostic_backends(host: Option<DiagnosticHost>) -> Vec<Box<dyn coreav_decode::Backend>> {
    if host != Some(DiagnosticHost::InProcess) {
        return Vec::new();
    }
    vec![
        #[cfg(feature = "dav1d")]
        Box::new(coreav_backend_dav1d::Dav1dBackend::default()),
        #[cfg(feature = "libvpx")]
        Box::new(coreav_backend_libvpx::LibvpxBackend::default()),
    ]
}

/// What `coreav transcode` asks for, from its arguments.
#[derive(Clone, Debug)]
pub struct Request {
    /// Explicit opt-in native H.264 preference.
    #[cfg(feature = "native-h264-encoder")]
    pub native_h264: Option<coreav_transcode::native_h264::NativeH264>,
    /// Matroska output profile, or the default MP4 output.
    pub matroska_output: Option<coreav_mkv::DocType>,
    /// What Matroska output, or MP4 output of a Matroska source, keeps of the
    /// source; only `coreav ffmpeg` asks.
    pub source_metadata: Option<Arc<SourceMetadata>>,
    /// FLV output with these tags of the source; only `coreav ffmpeg` asks.
    pub flv_output: Option<Vec<(String, String)>>,
    /// `--crf`.
    pub crf: Option<f32>,
    /// `--bitrate`, in kbit/s.
    pub bitrate: Option<u32>,
    /// `--preset`.
    pub preset: String,
    /// The encoder's maximum GOP length; only `coreav ffmpeg` asks.
    pub keyint: Option<u32>,
    /// The profile and level of the H.264 stream; only `coreav ffmpeg` asks.
    pub constraints: coreav_transcode::encoder::Constraints,
    /// `--scale`, read by [`parse_scale`].
    pub scale: Option<Scale>,
    /// The literal crop selected by the `ffmpeg` adapter.
    pub crop: Option<coreav_frame::Rect>,
    /// `TranscodeOptions::rotation`; only `coreav ffmpeg` sets it.
    pub rotation: coreav_transcode::Rotation,
    /// The size asked for without a scaler; only `coreav ffmpeg` asks.
    pub asked_size: Option<(u32, u32)>,
    /// `--audio none`.
    pub no_audio: bool,
    /// The audio streams to copy (source stream indices), instead of every
    /// one MP4 carries: an `ffmpeg` command line's selection.
    pub audio_streams: Option<Vec<usize>>,
    /// The cover pictures of an MP4 source to leave out, as
    /// `RemuxOptions::left_out_covers` names them: an `ffmpeg` command
    /// line's selection.
    pub left_out_covers: Vec<u64>,
    /// `RemuxOptions::enable_first_tracks`: only `coreav ffmpeg` asks.
    pub enable_first_tracks: bool,
    /// The chapters of MP4 output: only `coreav ffmpeg` asks.
    pub chapters: coreav_isobmff_write::Chapters,
    /// `RemuxOptions::ffmpeg_brands`: only `coreav ffmpeg` asks.
    pub ffmpeg_brands: bool,
    /// `--audio opus`: one audio stream encoded to Opus instead.
    pub opus: Option<OpusRequest>,
    /// `--audio aac`: one audio stream encoded to AAC-LC instead.
    pub aac: Option<AacRequest>,
    /// One audio stream encoded to MP3 instead; only `coreav ffmpeg` asks.
    pub mp3: Option<Mp3Audio>,
    /// One audio stream already decoded to 16-bit PCM; only `coreav ffmpeg`
    /// asks.
    pub pcm: Option<coreav_transcode::PcmAudio>,
    /// Match the FFmpeg adapter's terminal AAC sample timing in MP4.
    pub aac_mp4_tail: bool,
    /// Where the output starts, after the source's start.
    pub start: Option<coreav_transcode::OutputStart>,
    /// Where the output ends, before the source's end.
    pub limit: Option<coreav_transcode::OutputLimit>,
    /// The rate and places of the frames of a Matroska source, instead of
    /// their own times; only `coreav ffmpeg` asks.
    pub numbered: Option<coreav_transcode::Numbered>,
    /// The packet that FFmpeg starts to decode at; only `coreav ffmpeg` asks.
    pub first_decoded: usize,
    /// The packets from whose frames on the input's duration in `limit` counts
    /// anew; only `coreav ffmpeg` asks.
    pub limits_anew: std::collections::BTreeSet<usize>,
    /// The source's time at which the output starts where the frames keep
    /// their own times, in whole microseconds; only `coreav ffmpeg` asks.
    pub origin_us: i64,
    /// Where encoded audio that starts late starts, instead of silence up to
    /// it; only `coreav ffmpeg` asks.
    pub audio_start: Option<std::time::Duration>,
    /// Optional metadata bitrate for MP4-sourced copied AAC, MP3 and Opus.
    /// `None` preserves metadata rather than normalizing from the source clock.
    pub copied_audio_bit_rate: Option<coreav_isobmff_write::CopiedAudioBitRate>,
    /// Optional actual AAC-encoder stdin capture.
    #[cfg(feature = "input-capture")]
    pub input_capture: Option<coreav_transcode::capture::Target>,
    /// The pixel format the encoder must be given (`-pix_fmt`).
    pub pixel_format: Option<PixelFormat>,
    /// The size the source's frames must decode to; only `coreav ffmpeg` asks.
    pub frame_size: Option<(u32, u32)>,
    /// Refuse a stream whose frame size changes, instead of resizing it.
    pub one_size: bool,
    /// `--encoder`, as strict-safe mode allows it.
    pub encoder: Encoder,
    /// `--x264`.
    pub x264: Option<PathBuf>,
    /// `--ffmpeg`.
    pub ffmpeg: Option<PathBuf>,
    /// `--threads`.
    pub threads: Option<u32>,
    /// When the work ends: `--timeout`, or once nothing finishes any more.
    pub time: TimeLimit,
    /// `--strict-safe`: no FFmpeg decoder.
    pub strict_safe: StrictSafe,
    /// Where the errors that the decoder reported go; only `coreav ffmpeg`
    /// asks.
    pub reported: Option<crate::strict_safe::Reported>,
}

/// The audio stream encoded to Opus, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpusRequest {
    /// The source stream; `None` for the first audio stream CoreAV decodes.
    pub stream: Option<usize>,
    /// Bits a second; `None` for 64,000 for mono and 96,000 for stereo.
    pub bitrate: Option<u32>,
    /// How to encode.
    pub options: coreav_transcode::audio::OpusOptions,
}

/// The audio stream encoded to AAC-LC, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacRequest {
    /// The source stream; `None` for the first audio stream CoreAV decodes.
    pub stream: Option<usize>,
    /// Bits a second; `None` for the `aac` encoder's own default.
    pub bitrate: Option<u32>,
}

/// The `--scale` value, or the usage message.
pub fn scale(text: &str) -> Result<Scale, String> {
    parse_scale(text).ok_or_else(|| {
        format!(
            "--scale must be W:H, each side 1 to 16384 pixels, -1 (keep the aspect ratio) or -2 (keep it, even), not '{text}'"
        )
    })
}

/// Transcodes `source` as `request` asks, writing the MP4 to `out`, which
/// the caller renames to `output` (the spool file goes next to it). `this`
/// is the running program: the sandboxed decode backends run it as their
/// worker, and the encoder runs under it as the sandbox launcher.
pub fn make<S: Source>(
    request: &Request,
    this: Option<&Path>,
    source: S,
    output: &Path,
    out: &mut dyn std::io::Write,
) -> Result<Value, WriteFailure> {
    run(request, this, source, output, out).map(|summary| document(&summary))
}

/// [`make`], with the summary of what it wrote.
pub fn run<S: Source>(
    request: &Request,
    this: Option<&Path>,
    mut source: S,
    output: &Path,
    out: &mut dyn std::io::Write,
) -> Result<Summary, WriteFailure> {
    let host = diagnostic_host(
        std::env::var_os("COREAV_DIAG_TRANSCODE_IN_PROCESS"),
        request.strict_safe,
    )?;
    let Some(this) = this else {
        return Err(WriteFailure::Rejected(Failure::Unsupported(
            "cannot find the path of the running coreav command, which runs the encoder".into(),
        )));
    };
    let matroska = crate::matroska::detect_source(&mut source).map_err(WriteFailure::Rejected)?;
    let kind = if matroska {
        SourceKind::Matroska
    } else {
        SourceKind::Mp4
    };
    let frame_rates = source_rates(&mut source, &request.time)?;
    let options = TranscodeOptions {
        #[cfg(feature = "native-h264-encoder")]
        native_h264: request.native_h264,
        matroska_output: request.matroska_output,
        source_metadata: request.source_metadata.clone(),
        flv_output: request.flv_output.clone(),
        rate: match (request.bitrate, request.crf) {
            (Some(kbps), _) => RateControl::Bitrate(kbps),
            (None, Some(q)) => RateControl::Crf(q),
            (None, None) => RateControl::Crf(23.0),
        },
        preset: request.preset.clone(),
        keyint: request.keyint,
        constraints: request.constraints,
        scale: request.scale,
        crop: request.crop,
        rotation: request.rotation,
        asked_size: request.asked_size,
        pixel_format: request.pixel_format,
        frame_size: request.frame_size,
        one_size: request.one_size,
        audio: match (
            &request.pcm,
            &request.audio_streams,
            request.no_audio,
            request.opus,
            request.aac,
            &request.mp3,
        ) {
            (_, _, true, ..) => AudioMode::None,
            (Some(pcm), ..) => AudioMode::Pcm(pcm.clone()),
            (None, _, false, Some(opus), ..) => AudioMode::Opus(OpusAudio {
                stream: opus.stream,
                bitrate: opus.bitrate,
                options: opus.options,
                program: this.to_path_buf(),
            }),
            (None, _, false, None, Some(aac), _) => AudioMode::Aac(AacAudio {
                stream: aac.stream,
                bitrate: aac.bitrate,
                #[cfg(feature = "input-capture")]
                input_capture: request.input_capture.clone(),
            }),
            (None, _, false, None, None, Some(mp3)) => AudioMode::Mp3(mp3.clone()),
            (None, Some(streams), false, None, None, None) => AudioMode::Streams(streams.clone()),
            (None, None, false, None, None, None) => AudioMode::Copy,
        },
        left_out_covers: request.left_out_covers.clone(),
        enable_first_tracks: request.enable_first_tracks,
        chapters: request.chapters.clone(),
        ffmpeg_brands: request.ffmpeg_brands,
        aac_mp4_tail: request.aac_mp4_tail,
        start: request.start,
        limit: request.limit,
        numbered: request.numbered.clone(),
        first_decoded: request.first_decoded,
        limits_anew: request.limits_anew.clone(),
        origin_us: request.origin_us,
        audio_start: request.audio_start,
        copied_audio_bit_rate: request.copied_audio_bit_rate,
        encoder: request.encoder.choice(),
        x264: request.x264.clone(),
        ffmpeg: request.ffmpeg.clone(),
        threads: request.threads,
        frame_rates,
        time: Some(request.time.clone()),
        ..TranscodeOptions::default()
    };
    let launcher = ExecLauncher {
        command: WorkerCommand {
            program: this.to_path_buf(),
            args: request.strict_safe.entry(EXEC_ARG),
        },
    };
    // The decoder's own thread choice; the default policy's order (native,
    // dav1d and libvpx before the fallback), as `coreav thumbnail` without
    // `--exact`. Frames in the worker's shared memory are lent, not copied
    // out: the transcode passes each one on to the encoder and drops it.
    let clock = request.time.clock().cloned();
    let decoders = crate::thumbnail::backends(Some(this), 0, true, clock, request.strict_safe);
    let direct = diagnostic_backends(host);
    let mut backends = decoders.list();
    backends.retain(|backend| !direct.iter().any(|other| other.kind() == backend.kind()));
    backends.extend(direct.iter().map(|backend| backend.as_ref()));
    let summary = coreav_transcode::transcode(
        &mut source,
        kind,
        &options,
        &backends,
        Some(&launcher),
        output,
        out,
    )
    .map_err(|e| decoders.explain(failure(e)))?;
    if host.is_some() {
        let isolation = match summary.video.decoder.isolation {
            coreav_decode::Isolation::InProcess => "in-process",
            coreav_decode::Isolation::Sandboxed => "sandbox",
        };
        eprintln!("coreav-diagnostic-decoder-host: {isolation}");
    }
    if let Some(reported) = &request.reported {
        reported.add(&decoders);
    }
    Ok(summary)
}

fn raw_options(request: &Request) -> TranscodeOptions {
    TranscodeOptions {
        rate: match (request.bitrate, request.crf) {
            (Some(kbps), _) => RateControl::Bitrate(kbps),
            (None, crf) => RateControl::Crf(crf.unwrap_or(23.0)),
        },
        preset: request.preset.clone(),
        keyint: request.keyint,
        constraints: request.constraints,
        encoder: request.encoder.choice(),
        x264: request.x264.clone(),
        ffmpeg: request.ffmpeg.clone(),
        threads: request.threads,
        time: Some(request.time.clone()),
        ..TranscodeOptions::default()
    }
}

/// Checks that [`make_raw`] takes the frames and the request, without reading.
pub(crate) fn check_raw(
    request: &Request,
    video: coreav_transcode::RawVideo,
) -> Result<(), WriteFailure> {
    video.check(&raw_options(request)).map_err(failure)
}

/// Encodes `first` and the pictures after it as [`make`] encodes a source.
pub(crate) fn make_raw<F: coreav_transcode::Frames>(
    request: &Request,
    this: &Path,
    video: coreav_transcode::RawVideo,
    first: coreav_frame::Picture,
    rest: &mut F,
    output: &Path,
    out: &mut dyn std::io::Write,
) -> Result<coreav_transcode::RawSummary, WriteFailure> {
    let launcher = ExecLauncher {
        command: WorkerCommand {
            program: this.to_path_buf(),
            args: request.strict_safe.entry(EXEC_ARG),
        },
    };
    coreav_transcode::encode_raw(
        first,
        rest,
        video,
        &raw_options(request),
        vec![crate::ffmpeg::raw_audio::encoder_metadata()],
        Some(&launcher),
        output,
        out,
    )
    .map_err(failure)
}

/// Reads source rates within `time`. Read boundaries check it; an ongoing
/// synchronous read cannot be interrupted.
fn source_rates<S: Source>(
    source: &mut S,
    time: &TimeLimit,
) -> Result<Vec<(usize, FrameRate)>, WriteFailure> {
    let mut source = RateSource { source, time };
    let rates = match source.len() {
        Ok(_) => crate::ffprobe::source_frame_rates(&mut source)
            .map(|rates| {
                rates
                    .into_iter()
                    .filter_map(|(index, text)| {
                        let (num, den) = crate::ffprobe::parse_rate(&text)?;
                        Some((
                            index,
                            FrameRate {
                                num: u32::try_from(num).ok()?,
                                den: u32::try_from(den).ok()?,
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    if time.reached() {
        return Err(failure(coreav_transcode::Error::Decode(match time {
            TimeLimit::Progress(progress) => progress.error(),
            TimeLimit::Deadline(_) => coreav_decode::Error::new(
                coreav_decode::ErrorKind::Timeout,
                "the transcode took longer than its timeout",
            ),
        })));
    }
    Ok(rates)
}

struct RateSource<'a, S> {
    source: &'a mut S,
    time: &'a TimeLimit,
}

impl<S> RateSource<'_, S> {
    fn check(&self) -> Result<(), coreav_isobmff::Error> {
        if self.time.reached() {
            return Err(coreav_isobmff::Error::Io(std::io::ErrorKind::TimedOut));
        }
        Ok(())
    }
}

impl<S: Source> Source for RateSource<'_, S> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        self.check()?;
        let result = self.source.len();
        self.check()?;
        result
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
        self.check()?;
        let result = self.source.read_exact_at(offset, buf);
        self.check()?;
        result
    }
}

/// The `kind` of a copied stream that is not audio. Audio is a separate
/// array and does not carry `kind`.
fn copied_kind(kind: coreav_mkv::TrackKind) -> &'static str {
    match kind {
        coreav_mkv::TrackKind::Video => "video",
        coreav_mkv::TrackKind::Subtitle => "subtitle",
        coreav_mkv::TrackKind::Data | coreav_mkv::TrackKind::Audio => "data",
    }
}

/// The `coreav.transcode/1` summary.
pub fn document(summary: &Summary) -> Value {
    let video = &summary.video;
    document_common(
        "coreav.transcode/1",
        json!({
            "stream_index": video.stream_index,
            "codec": video.codec.name(),
            "frames": video.frames,
            "dropped_frames": video.dropped_frames,
            "not_presented": video.not_presented,
            "backend": video.decoder.backend.name(),
            "encoder": video.encoder,
            "width": video.width,
            "height": video.height,
            "sample_aspect": video.sample_aspect.map(|(n, d)| format!("{n}:{d}")),
            "frame_rate": {"num": video.frame_rate.num, "den": video.frame_rate.den},
        }),
        &summary.remux,
        summary.audio.as_ref(),
    )
}

fn document_common(
    schema: &str,
    video: Value,
    remux: &Remuxed,
    encoded_audio: Option<&coreav_transcode::AudioSummary>,
) -> Value {
    let mut audio = Vec::new();
    let mut other = Vec::new();
    let mut dropped = Vec::new();
    let bytes;
    let reason = |r: coreav_isobmff_write::TrackDropReason| {
        use coreav_isobmff_write::TrackDropReason as R;
        match r {
            R::NotSelected => ("not_selected", None),
            R::CodecNotAllowed => ("codec_not_allowed", None),
            R::Unsupported { reason } => ("unsupported", Some(reason)),
        }
    };
    match remux {
        Remuxed::Flv(written) => bytes = written.bytes_written,
        Remuxed::OutputMatroska(remuxed) => {
            bytes = remuxed.bytes_written;
            for t in remuxed.tracks.iter().filter(|t| !t.replaced) {
                match t.codec.kind() {
                    coreav_mkv::TrackKind::Audio => {
                        audio.push(json!({
                            "stream_index": t.stream_index,
                            "codec": t.codec.name(),
                        }));
                    }
                    kind => {
                        other.push(json!({
                            "stream_index": t.stream_index,
                            "kind": copied_kind(kind),
                            "codec": t.codec.name(),
                        }));
                    }
                }
            }
        }
        Remuxed::Mp4(remuxed) => {
            bytes = remuxed.bytes_written;
            for t in remuxed.tracks.iter().filter(|t| !t.replaced) {
                let entry = json!({
                    "stream_index": t.stream_index,
                    "codec": crate::names::codec(t.codec),
                });
                if t.kind == coreav_isobmff::TrackKind::Audio {
                    audio.push(entry);
                } else {
                    other.push(json!({
                        "stream_index": t.stream_index,
                        "kind": crate::names::kind(t.kind),
                        "codec": crate::names::codec(t.codec),
                    }));
                }
            }
            for d in &remuxed.dropped_tracks {
                let (reason, message) = reason(d.reason);
                dropped.push(json!({
                    "stream_index": d.stream_index,
                    "reason": reason,
                    "message": message,
                }));
            }
        }
        Remuxed::Matroska(remuxed) => {
            bytes = remuxed.bytes_written;
            for t in remuxed.tracks.iter().filter(|t| !t.replaced) {
                if t.kind == coreav_mkv::TrackKind::Audio {
                    audio.push(json!({
                        "stream_index": t.stream_index,
                        "codec": t.codec.name(),
                    }));
                } else {
                    other.push(json!({
                        "stream_index": t.stream_index,
                        "kind": match t.kind {
                            coreav_mkv::TrackKind::Video => "video",
                            coreav_mkv::TrackKind::Audio => "audio",
                            coreav_mkv::TrackKind::Subtitle => "subtitle",
                            coreav_mkv::TrackKind::Data => "data",
                        },
                        "codec": t.codec.name(),
                    }));
                }
            }
            for d in &remuxed.dropped_tracks {
                let (reason, message) = reason(d.reason);
                dropped.push(json!({
                    "stream_index": d.stream_index,
                    "reason": reason,
                    "message": message,
                }));
            }
        }
    }
    #[cfg_attr(not(feature = "input-capture"), allow(unused_mut))]
    let mut document = serde_json::Map::from_iter([
        ("schema".into(), json!(schema)),
        ("output".into(), json!({"bytes": bytes})),
        ("video".into(), video),
        ("audio".into(), Value::Array(audio)),
        (
            "encoded_audio".into(),
            encoded_audio
                .map(|a| {
                    json!({
                        "stream_index": a.stream_index,
                        "codec": a.codec.name(),
                        "sample_rate": a.sample_rate,
                        "encoder": a.encoder,
                        "channels": a.channels,
                        "bit_rate": a.bitrate,
                        "samples": a.samples,
                        "pre_skip": a.pre_skip,
                        "packets": a.packets,
                    })
                })
                .unwrap_or(Value::Null),
        ),
        ("other".into(), Value::Array(other)),
        ("dropped".into(), Value::Array(dropped)),
    ]);
    #[cfg(feature = "input-capture")]
    if let Some(capture) = encoded_audio.and_then(|audio| audio.input_capture.as_ref()) {
        document.insert("input_capture".into(), json!(capture));
    }
    Value::Object(document)
}

/// The failure of a transcode.
pub(crate) fn failure(error: coreav_transcode::Error) -> WriteFailure {
    use coreav_transcode::Error as E;
    match error {
        E::NativeIneligible(what) => WriteFailure::Rejected(Failure::Unsupported(what.into())),
        E::Isobmff(e) => WriteFailure::Rejected(Failure::Library(e)),
        E::Matroska(e) => WriteFailure::Rejected(Failure::Matroska(e)),
        E::Invalid(what) => WriteFailure::Rejected(Failure::Invalid(what)),
        E::Decode(e) => WriteFailure::Rejected(Failure::VideoDecode(e)),
        E::Encode(e) => WriteFailure::Rejected(Failure::Encode(e)),
        E::Unsupported(what) => WriteFailure::Rejected(Failure::Unsupported(what)),
        E::Remux(e) => writer_failure(e.into()),
        E::MatroskaRemux(e) => writer_failure(e.into()),
        E::Spool(kind) => WriteFailure::Rejected(Failure::Io(kind)),
        E::Audio(e) => WriteFailure::from(e),
        E::NoAudioSamples => WriteFailure::Rejected(Failure::Unsupported(
            "the audio stream has no samples".into(),
        )),
    }
}

/// A failure of the MP4 writer, which runs after the encode: an I/O error
/// or a limit as it is, anything else as a failed backend (`decode`,
/// "encoding: writing the MP4: ..."), never a refusal's or a malformed
/// input's kind (`docs/design/transcode.md`, `transcode-v1.md`).
fn writer_failure(failure: WriteFailure) -> WriteFailure {
    let object = failure.to_json();
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if failure.is_io() || kind == "io" || kind == "limit" {
        return failure;
    }
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    WriteFailure::Object {
        json: json!({
            "schema": "coreav.error/1",
            "kind": "decode",
            "limit": null,
            "offset": null,
            "message": format!("encoding: writing the MP4: {message}"),
        }),
        io: false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn in_process_diagnostics_refuse_strict_safe() {
        assert!(matches!(
            diagnostic_host(Some("1".into()), StrictSafe::new(true)),
            Err(WriteFailure::Rejected(Failure::StrictSafe(message)))
                if message == "in-process decoder diagnostics are unavailable in strict-safe mode"
        ));
    }

    struct SlowSource {
        lengths: usize,
        reads: usize,
        delay: Duration,
    }

    impl Source for SlowSource {
        fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
            self.lengths += 1;
            Ok(16)
        }

        fn read_exact_at(&mut self, _: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
            self.reads += 1;
            std::thread::sleep(self.delay);
            buf.fill(0);
            Ok(())
        }
    }

    #[test]
    fn rate_probing_consumes_the_transcode_timeout() {
        let mut source = SlowSource {
            lengths: 0,
            reads: 0,
            delay: Duration::from_millis(50),
        };
        let within = |budget| TimeLimit::from(Instant::now() + budget);
        let error = source_rates(&mut source, &within(Duration::ZERO)).unwrap_err();
        assert_eq!(error.to_json()["limit"], "timeout");
        assert_eq!((source.lengths, source.reads), (0, 0));
        let error = source_rates(&mut source, &within(Duration::from_millis(1))).unwrap_err();
        assert_eq!(error.to_json()["limit"], "timeout");
        assert!(source.reads <= 1);
        let budget = Duration::from_secs(10);
        let time = within(budget);
        let rates =
            source_rates(&mut source, &time).unwrap_or_else(|error| panic!("{}", error.to_json()));
        let remaining = time.left();
        assert!(rates.is_empty());
        assert!(remaining <= budget - source.delay);
        assert!(!remaining.is_zero());
    }

    #[test]
    fn ffmpeg_native_retry_uses_only_the_original_deadline() {
        let mut source = SlowSource {
            lengths: 0,
            reads: 0,
            delay: Duration::ZERO,
        };
        let remaining = Duration::from_secs(2);
        let time = TimeLimit::from(Instant::now() + remaining);
        source_rates(&mut source, &time).unwrap_or_else(|error| panic!("{}", error.to_json()));
        let left = time.left();
        assert!(!left.is_zero());
        assert!(left <= remaining);
        source.lengths = 0;
        source.reads = 0;
        let error = source_rates(&mut source, &Instant::now().into()).unwrap_err();
        assert_eq!(error.to_json()["limit"], "timeout");
        assert_eq!((source.lengths, source.reads), (0, 0));
    }

    #[test]
    fn rate_probe_stops_reads_after_the_deadline() {
        let mut source = SlowSource {
            lengths: 0,
            reads: 0,
            delay: Duration::ZERO,
        };
        let mut probe = RateSource {
            source: &mut source,
            time: &Instant::now().into(),
        };
        let expired = coreav_isobmff::Error::Io(std::io::ErrorKind::TimedOut);
        assert_eq!(probe.len(), Err(expired.clone()));
        assert_eq!(probe.read_exact_at(0, &mut [0; 16]), Err(expired));
        assert_eq!((source.lengths, source.reads), (0, 0));
    }

    #[test]
    fn rate_probe_does_not_scan_declared_sample_count() {
        fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            [
                ((payload.len() + 8) as u32).to_be_bytes().as_slice(),
                kind.as_slice(),
                payload,
            ]
            .concat()
        }
        fn words(values: &[u32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_be_bytes()).collect()
        }
        fn full(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            bx(kind, &[vec![0; 4], payload.to_vec()].concat())
        }
        const COUNT: u32 = 10_000_000;
        let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
        let offset = (ftyp.len() + 8) as u32;
        let mut entry = vec![0; 78];
        entry[6..8].copy_from_slice(&1u16.to_be_bytes());
        entry[24..26].copy_from_slice(&64u16.to_be_bytes());
        entry[26..28].copy_from_slice(&48u16.to_be_bytes());
        let stbl = bx(
            b"stbl",
            &[
                full(b"stsd", &[words(&[1]), bx(b"avc1", &entry)].concat()),
                full(b"stts", &words(&[1, COUNT, 200])),
                full(b"ctts", &words(&[1, COUNT, 200])),
                full(b"stsc", &words(&[1, 1, COUNT, 1])),
                full(b"stsz", &words(&[1, COUNT])),
                full(b"stco", &words(&[1, offset])),
                full(b"stss", &words(&[1, 1])),
            ]
            .concat(),
        );
        let mvhd = full(b"mvhd", &[words(&[0, 0, 1000, 1600]), vec![0; 80]].concat());
        let tkhd = full(b"tkhd", &[words(&[0, 0, 1, 0, 1600]), vec![0; 60]].concat());
        let mdhd = full(
            b"mdhd",
            &[words(&[0, 0, 1000, 1600]), vec![0x55, 0xc4, 0, 0]].concat(),
        );
        let hdlr = full(
            b"hdlr",
            &[words(&[0]), b"vide".to_vec(), vec![0; 13]].concat(),
        );
        let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &stbl)].concat());
        let moov = bx(
            b"moov",
            &[mvhd, bx(b"trak", &[tkhd, mdia].concat())].concat(),
        );
        let file = [ftyp, bx(b"mdat", &vec![0; COUNT as usize]), moov].concat();
        let mut source = coreav_isobmff::SliceSource::new(&file);
        let time = TimeLimit::from(Instant::now() + Duration::from_secs(1));
        let rates =
            source_rates(&mut source, &time).unwrap_or_else(|error| panic!("{}", error.to_json()));
        assert_eq!(rates, vec![(0, FrameRate { num: 5, den: 1 })]);
    }

    #[test]
    fn writer_failures_are_never_refusals() {
        use coreav_isobmff_write::ExtractError;
        let refused =
            WriteFailure::from(ExtractError::Source(coreav_isobmff::Error::Unsupported {
                reason: "x",
            }));
        let object = writer_failure(refused).to_json();
        assert_eq!(object["kind"], "decode");
        assert!(
            object["message"]
                .as_str()
                .unwrap()
                .starts_with("encoding: writing the MP4:")
        );
        let structure =
            WriteFailure::from(ExtractError::Source(coreav_isobmff::Error::Truncated {
                offset: 7,
            }));
        assert_eq!(writer_failure(structure).to_json()["kind"], "decode");
        let full = WriteFailure::from(ExtractError::Write(std::io::ErrorKind::StorageFull));
        let kept = writer_failure(full);
        assert!(kept.is_io());
        assert_eq!(kept.to_json()["kind"], "io");
        let encoder = Failure::Encode(coreav_decode::Error::new(
            coreav_decode::ErrorKind::Unsupported,
            "x",
        ));
        assert_eq!(encoder.to_json()["kind"], "decode");
        let late = Failure::Encode(coreav_decode::Error::new(
            coreav_decode::ErrorKind::Timeout,
            "x",
        ));
        assert_eq!(late.to_json()["limit"], "timeout");
    }

    #[test]
    fn copied_streams_land_by_media_type() {
        use coreav_decode::{BackendKind, DecoderInfo, Isolation};
        use coreav_isobmff_write::mkv_output::{OutputSummary, OutputTrack};
        use coreav_mkv::Codec;
        let summary = Summary {
            video: coreav_transcode::VideoSummary {
                stream_index: 0,
                codec: coreav_decode::Codec::H264,
                frames: 1,
                dropped_frames: 0,
                not_presented: 0,
                decoder: DecoderInfo {
                    backend: BackendKind::Native,
                    isolation: Isolation::InProcess,
                    decoder: "h264".into(),
                },
                skipped: Vec::new(),
                encoder: "x264",
                width: 2,
                height: 2,
                sample_aspect: None,
                frame_rate: FrameRate { num: 1, den: 1 },
            },
            audio: None,
            remux: Remuxed::OutputMatroska(OutputSummary {
                left_out: 0,
                replaced_texts: 0,
                bytes_written: 1,
                tracks: vec![
                    OutputTrack {
                        stream_index: 0,
                        codec: Codec::H264,
                        replaced: true,
                    },
                    OutputTrack {
                        stream_index: 1,
                        codec: Codec::H264,
                        replaced: false,
                    },
                    OutputTrack {
                        stream_index: 2,
                        codec: Codec::Aac,
                        replaced: false,
                    },
                    OutputTrack {
                        stream_index: 3,
                        codec: Codec::SubRip,
                        replaced: false,
                    },
                ],
            }),
        };
        let document = document(&summary);
        assert_eq!(
            document["audio"],
            json!([{"stream_index": 2, "codec": "aac"}])
        );
        assert_eq!(
            document["other"],
            json!([
                {"stream_index": 1, "kind": "video", "codec": "h264"},
                {"stream_index": 3, "kind": "subtitle", "codec": "subrip"}
            ])
        );
    }

    #[test]
    fn scale_messages() {
        assert!(scale("-2:360").is_ok());
        let message = scale("0:360").unwrap_err();
        assert!(message.contains("'0:360'"), "{message}");
    }
}
