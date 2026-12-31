//! The whole pipeline on an arbitrary file: container detection, track
//! choice, demuxing, decoding and conversion, resampled and downmixed for
//! some inputs, all of it or a part, into a sink that drops the samples. The output limit is
//! lowered so that one input stays fast.
#![no_main]

use core::ops::Range;
use coreav_audio::{Error, Gaps, Limits, Options, OutputFormat, SampleFormat, Sink, decode};
use coreav_isobmff::SliceSource;
use libfuzzer_sys::fuzz_target;

struct Drop(Range<u64>);

impl Sink for Drop {
    fn start(&mut self, _: &OutputFormat) -> Result<(), Error> {
        Ok(())
    }
    fn write(&mut self, _: &[u8]) -> Result<(), Error> {
        Ok(())
    }
    fn wanted(&self) -> Range<u64> {
        self.0.clone()
    }
}

fuzz_target!(|data: &[u8]| {
    let limits = Limits {
        max_output_samples: 1 << 22,
        ..Limits::default()
    };
    let format = match data.last().copied().unwrap_or(0) % 4 {
        0 => SampleFormat::S16,
        1 => SampleFormat::S24,
        2 => SampleFormat::S32,
        _ => SampleFormat::F32,
    };
    let threads = 1 + usize::from(data.first().copied().unwrap_or(0) % 2) * 3;
    // The second byte picks a conversion: none, 16 kHz mono, 48 kHz, a
    // rate prime to the common ones, or stereo.
    let (sample_rate, channels) = match data.get(1).copied().unwrap_or(0) % 5 {
        0 => (None, None),
        1 => (Some(16_000), Some(1)),
        2 => (Some(48_000), None),
        3 => (Some(7_919), Some(1)),
        _ => (None, Some(2)),
    };
    let options = Options {
        stream: None,
        format,
        threads,
        sample_rate,
        channels,
        unscaled_mix: false,
        skip_leading_silence: data.get(2).copied().unwrap_or(0) % 2 == 1,
        origin_ns: u64::from(data.get(3).copied().unwrap_or(0)) << (data.get(4).copied().unwrap_or(0) % 57),
        trim_last_packet: data.get(2).copied().unwrap_or(0) % 4 > 1,
        strict: data.get(2).copied().unwrap_or(0) % 8 > 3,
        gaps: match data.last().copied().unwrap_or(0) / 4 % 3 {
            0 => Gaps::Join,
            1 => Gaps::Report,
            _ => Gaps::Fill,
        },
    };
    // The third byte picks a part of the output, or all of it.
    let part = u64::from(data.get(2).copied().unwrap_or(0));
    let wanted = match part % 4 {
        0 => 0..u64::MAX,
        1 => 0..part * 64,
        2 => part * 64..part * 256,
        _ => part * 64..u64::MAX,
    };
    let _ = decode(SliceSource::new(data), &options, &limits, &mut Drop(wanted));
});
