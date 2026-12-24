//! The Opus encoder process (`docs/design/transcode.md`, "Opus audio";
//! policy record 0042): libopus in a process of its own, run by the sandbox
//! launcher ([`crate::exec`]) as the `coreav` program with [`ENCODE_ARG`]
//! first, and the parent's reader of what it writes back.
//!
//! The parent writes interleaved 32-bit little-endian float samples at the
//! rate of its [`Settings`] to the process's standard input and closes it at
//! the end of the stream. More than two channels are in the order of RFC
//! 7845 section 5.1.1.2. The process ([`encode_main`], with the `libopus`
//! feature) writes to its standard output:
//!
//! - a header: the 4 bytes `Opus`, then the pre-skip (the encoder's delay
//!   in samples at 48 kHz) as 16 bits little-endian;
//! - one record per packet, in order: its length (1 to
//!   [`Settings::max_packet_bytes`]) as 16 bits little-endian, then its
//!   bytes. Every packet codes [`Settings::frame_samples`] samples; the last
//!   input frame is padded with silence, and silent frames follow until the
//!   packets cover the pre-skip and every input sample.
//!
//! The process is untrusted: [`PacketReader`] checks the header, every
//! record's length and every packet's structure (RFC 6716 section 3) and
//! duration before a byte of it is used, and the end of the stream; the
//! caller checks the packet count against the samples it sent
//! ([`packets_for`]).

#![forbid(unsafe_code)]

use std::ffi::OsString;

/// The argument after which the `coreav` binary runs as the Opus encoder.
pub const ENCODE_ARG: &str = "__coreav_opus_encode";

/// Samples per channel of a packet when nothing else is asked: 20 ms at
/// 48 kHz.
pub const FRAME_SAMPLES: u32 = 960;

/// The packet durations, in samples at 48 kHz: 2.5, 5, 10, 20, 40, 60, 80,
/// 100 and 120 ms.
pub const FRAME_SIZES: [u32; 9] = [120, 240, 480, 960, 1920, 2880, 3840, 4800, 5760];

/// The sample rates the encoder takes, lowest first.
pub const SAMPLE_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

/// The largest frame (RFC 6716 section 3.4, R2).
const MAX_FRAME: usize = 1275;

/// The largest pre-skip: 80 ms at 48 kHz, more than libopus's delay.
pub const MAX_PRE_SKIP: u16 = 3840;

/// The lowest bit rate, and the highest of one stream, in bits a second: the
/// range libopus codes usefully (6 to 510 kbit/s).
pub const MIN_BITRATE: u32 = 6_000;
/// See [`MIN_BITRATE`].
pub const MAX_BITRATE: u32 = 510_000;

const MAGIC: [u8; 4] = *b"Opus";

/// The header of the encoder's output.
pub fn header(pre_skip: u16) -> [u8; 6] {
    let ([a, b, c, d], [low, high]) = (MAGIC, pre_skip.to_le_bytes());
    [a, b, c, d, low, high]
}

/// How the bit rate varies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Vbr {
    /// Every packet has the same size.
    Off,
    /// Unconstrained.
    #[default]
    On,
    /// Within a bit reservoir.
    Constrained,
}

/// What the encoder is tuned for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Application {
    /// Speech intelligibility.
    Voip,
    /// Faithfulness to the input.
    #[default]
    Audio,
    /// The least delay, without the speech modes.
    LowDelay,
}

/// The widest audio bandwidth coded (RFC 6716 section 2, Table 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bandwidth {
    /// 4 kHz.
    Narrow,
    /// 6 kHz.
    Medium,
    /// 8 kHz.
    Wide,
    /// 12 kHz.
    SuperWide,
    /// 20 kHz.
    Full,
}

/// What the encoder process is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// 1 to 8 channels.
    pub channels: u8,
    /// The input's rate, one of [`SAMPLE_RATES`].
    pub sample_rate: u32,
    /// Bits a second.
    pub bitrate: u32,
    /// How the bit rate varies.
    pub vbr: Vbr,
    /// What the encoder is tuned for.
    pub application: Application,
    /// Samples of a packet at 48 kHz, one of [`FRAME_SIZES`].
    pub frame_samples: u32,
    /// 0 (fastest) to 10 (best).
    pub complexity: u8,
    /// The widest bandwidth; `None` for the encoder's choice.
    pub bandwidth: Option<Bandwidth>,
    /// In-band forward error correction.
    pub fec: bool,
    /// The expected packet loss, 0 to 100 percent.
    pub packet_loss: u8,
    /// The samples have 16 significant bits, not 24.
    pub sixteen_bit: bool,
}

/// The streams, the coupled streams and each channel's place in them (RFC
/// 7845 section 5.1.1) that a channel count is coded with, for channel
/// mapping family 1; `None` for mono and stereo, which family 0 codes as one
/// stream.
pub fn surround(channels: u8) -> Option<(u8, u8, &'static [u8])> {
    Some(match channels {
        3 => (2, 1, &[0, 2, 1]),
        4 => (2, 2, &[0, 1, 2, 3]),
        5 => (3, 2, &[0, 4, 1, 2, 3]),
        6 => (4, 2, &[0, 4, 1, 2, 3, 5]),
        7 => (5, 2, &[0, 4, 1, 2, 3, 5, 6]),
        8 => (5, 3, &[0, 6, 1, 2, 3, 4, 5, 7]),
        _ => return None,
    })
}

impl Settings {
    /// The settings the encoder has by default for `channels` at
    /// `sample_rate`, with 64,000 bits a second for each uncoupled stream
    /// and 96,000 for each coupled one.
    pub fn new(channels: u8, sample_rate: u32) -> Self {
        let (streams, coupled) = match channels {
            2 => (1, 1),
            n => surround(n).map_or((1, 0), |(s, c, _)| (u32::from(s), u32::from(c))),
        };
        Self {
            channels,
            sample_rate,
            bitrate: 64_000 * streams + 32_000 * coupled,
            vbr: Vbr::default(),
            application: Application::default(),
            frame_samples: FRAME_SAMPLES,
            complexity: 10,
            bandwidth: None,
            fec: false,
            packet_loss: 0,
            sixteen_bit: false,
        }
    }

    /// The Opus streams in each packet.
    pub fn streams(&self) -> u8 {
        surround(self.channels).map_or(1, |(streams, _, _)| streams)
    }

    /// The largest packet these settings can make: each stream's frames of
    /// at most 20 ms at their largest, and what frames them.
    pub fn max_packet_bytes(&self) -> usize {
        let frames = self.frame_samples.div_ceil(FRAME_SAMPLES) as usize;
        let most = usize::from(self.streams()) * (frames * (MAX_FRAME + 2) + 4);
        most.min(usize::from(u16::MAX))
    }

    /// Samples of a packet at [`Settings::sample_rate`].
    pub fn input_samples(&self) -> usize {
        (u64::from(self.frame_samples) * u64::from(self.sample_rate) / 48_000) as usize
    }

    /// Why the encoder does not take these settings.
    pub fn check(&self) -> Result<(), String> {
        let refuse = |why: String| Err(why);
        if !(1..=8).contains(&self.channels) {
            return refuse(format!("{} channels: 1 to 8 are encoded", self.channels));
        }
        if !SAMPLE_RATES.contains(&self.sample_rate) {
            return refuse(format!("a sample rate of {} Hz", self.sample_rate));
        }
        if !FRAME_SIZES.contains(&self.frame_samples) {
            return refuse(format!("packets of {} samples", self.frame_samples));
        }
        let most = max_bitrate(self.channels);
        if !(MIN_BITRATE..=most).contains(&self.bitrate) {
            return refuse(format!(
                "bit rate {} outside {MIN_BITRATE} to {most}",
                self.bitrate
            ));
        }
        if self.complexity > 10 || self.packet_loss > 100 {
            return refuse("a complexity above 10 or a packet loss above 100".into());
        }
        Ok(())
    }

    fn numbers(&self) -> [u32; 11] {
        [
            u32::from(self.channels),
            self.sample_rate,
            self.bitrate,
            match self.vbr {
                Vbr::Off => 0,
                Vbr::On => 1,
                Vbr::Constrained => 2,
            },
            match self.application {
                Application::Voip => 0,
                Application::Audio => 1,
                Application::LowDelay => 2,
            },
            self.frame_samples,
            u32::from(self.complexity),
            match self.bandwidth {
                None => 0,
                Some(Bandwidth::Narrow) => 1,
                Some(Bandwidth::Medium) => 2,
                Some(Bandwidth::Wide) => 3,
                Some(Bandwidth::SuperWide) => 4,
                Some(Bandwidth::Full) => 5,
            },
            u32::from(self.fec),
            u32::from(self.packet_loss),
            u32::from(self.sixteen_bit),
        ]
    }

    /// The arguments that run the encoder process with these settings.
    pub fn args(&self) -> Vec<OsString> {
        std::iter::once(ENCODE_ARG.into())
            .chain(self.numbers().map(|n| n.to_string().into()))
            .collect()
    }

    #[cfg(feature = "libopus")]
    fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let numbers: Vec<u32> = args
            .into_iter()
            .map(|a| a.to_str().and_then(|a| a.parse().ok()))
            .collect::<Option<_>>()
            .ok_or("an argument that is not a number")?;
        let [
            channels,
            sample_rate,
            bitrate,
            vbr,
            application,
            frame_samples,
            complexity,
            bandwidth,
            fec,
            packet_loss,
            sixteen_bit,
        ] = *numbers
        else {
            return Err("another number of arguments".into());
        };
        let small = |n: u32| u8::try_from(n).map_err(|_| format!("an argument of {n}"));
        let settings = Self {
            channels: small(channels)?,
            sample_rate,
            bitrate,
            vbr: match vbr {
                0 => Vbr::Off,
                1 => Vbr::On,
                _ => Vbr::Constrained,
            },
            application: match application {
                0 => Application::Voip,
                1 => Application::Audio,
                _ => Application::LowDelay,
            },
            frame_samples,
            complexity: small(complexity)?,
            bandwidth: match bandwidth {
                0 => None,
                1 => Some(Bandwidth::Narrow),
                2 => Some(Bandwidth::Medium),
                3 => Some(Bandwidth::Wide),
                4 => Some(Bandwidth::SuperWide),
                _ => Some(Bandwidth::Full),
            },
            fec: fec != 0,
            packet_loss: small(packet_loss)?,
            sixteen_bit: sixteen_bit != 0,
        };
        settings.check()?;
        Ok(settings)
    }
}

/// The highest bit rate the encoder process takes for `channels`: 256,000 a
/// channel, and [`MAX_BITRATE`] for mono.
pub fn max_bitrate(channels: u8) -> u32 {
    (256_000 * u32::from(channels)).max(MAX_BITRATE)
}

/// The packets of `frame_samples` that cover `pre_skip` samples and then
/// `samples` samples per channel, all at 48 kHz.
pub fn packets_for(pre_skip: u16, samples: u64, frame_samples: u32) -> u64 {
    samples
        .saturating_add(u64::from(pre_skip))
        .div_ceil(u64::from(frame_samples.max(1)))
}

/// The samples at 48 kHz that `packet` decodes to, once its structure is
/// checked against RFC 6716 section 3.4 (requirements R1 to R7): a TOC
/// byte, frames of at most 1,275 bytes whose lengths fit the packet, and at
/// most 120 ms in all. Err says which requirement failed.
pub fn packet_samples(packet: &[u8]) -> Result<u32, &'static str> {
    structure(packet, false).map(|(samples, _)| samples)
}

/// [`packet_samples`] of a packet of several streams (RFC 7845 section 3):
/// every stream's but the last is self-delimiting (RFC 6716 Appendix B), and
/// all code the same duration.
pub fn multistream_samples(mut packet: &[u8], streams: u8) -> Result<u32, &'static str> {
    let mut duration = None;
    for stream in 1..=streams {
        let (samples, rest) = structure(packet, stream < streams)?;
        if duration.is_some_and(|d| d != samples) {
            return Err("streams of different durations");
        }
        duration = Some(samples);
        packet = rest;
    }
    duration.ok_or("no streams")
}

/// The samples of the packet at the start of `packet`, and what follows it:
/// nothing, unless it is `delimited`, with the length of its last frame (or
/// of each of its equal frames) in it.
fn structure(packet: &[u8], delimited: bool) -> Result<(u32, &[u8]), &'static str> {
    let Some((&toc, rest)) = packet.split_first() else {
        return Err("an empty packet (R1)");
    };
    // Table 2: the frame duration of each configuration, in samples.
    let config = toc >> 3;
    let frame: u32 = match config {
        0..=11 => match config % 4 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        },
        12..=15 => 480 << (config % 2),
        _ => 120 << (config % 4),
    };
    let too_long = |n: usize| {
        if n > MAX_FRAME {
            Err("a frame of more than 1275 bytes (R2)")
        } else {
            Ok(n)
        }
    };
    let own = |bytes| -> Result<(Option<usize>, &[u8]), &'static str> {
        if delimited {
            let (n, after) = length(bytes)?;
            Ok((Some(too_long(n)?), after))
        } else {
            Ok((None, bytes))
        }
    };
    let past = "the frames run past the packet (R4, R6, R7)";
    let (frames, data, after) = match toc & 3 {
        0 => {
            let (last, after) = own(rest)?;
            (1, too_long(last.unwrap_or(after.len()))?, after)
        }
        1 => {
            let (each, after) = own(rest)?;
            let data = each.map_or(after.len(), |n| 2 * n);
            if data % 2 != 0 {
                return Err("two equal frames of an odd length (R3)");
            }
            too_long(data / 2)?;
            (2, data, after)
        }
        2 => {
            let (first, after) = length(rest)?;
            too_long(first)?;
            let (last, after) = own(after)?;
            let last = match last {
                Some(n) => n,
                None => too_long(after.len().checked_sub(first).ok_or(past)?)?,
            };
            (2, first + last, after)
        }
        _ => {
            let Some((&count, mut after)) = rest.split_first() else {
                return Err("no frame count byte (R6, R7)");
            };
            let (vbr, padded, m) = (count & 0x80 != 0, count & 0x40 != 0, count & 0x3F);
            if m == 0 || u32::from(m) * frame > 5760 {
                return Err("no frame, or more than 120 ms (R5)");
            }
            let mut padding = 0usize;
            if padded {
                loop {
                    let Some((&p, next)) = after.split_first() else {
                        return Err("the padding length is cut short (R6, R7)");
                    };
                    after = next;
                    padding += if p == 255 { 254 } else { usize::from(p) };
                    if p != 255 {
                        break;
                    }
                }
            }
            let equal = usize::from(m);
            let mut sum = 0usize;
            if vbr {
                for _ in 1..m {
                    let (n, next) = length(after)?;
                    sum += too_long(n)?;
                    after = next;
                }
            }
            let (last, after) = own(after)?;
            let data = match (last, vbr) {
                (Some(n), true) => sum + n,
                (Some(n), false) => equal * n,
                (None, _) => {
                    let data = after.len().checked_sub(padding).ok_or(past)?;
                    if vbr {
                        too_long(data.checked_sub(sum).ok_or(past)?)?;
                    } else if data % equal != 0 {
                        return Err("constant-size frames that do not divide the packet (R6)");
                    } else {
                        too_long(data / equal)?;
                    }
                    data
                }
            };
            (u32::from(m), data + padding, after)
        }
    };
    let rest = after.get(data..).ok_or(past)?;
    Ok((frames * frame, rest))
}

/// A frame length's one or two bytes (RFC 6716 section 3.2.1), and what
/// follows them.
fn length(bytes: &[u8]) -> Result<(usize, &[u8]), &'static str> {
    match *bytes {
        [] => Err("a frame length is missing (R4, R7)"),
        [b, ref after @ ..] if b < 252 => Ok((usize::from(b), after)),
        [b, b2, ref after @ ..] => Ok((usize::from(b2) * 4 + usize::from(b), after)),
        [_] => Err("a two-byte frame length is cut short (R4, R7)"),
    }
}

/// Why the encoder process's output was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The header is not `Opus` and a pre-skip of at most
    /// [`MAX_PRE_SKIP`].
    Header,
    /// A record's length is 0 or above [`Settings::max_packet_bytes`].
    Length(usize),
    /// A packet's structure (RFC 6716 section 3.4), with the requirement.
    Packet(&'static str),
    /// A packet codes the first duration, not the second one,
    /// [`Settings::frame_samples`].
    Duration(u32, u32),
    /// The stream ends inside the header or a record.
    Truncated,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Header => write!(f, "the Opus encoder's header is invalid"),
            Self::Length(n) => write!(f, "the Opus encoder wrote a packet of {n} bytes"),
            Self::Packet(why) => write!(f, "the Opus encoder wrote an invalid packet: {why}"),
            Self::Duration(n, asked) => write!(
                f,
                "the Opus encoder wrote a packet of {n} samples, not {asked}"
            ),
            Self::Truncated => write!(f, "the Opus encoder's output ends inside a packet"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Reads the encoder process's output as it arrives, in pieces of any
/// size: checks it and hands each packet on, once whole and checked.
#[derive(Debug)]
pub struct PacketReader {
    streams: u8,
    frame_samples: u32,
    max_bytes: usize,
    /// Bytes of the header or of the record being read.
    pending: Vec<u8>,
    pre_skip: Option<u16>,
    packets: u64,
}

impl PacketReader {
    /// A reader at the start of the output of an encoder with `settings`.
    pub fn new(settings: &Settings) -> Self {
        Self {
            streams: settings.streams(),
            frame_samples: settings.frame_samples,
            max_bytes: settings.max_packet_bytes(),
            pending: Vec::new(),
            pre_skip: None,
            packets: 0,
        }
    }

    /// The pre-skip, once the header is read.
    pub fn pre_skip(&self) -> Option<u16> {
        self.pre_skip
    }

    /// Packets handed on so far.
    pub fn packets(&self) -> u64 {
        self.packets
    }

    /// Reads `bytes`, the next piece of the output, handing every packet
    /// completed in it to `packet`. An error of `packet` stops the reading
    /// and is returned as it is.
    pub fn push<E: From<ReadError>>(
        &mut self,
        mut bytes: &[u8],
        packet: &mut dyn FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        while !bytes.is_empty() {
            let want = match (self.pre_skip, &*self.pending) {
                (None, _) => 6,
                (Some(_), [a, b, ..]) => 2 + usize::from(u16::from_le_bytes([*a, *b])),
                (Some(_), _) => 2,
            };
            let take = want.saturating_sub(self.pending.len()).min(bytes.len());
            let (head, tail) = bytes.split_at(take);
            self.pending.extend_from_slice(head);
            bytes = tail;
            if self.pending.len() < want {
                continue;
            }
            match self.pre_skip {
                None => {
                    let pre_skip = match *self.pending {
                        [m0, m1, m2, m3, p0, p1] if [m0, m1, m2, m3] == MAGIC => {
                            u16::from_le_bytes([p0, p1])
                        }
                        _ => return Err(ReadError::Header.into()),
                    };
                    if pre_skip > MAX_PRE_SKIP {
                        return Err(ReadError::Header.into());
                    }
                    self.pre_skip = Some(pre_skip);
                }
                Some(_) if want > 2 => {
                    let data = self.pending.get(2..).unwrap_or_default();
                    let samples =
                        multistream_samples(data, self.streams).map_err(ReadError::Packet)?;
                    if samples != self.frame_samples {
                        return Err(ReadError::Duration(samples, self.frame_samples).into());
                    }
                    packet(data)?;
                    self.packets += 1;
                }
                // The length is read; the record's bytes come next.
                Some(_) => {
                    let len = match *self.pending {
                        [a, b] => usize::from(u16::from_le_bytes([a, b])),
                        _ => 0,
                    };
                    if len == 0 || len > self.max_bytes {
                        return Err(ReadError::Length(len).into());
                    }
                    continue;
                }
            }
            self.pending.clear();
        }
        Ok(())
    }

    /// Ends the reading at the end of the output: Err when it ended inside
    /// the header or a record. Returns the pre-skip.
    pub fn finish(self) -> Result<u16, ReadError> {
        match self.pre_skip {
            Some(pre_skip) if self.pending.is_empty() => Ok(pre_skip),
            _ => Err(ReadError::Truncated),
        }
    }
}

/// Runs this process as the Opus encoder: `args` are those after
/// [`ENCODE_ARG`] ([`Settings::args`]). Reads the samples from standard
/// input and writes the stream the module describes to standard output.
/// Exits 0 once every packet is written, else 1 after a line on standard
/// error.
#[cfg(feature = "libopus")]
pub fn encode_main(args: impl IntoIterator<Item = OsString>) -> std::process::ExitCode {
    use std::io::Write;
    let stdin = std::io::stdin().lock();
    let stdout = std::io::BufWriter::new(std::io::stdout().lock());
    match encode(args, stdin, stdout) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "coreav opus encoder: {message}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// [`encode_main`] on `input` and `output`.
#[cfg(feature = "libopus")]
pub fn encode(
    args: impl IntoIterator<Item = OsString>,
    mut input: impl std::io::Read,
    mut output: impl std::io::Write,
) -> Result<(), String> {
    use coreav_backend_libopus as libopus;
    let settings = Settings::from_args(args)?;
    let config = libopus::Config {
        channels: settings.channels,
        sample_rate: settings.sample_rate,
        bitrate: settings.bitrate,
        vbr: settings.vbr != Vbr::Off,
        constrained: settings.vbr == Vbr::Constrained,
        application: match settings.application {
            Application::Voip => libopus::Application::Voip,
            Application::Audio => libopus::Application::Audio,
            Application::LowDelay => libopus::Application::LowDelay,
        },
        complexity: settings.complexity,
        bandwidth: settings.bandwidth.map(|bandwidth| match bandwidth {
            Bandwidth::Narrow => libopus::Bandwidth::Narrow,
            Bandwidth::Medium => libopus::Bandwidth::Medium,
            Bandwidth::Wide => libopus::Bandwidth::Wide,
            Bandwidth::SuperWide => libopus::Bandwidth::Superwide,
            Bandwidth::Full => libopus::Bandwidth::Full,
        }),
        fec: settings.fec,
        packet_loss: settings.packet_loss,
        depth: if settings.sixteen_bit { 16 } else { 24 },
    };
    let channels = settings.channels;
    // Samples at 48 kHz for each input sample.
    let scale = 48_000 / settings.sample_rate;
    let mut encoder = libopus::OpusEncoder::new(&config, surround(channels))?;
    let pre_skip = u16::try_from(u64::from(encoder.lookahead()?) * u64::from(scale))
        .ok()
        .filter(|p| *p <= MAX_PRE_SKIP)
        .ok_or("libopus reports a delay above 80 ms")?;
    let io = |e: std::io::Error| e.to_string();
    output.write_all(&header(pre_skip)).map_err(io)?;
    let floats = settings.input_samples() * usize::from(channels);
    let frame_bytes = floats * 4;
    let mut bytes = vec![0u8; frame_bytes];
    let mut frame = vec![0f32; floats];
    let mut packet = vec![0u8; settings.max_packet_bytes()];
    let (mut samples, mut packets) = (0u64, 0u64);
    let mut emit = |frame: &[f32], packets: &mut u64| -> Result<(), String> {
        let len = encoder.encode(frame, &mut packet)?;
        let data = packet.get(..len).ok_or("libopus wrote past its buffer")?;
        let len = u16::try_from(len).map_err(|_| "a packet above 64 KiB")?;
        output.write_all(&len.to_le_bytes()).map_err(io)?;
        output.write_all(data).map_err(io)?;
        *packets += 1;
        Ok(())
    };
    loop {
        // A whole frame, or what is left at the end of the input.
        let mut filled = 0;
        while filled < frame_bytes {
            let rest = bytes.get_mut(filled..).unwrap_or_default();
            match input.read(rest) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if filled % (4 * usize::from(channels)) != 0 {
            return Err("the input ends inside a sample frame".into());
        }
        if filled == 0 {
            break;
        }
        for (value, chunk) in frame.iter_mut().zip(bytes.chunks_exact(4)) {
            *value = match *chunk {
                [a, b, c, d] => f32::from_le_bytes([a, b, c, d]),
                _ => 0.0,
            };
        }
        // The last, partial frame is padded with silence.
        let valid = filled / 4;
        frame.iter_mut().skip(valid).for_each(|v| *v = 0.0);
        samples += (valid / usize::from(channels)) as u64;
        emit(&frame, &mut packets)?;
        if filled < frame_bytes {
            break;
        }
    }
    frame.iter_mut().for_each(|v| *v = 0.0);
    while packets < packets_for(pre_skip, samples * u64::from(scale), settings.frame_samples) {
        emit(&frame, &mut packets)?;
    }
    output.flush().map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(bytes: &[u8], step: usize) -> Result<(u16, Vec<Vec<u8>>), ReadError> {
        let mut reader = PacketReader::new(&Settings::new(2, 48_000));
        let mut packets = Vec::new();
        for piece in bytes.chunks(step.max(1)) {
            reader.push::<ReadError>(piece, &mut |p| {
                packets.push(p.to_vec());
                Ok(())
            })?;
        }
        Ok((reader.finish()?, packets))
    }

    fn stream(pre_skip: u16, packets: &[&[u8]]) -> Vec<u8> {
        let mut out = b"Opus".to_vec();
        out.extend_from_slice(&pre_skip.to_le_bytes());
        for p in packets {
            out.extend_from_slice(&u16::try_from(p.len()).unwrap().to_le_bytes());
            out.extend_from_slice(p);
        }
        out
    }

    #[test]
    fn packet_durations_follow_the_toc() {
        // CELT FB 20 ms, code 0.
        assert_eq!(packet_samples(&[31 << 3, 1, 2, 3]), Ok(960));
        // SILK NB 60 ms.
        assert_eq!(packet_samples(&[3 << 3]), Ok(2880));
        // Two equal 10 ms hybrid frames.
        assert_eq!(packet_samples(&[(12 << 3) | 1, 7, 7]), Ok(960));
        assert!(packet_samples(&[(12 << 3) | 1, 7]).is_err());
        // Two frames, the first of 1 byte.
        assert_eq!(packet_samples(&[(30 << 3) | 2, 1, 9, 9, 9]), Ok(960));
        assert!(packet_samples(&[(30 << 3) | 2, 5, 9]).is_err());
        assert!(packet_samples(&[(30 << 3) | 2, 252]).is_err());
        // Code 3: four CBR 5 ms frames of 2 bytes, 3 bytes of padding.
        assert_eq!(
            packet_samples(&[(29 << 3) | 3, 0x40 | 4, 3, 1, 1, 2, 2, 3, 3, 4, 4, 0, 0, 0]),
            Ok(960)
        );
        // More than 120 ms.
        assert!(packet_samples(&[(3 << 3) | 3, 3]).is_err());
        assert!(packet_samples(&[(3 << 3) | 3, 0]).is_err());
        // VBR: two 10 ms frames, lengths 1 and the rest.
        assert_eq!(
            packet_samples(&[(30 << 3) | 3, 0x80 | 2, 1, 5, 6, 6]),
            Ok(960)
        );
        assert!(packet_samples(&[(30 << 3) | 3, 0x80 | 2, 9, 5]).is_err());
        assert!(packet_samples(&[]).is_err());
        let long = vec![0u8; 1277];
        assert!(packet_samples(&long).is_err());
        assert_eq!(packet_samples(&long[..1276]), Ok(480));
    }

    #[test]
    fn reader_checks_and_splits_the_stream() {
        let a: &[u8] = &[31 << 3, 1, 2];
        let b: &[u8] = &[31 << 3];
        let bytes = stream(312, &[a, b]);
        for step in [1, 2, 3, 5, 1000] {
            let (pre_skip, packets) = read_all(&bytes, step).unwrap();
            assert_eq!(pre_skip, 312);
            assert_eq!(packets, vec![a.to_vec(), b.to_vec()]);
        }
        assert_eq!(
            read_all(&bytes[..bytes.len() - 1], 4),
            Err(ReadError::Truncated)
        );
        assert_eq!(read_all(b"Opu", 4), Err(ReadError::Truncated));
        assert_eq!(read_all(b"Opis\0\0", 4), Err(ReadError::Header));
        assert_eq!(read_all(&stream(3841, &[]), 4), Err(ReadError::Header));
        let mut zero = stream(0, &[]);
        zero.extend_from_slice(&[0, 0]);
        assert_eq!(read_all(&zero, 4), Err(ReadError::Length(0)));
        assert_eq!(
            read_all(&stream(0, &[&[3 << 3]]), 4),
            Err(ReadError::Duration(2880, 960))
        );
    }

    #[test]
    fn packets_cover_the_pre_skip_and_every_sample() {
        assert_eq!(packets_for(312, 96_000, 960), 101);
        assert_eq!(packets_for(312, 960 - 312, 960), 1);
        assert_eq!(packets_for(312, 960 - 311, 960), 2);
        assert_eq!(packets_for(0, 0, 960), 0);
    }

    #[test]
    fn streams_of_a_packet_are_delimited() {
        // Appendix B: a length after the TOC, then the last stream's packet.
        let toc = 31 << 3;
        assert_eq!(multistream_samples(&[toc, 2, 7, 7, toc, 1], 2), Ok(960));
        assert_eq!(multistream_samples(&[toc, 1, 2], 1), Ok(960));
        assert!(multistream_samples(&[toc, 9, 7, 7, toc, 1], 2).is_err());
        assert!(multistream_samples(&[toc, 2, 7, 7], 2).is_err());
        // The second stream codes 10 ms.
        assert!(multistream_samples(&[toc, 1, 7, 30 << 3, 1], 2).is_err());
        // Two equal 10 ms frames, one length for both.
        let two = (30 << 3) | 1;
        assert_eq!(
            multistream_samples(&[two, 2, 7, 7, 8, 8, toc, 1], 2),
            Ok(960)
        );
        // Code 3, two frames of a variable size with padding after them.
        let many = (30 << 3) | 3;
        assert_eq!(
            multistream_samples(&[many, 0xC2, 1, 1, 2, 7, 8, 8, 0, toc], 2),
            Ok(960)
        );
    }

    #[cfg(feature = "libopus")]
    #[test]
    fn every_setting_makes_what_the_reader_takes() {
        let mut all = Vec::new();
        for channels in 1..=8 {
            for sample_rate in SAMPLE_RATES {
                for frame_samples in FRAME_SIZES {
                    all.push(Settings {
                        frame_samples,
                        ..Settings::new(channels, sample_rate)
                    });
                }
            }
        }
        let base = Settings::new(2, 48_000);
        for vbr in [Vbr::Off, Vbr::Constrained] {
            for bitrate in [6_000, 512_000] {
                all.push(Settings {
                    vbr,
                    bitrate,
                    frame_samples: 5760,
                    ..base
                });
            }
        }
        for application in [Application::Voip, Application::LowDelay] {
            all.push(Settings {
                application,
                fec: true,
                packet_loss: 10,
                complexity: 0,
                ..base
            });
        }
        for bandwidth in [Bandwidth::Narrow, Bandwidth::Full] {
            all.push(Settings {
                bandwidth: Some(bandwidth),
                sixteen_bit: true,
                ..base
            });
        }
        let mut full = Settings {
            frame_samples: 5760,
            vbr: Vbr::Off,
            ..Settings::new(8, 48_000)
        };
        full.bitrate = max_bitrate(8);
        all.push(full);
        for settings in all {
            let samples = settings.sample_rate as usize / 5 + 7;
            let input: Vec<u8> = (0..samples * usize::from(settings.channels))
                .flat_map(|n| ((n as f32 * 0.37).sin() * 0.4).to_le_bytes())
                .collect();
            let mut output = Vec::new();
            encode(settings.args().into_iter().skip(1), &input[..], &mut output)
                .unwrap_or_else(|e| panic!("{settings:?}: {e}"));
            let mut reader = PacketReader::new(&settings);
            reader
                .push::<ReadError>(&output, &mut |_| Ok(()))
                .unwrap_or_else(|e| panic!("{settings:?}: {e}"));
            let packets = reader.packets();
            let pre_skip = reader.finish().unwrap();
            let samples = samples as u64 * 48_000 / u64::from(settings.sample_rate);
            assert_eq!(
                packets,
                packets_for(pre_skip, samples, settings.frame_samples),
                "{settings:?}"
            );
        }
    }

    #[cfg(feature = "libopus")]
    #[test]
    fn the_encoder_writes_what_the_reader_takes() {
        let samples = 48_000 + 123;
        let mut input = Vec::new();
        for n in 0..samples {
            let v = (n as f32 * 0.05).sin() * 0.25;
            input.extend_from_slice(&v.to_le_bytes());
            input.extend_from_slice(&(-v).to_le_bytes());
        }
        let mut output = Vec::new();
        encode(
            Settings::new(2, 48_000).args().into_iter().skip(1),
            &input[..],
            &mut output,
        )
        .unwrap();
        let (pre_skip, packets) = read_all(&output, 777).unwrap();
        assert!(pre_skip > 0);
        assert_eq!(
            packets.len() as u64,
            packets_for(pre_skip, samples as u64, 960)
        );
        assert!(
            encode(
                Settings::new(9, 48_000).args().into_iter().skip(1),
                &input[..],
                Vec::new()
            )
            .is_err()
        );
        assert!(
            encode(
                Settings::new(2, 48_000).args().into_iter().skip(1),
                &input[..5],
                Vec::new()
            )
            .is_err()
        );
    }
}
