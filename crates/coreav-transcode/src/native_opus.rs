//! CoreAV's own Opus encoder (`docs/design/opus-encoder.md`, "Selection") in
//! place of the libopus process: it takes the same samples and writes the same
//! records, so that the same checks read both.

use coreav_decode::{Error, ErrorKind};
use coreav_opus::Encoder;
use coreav_worker::opus::{Application, FRAME_SAMPLES, MIN_BITRATE, Settings, Vbr, packets_for};

use crate::audio::SAMPLE_RATE;
use crate::encoder::{Sink, timeout};
use crate::progress::TimeLimit;

/// The least bit rate the encoder takes.
const LEAST_BITRATE: u32 = 64_000;
const _: () = assert!(LEAST_BITRATE >= MIN_BITRATE);

/// The size of every packet of `settings`, or `None` where they are left to
/// libopus.
fn packet_bytes(settings: &Settings) -> Option<usize> {
    let Settings {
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
        // A hint of the input's depth, which changes no format.
        sixteen_bit: _,
    } = *settings;
    // 20 ms at the bit rate, to the nearest byte.
    let bytes = ((bitrate.saturating_add(200)) / 400) as usize;
    (matches!(channels, 1 | 2)
        && sample_rate == SAMPLE_RATE
        && bitrate >= LEAST_BITRATE
        && vbr == Vbr::Off
        && application == Application::Audio
        && frame_samples == FRAME_SAMPLES
        && complexity == 10
        && bandwidth.is_none()
        && !fec
        && packet_loss == 0
        && bytes <= Encoder::MAX_PACKET_BYTES)
        .then_some(bytes)
}

/// An encode in this process, whose records go to `sink`.
pub(crate) struct NativeOpus<S> {
    encoder: Encoder,
    channels: usize,
    /// The samples of the next packet so far, interleaved.
    frame: Vec<f32>,
    samples: u64,
    packets: u64,
    packet: Vec<u8>,
    /// No packet is encoded after it, and the encode does not succeed.
    limit: TimeLimit,
    sink: S,
}

impl<S: Sink> NativeOpus<S> {
    /// An encoder of `settings`, or `sink` back where they are left to
    /// libopus.
    pub(crate) fn new(
        settings: &Settings,
        limit: impl Into<TimeLimit>,
        sink: S,
    ) -> Result<Self, S> {
        let limit = limit.into();
        let Some(encoder) =
            packet_bytes(settings).and_then(|bytes| Encoder::new(settings.channels, bytes).ok())
        else {
            return Err(sink);
        };
        let channels = usize::from(settings.channels);
        Ok(Self {
            encoder,
            channels,
            frame: Vec::with_capacity(Encoder::FRAME_SAMPLES * channels),
            samples: 0,
            packets: 0,
            packet: Vec::with_capacity(Encoder::MAX_PACKET_BYTES),
            limit,
            sink,
        })
    }

    /// Encodes `samples`, whole frames of 32-bit little-endian floats.
    pub(crate) fn enqueue(&mut self, samples: &[u8]) -> Result<(), Error> {
        let whole = Encoder::FRAME_SAMPLES * self.channels;
        for sample in samples.chunks_exact(4) {
            self.frame.push(match *sample {
                [a, b, c, d] => f32::from_le_bytes([a, b, c, d]),
                _ => 0.0,
            });
            if self.frame.len() == whole {
                self.samples += Encoder::FRAME_SAMPLES as u64;
                self.emit()?;
            }
        }
        Ok(())
    }

    /// Pads the last packet with silence, and adds silent packets until they
    /// cover the pre-skip and every sample.
    pub(crate) fn finish(mut self) -> Result<S, Error> {
        self.samples += (self.frame.len() / self.channels) as u64;
        while self.packets < packets_for(Encoder::PRE_SKIP, self.samples, FRAME_SAMPLES) {
            self.frame
                .resize(Encoder::FRAME_SAMPLES * self.channels, 0.0);
            self.emit()?;
        }
        self.in_time()?;
        Ok(self.sink)
    }

    fn in_time(&self) -> Result<(), Error> {
        if !self.limit.step() {
            return Err(timeout());
        }
        Ok(())
    }

    /// Writes the frame's packet as a record, after the header if it is the
    /// first.
    fn emit(&mut self) -> Result<(), Error> {
        self.in_time()?;
        if self.packets == 0 {
            self.sink
                .write(&coreav_worker::opus::header(Encoder::PRE_SKIP))?;
        }
        self.packet.clear();
        self.encoder
            .encode(&self.frame, &mut self.packet)
            .map_err(|e| Error::new(ErrorKind::Backend, format!("the Opus encoder: {e}")))?;
        self.frame.clear();
        self.packets += 1;
        let length = u16::try_from(self.packet.len()).unwrap_or(u16::MAX);
        self.sink.write(&length.to_le_bytes())?;
        self.sink.write(&self.packet)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::time::{Duration, Instant};

    use super::*;
    use coreav_worker::opus::{Bandwidth, PacketReader, ReadError};

    fn settings(channels: u8, bitrate: u32) -> Settings {
        Settings {
            bitrate,
            vbr: Vbr::Off,
            ..Settings::new(channels, SAMPLE_RATE)
        }
    }

    #[test]
    fn packets_have_the_bit_rate_s_size() {
        for (channels, bitrate, want) in [
            (1, 63_999, None),
            (1, 64_000, Some(160)),
            (1, 64_199, Some(160)),
            (1, 64_200, Some(161)),
            (2, 96_000, Some(240)),
            (2, 99_999, Some(250)),
            (1, 510_000, Some(1275)),
            (2, 510_599, Some(1276)),
            (2, 510_600, None),
            (2, 512_000, None),
        ] {
            assert_eq!(
                packet_bytes(&settings(channels, bitrate)),
                want,
                "{channels} channels at {bitrate}"
            );
        }
    }

    #[test]
    fn other_settings_are_left_to_libopus() {
        let taken = settings(2, 96_000);
        assert!(packet_bytes(&taken).is_some());
        let sixteen_bit = Settings {
            sixteen_bit: true,
            ..taken
        };
        assert!(packet_bytes(&sixteen_bit).is_some());
        let left = [
            Settings {
                channels: 3,
                ..taken
            },
            Settings {
                sample_rate: 24_000,
                ..taken
            },
            Settings {
                vbr: Vbr::On,
                ..taken
            },
            Settings {
                vbr: Vbr::Constrained,
                ..taken
            },
            Settings {
                application: Application::Voip,
                ..taken
            },
            Settings {
                application: Application::LowDelay,
                ..taken
            },
            Settings {
                frame_samples: 480,
                ..taken
            },
            Settings {
                complexity: 9,
                ..taken
            },
            Settings {
                bandwidth: Some(Bandwidth::Full),
                ..taken
            },
            Settings { fec: true, ..taken },
            Settings {
                packet_loss: 1,
                ..taken
            },
        ];
        for settings in left {
            assert_eq!(packet_bytes(&settings), None, "{settings:?}");
        }
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    struct Bytes(Vec<u8>);

    impl Sink for Bytes {
        fn write(&mut self, bytes: &[u8]) -> Result<bool, Error> {
            self.0.extend_from_slice(bytes);
            Ok(true)
        }
    }

    #[test]
    fn an_encode_past_its_deadline_fails() {
        let encode = |deadline| {
            NativeOpus::new(&settings(1, 64_000), deadline, Bytes(Vec::new()))
                .ok()
                .unwrap()
        };
        let frame = [0; 4 * Encoder::FRAME_SAMPLES];
        let error = encode(Instant::now()).enqueue(&frame).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Timeout);
        let mut late = encode(later());
        late.enqueue(&frame).unwrap();
        late.limit = Instant::now().into();
        let error = late.finish().err().unwrap();
        assert_eq!(error.kind, ErrorKind::Timeout);
    }

    /// A packet that starts in time and ends late is no success either.
    #[test]
    fn a_last_packet_that_ends_late_fails() {
        struct Slow(Duration);
        impl Sink for Slow {
            fn write(&mut self, _: &[u8]) -> Result<bool, Error> {
                std::thread::sleep(self.0);
                Ok(true)
            }
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        let sink = Slow(Duration::from_millis(150));
        let mut encode = NativeOpus::new(&settings(1, 64_000), deadline, sink)
            .ok()
            .unwrap();
        encode.enqueue(&[0; 4]).unwrap();
        let error = encode.finish().err().unwrap();
        assert_eq!(error.kind, ErrorKind::Timeout);
    }

    /// The records pass the reader of the libopus process, and are as many as
    /// it expects for the samples, in pieces of any size.
    #[test]
    fn records_cover_the_pre_skip_and_every_sample() {
        for channels in [1u8, 2] {
            let settings = settings(channels, 96_000);
            for samples in [1usize, 647, 648, 649, 960, 1608, 1609, 4000] {
                let frame = 4 * usize::from(channels);
                let pcm: Vec<u8> = (0..samples * usize::from(channels))
                    .flat_map(|i| ((i as f32 * 0.03).sin() * 0.4).to_le_bytes())
                    .collect();
                let run = |step: usize| {
                    let mut encode = NativeOpus::new(&settings, later(), Bytes(Vec::new()))
                        .ok()
                        .unwrap();
                    for piece in pcm.chunks(step * frame) {
                        encode.enqueue(piece).unwrap();
                    }
                    encode.finish().unwrap().0
                };
                let out = run(4096);
                assert_eq!(out, run(7), "{channels} channels, {samples} samples");
                let mut reader = PacketReader::new(&settings);
                reader
                    .push::<ReadError>(&out, &mut |packet| {
                        assert_eq!(packet.len(), 240);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(
                    reader.packets(),
                    packets_for(312, samples as u64, FRAME_SAMPLES)
                );
                assert_eq!(reader.finish(), Ok(312));
            }
        }
    }
}
