//! The [`OpusEncoder`] over libopus.

use opusic_c::{
    Application, Bandwidth, Bitrate, Channels, Encoder, InbandFec, SampleRate, multistream,
};

/// What libopus is asked for; its own limits apply to each value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// 1 to 8 channels, in the order of RFC 7845 section 5.1.1.2.
    pub channels: u8,
    /// The input's rate: 8, 12, 16, 24 or 48 kHz.
    pub sample_rate: u32,
    /// Bits a second, of all channels together.
    pub bitrate: u32,
    /// Variable bit rate.
    pub vbr: bool,
    /// Variable bit rate within a bit reservoir.
    pub constrained: bool,
    /// The coding mode.
    pub application: Application,
    /// 0 to 10.
    pub complexity: u8,
    /// The widest audio bandwidth coded; `None` for libopus's choice.
    pub bandwidth: Option<Bandwidth>,
    /// In-band forward error correction.
    pub fec: bool,
    /// The expected packet loss, in percent.
    pub packet_loss: u8,
    /// The significant bits of the samples, 8 to 24.
    pub depth: u8,
}

enum Inner {
    One(Encoder),
    Many(multistream::Encoder),
}

/// One libopus encoder: a single stream for mono and stereo (RFC 7845
/// channel mapping family 0), several for 3 to 8 channels (family 1).
pub struct OpusEncoder {
    inner: Inner,
    channels: usize,
}

/// Applies one libopus call to whichever encoder there is.
macro_rules! each {
    ($inner:expr, $encoder:ident => $call:expr) => {
        match $inner {
            Inner::One($encoder) => $call,
            Inner::Many($encoder) => $call,
        }
        .map_err(|e| e.message().to_owned())
    };
}

fn many<const CH: usize>(
    streams: u8,
    coupled: u8,
    mapping: &[u8],
    rate: SampleRate,
    application: Application,
) -> Result<Inner, String> {
    let mapping: [u8; CH] = mapping
        .try_into()
        .map_err(|_| "a mapping of another channel count")?;
    let config = multistream::Config::try_new(streams, coupled, mapping)
        .ok_or("libopus does not take the channel mapping")?;
    multistream::Encoder::new(config, rate, application)
        .map(Inner::Many)
        .map_err(|e| e.message().to_owned())
}

impl OpusEncoder {
    /// An encoder of `config`. `mapping` is the streams, the coupled
    /// streams and each channel's place in them, for more than two
    /// channels. Err is libopus's message.
    pub fn new(config: &Config, mapping: Option<(u8, u8, &[u8])>) -> Result<Self, String> {
        let rate = match config.sample_rate {
            8_000 => SampleRate::Hz8000,
            12_000 => SampleRate::Hz12000,
            16_000 => SampleRate::Hz16000,
            24_000 => SampleRate::Hz24000,
            48_000 => SampleRate::Hz48000,
            other => return Err(format!("a sample rate of {other} Hz")),
        };
        let application = config.application;
        let one = |channels| {
            Encoder::new(channels, rate, application)
                .map(Inner::One)
                .map_err(|e| e.message().to_owned())
        };
        let mut inner = match (config.channels, mapping) {
            (1, None) => one(Channels::Mono)?,
            (2, None) => one(Channels::Stereo)?,
            (3, Some((s, c, m))) => many::<3>(s, c, m, rate, application)?,
            (4, Some((s, c, m))) => many::<4>(s, c, m, rate, application)?,
            (5, Some((s, c, m))) => many::<5>(s, c, m, rate, application)?,
            (6, Some((s, c, m))) => many::<6>(s, c, m, rate, application)?,
            (7, Some((s, c, m))) => many::<7>(s, c, m, rate, application)?,
            (8, Some((s, c, m))) => many::<8>(s, c, m, rate, application)?,
            (n, _) => return Err(format!("{n} channels with this mapping")),
        };
        let bitrate = Bitrate::Value(config.bitrate);
        each!(&mut inner, e => e.set_bitrate(bitrate))?;
        each!(&mut inner, e => e.set_complexity(config.complexity))?;
        each!(&mut inner, e => e.set_vbr(config.vbr))?;
        each!(&mut inner, e => e.set_vbr_constraint(config.constrained))?;
        each!(&mut inner, e => e.set_packet_loss(config.packet_loss))?;
        each!(&mut inner, e => e.set_lsb_depth(config.depth))?;
        let fec = if config.fec {
            InbandFec::Mode1
        } else {
            InbandFec::Off
        };
        each!(&mut inner, e => e.set_inband_fec(fec))?;
        if let Some(bandwidth) = config.bandwidth {
            each!(&mut inner, e => e.set_max_bandwidth(bandwidth))?;
        }
        Ok(Self {
            inner,
            channels: usize::from(config.channels),
        })
    }

    /// The samples of delay at the input's rate at the start of the decoded
    /// stream, which a player skips (the Opus pre-skip).
    pub fn lookahead(&mut self) -> Result<u32, String> {
        each!(&mut self.inner, e => e.get_look_ahead())
    }

    /// Encodes one frame, interleaved samples of every channel for one of
    /// Opus's frame durations, into `out`; returns the packet's length.
    pub fn encode(&mut self, frame: &[f32], out: &mut [u8]) -> Result<usize, String> {
        if frame.is_empty() || !frame.len().is_multiple_of(self.channels) {
            return Err(format!(
                "a frame of {} samples for {} channels",
                frame.len(),
                self.channels
            ));
        }
        each!(&mut self.inner, e => e.encode_float_to_slice(frame, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(channels: u8, sample_rate: u32) -> Config {
        Config {
            channels,
            sample_rate,
            bitrate: 64_000 * u32::from(channels),
            vbr: true,
            constrained: false,
            application: Application::Audio,
            complexity: 10,
            bandwidth: None,
            fec: false,
            packet_loss: 0,
            depth: 24,
        }
    }

    fn sine(config: &Config, samples: usize) -> Vec<f32> {
        let channels = usize::from(config.channels);
        (0..samples * channels)
            .map(|i| {
                let t = (i / channels) as f32 / config.sample_rate as f32;
                0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
            })
            .collect()
    }

    #[test]
    fn every_rate_and_duration_makes_packets() {
        for rate in [8_000, 12_000, 16_000, 24_000, 48_000] {
            for channels in [1, 2] {
                // Tenths of a millisecond.
                for duration in [25, 50, 100, 200, 400, 600, 800, 1_000, 1_200] {
                    let config = config(channels, rate);
                    let samples = rate as usize * duration / 10_000;
                    let mut encoder = OpusEncoder::new(&config, None).unwrap();
                    assert!(encoder.lookahead().unwrap() <= rate / 12);
                    let mut out = [0; 8_000];
                    let len = encoder.encode(&sine(&config, samples), &mut out).unwrap();
                    assert!(len > 1, "{rate} {channels} {duration}");
                    assert_eq!(out[0] & 0x04 != 0, channels == 2);
                }
            }
        }
    }

    #[test]
    fn surround_needs_its_mapping() {
        let config = config(6, 48_000);
        assert!(OpusEncoder::new(&config, None).is_err());
        let mapping = [0, 4, 1, 2, 3, 5];
        let mut encoder = OpusEncoder::new(&config, Some((4, 2, &mapping))).unwrap();
        let mut out = [0; 8_000];
        assert!(encoder.encode(&sine(&config, 960), &mut out).unwrap() > 4);
        assert!(encoder.encode(&[0.0; 961], &mut out).is_err());
    }

    #[test]
    fn a_constant_bit_rate_is_exact() {
        let config = Config {
            vbr: false,
            bitrate: 96_000,
            ..config(2, 48_000)
        };
        let mut encoder = OpusEncoder::new(&config, None).unwrap();
        let mut out = [0; 4_000];
        assert_eq!(encoder.encode(&sine(&config, 960), &mut out), Ok(240));
    }
}
