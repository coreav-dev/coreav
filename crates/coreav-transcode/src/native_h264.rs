//! Bounded native H.264 access units for the existing transcode spool and muxers.

use coreav_frame::{ChromaLocation, ColorInfo, PixelFormat, Pixels};
use coreav_h264_encoder::{Colour, Deblocking, Gop, Limits, Plane, SampleAspectRatio, Settings};
use std::num::NonZeroU32;

use crate::Error;
use crate::encoder::{EncoderSettings, Sink};

pub use coreav_h264_encoder::RateMode;

/// Explicit preference for the opt-in native encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeH264 {
    /// Integer CRF or fixed QP, from 10 through 51.
    pub rate: RateMode,
    /// Pictures from one IDR picture to the next, FFmpeg's `-g`.
    pub idr_interval: NonZeroU32,
}

impl NativeH264 {
    /// The IDR interval libx264 uses when FFmpeg is given no `-g`.
    pub const DEFAULT_IDR_INTERVAL: NonZeroU32 = match NonZeroU32::new(250) {
        Some(interval) => interval,
        None => NonZeroU32::MIN,
    };

    /// `rate` with the default IDR interval.
    pub fn new(rate: RateMode) -> Self {
        Self {
            rate,
            idr_interval: Self::DEFAULT_IDR_INTERVAL,
        }
    }
}

pub(crate) fn color(color: ColorInfo) -> ColorInfo {
    ColorInfo {
        primaries: Some(color.primaries.unwrap_or(2)),
        transfer: Some(color.transfer.unwrap_or(2)),
        matrix: Some(color.matrix.unwrap_or(2)),
        full_range: Some(color.full_range.unwrap_or(false)),
        chroma_location: Some(ChromaLocation::Left),
    }
}

pub(crate) fn aspect(value: Option<(u64, u64)>) -> Result<SampleAspectRatio, Error> {
    let Some((mut n, mut d)) = value.filter(|(n, d)| *n > 0 && *d > 0 && n != d) else {
        return Ok(SampleAspectRatio::default());
    };
    let (mut a, mut b) = (n, d);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    n /= a;
    d /= a;
    let invalid = || Error::NativeIneligible("the sample aspect does not fit native H.264");
    SampleAspectRatio::new(
        u32::try_from(n).map_err(|_| invalid())?,
        u32::try_from(d).map_err(|_| invalid())?,
    )
    .map_err(ineligible)
}

/// The widest gap, in ticks of the sending clock, between a picture coded as
/// a B picture and the next picture. The reference picture after a run of B
/// pictures needs a composition offset of up to two more such gaps than the
/// run holds pictures: the run's gaps, and the decode-time shift of two
/// pictures that the outer B pictures of a run of three need, decoded after
/// its middle one. MP4's `ctts` holds it in 32 bits, and FFmpeg reads
/// offsets above `i32::MAX` as negative.
const B_GAP: i128 = (i32::MAX / (coreav_h264_encoder::B_PICTURES as i32 + 2)) as i128;

pub(crate) struct Encoder<S> {
    encoder: coreav_h264_encoder::Encoder,
    sink: S,
    frames: u64,
    size: (u32, u32),
    last_time: Option<i64>,
}

impl<S: Sink> Encoder<S> {
    pub(crate) fn new(
        settings: &EncoderSettings,
        request: NativeH264,
        max_bytes: u64,
        sink: S,
    ) -> Result<Self, Error> {
        if settings.format != PixelFormat::YUV420P {
            return Err(Error::NativeIneligible(
                "native H.264 needs 8-bit 4:2:0 pixels",
            ));
        }
        if settings.constraints.profile.is_some() || settings.constraints.level.is_some() {
            return Err(Error::NativeIneligible(
                "native H.264 sets its own profile and level",
            ));
        }
        let c = settings.color;
        let settings_native = Settings {
            frame_rate: coreav_h264_encoder::FrameRate::new(
                settings.frame_rate.num,
                settings.frame_rate.den,
            )
            .map_err(ineligible)?,
            sample_aspect_ratio: aspect(
                settings
                    .sample_aspect
                    .map(|(n, d)| (u64::from(n), u64::from(d))),
            )?,
            width: settings.width as usize,
            height: settings.height as usize,
            rate_mode: request.rate,
            colour: Colour {
                full_range: c.full_range.unwrap_or(false),
                primaries: c.primaries.unwrap_or(2),
                transfer: c.transfer.unwrap_or(2),
                matrix: c.matrix.unwrap_or(2),
                chroma_location: 0,
            },
            deblocking: Deblocking::Enabled,
            gop: Gop::Fixed {
                idr_interval: request.idr_interval.get(),
            },
        };
        let limits = Limits {
            frames: u64::MAX,
            total_bytes: max_bytes,
            ..Limits::default()
        };
        let encoder = match settings.threads.filter(|n| *n > 0) {
            Some(n) => {
                coreav_h264_encoder::Encoder::with_threads(settings_native, limits, n as usize)
            }
            None => coreav_h264_encoder::Encoder::new(settings_native, limits),
        }
        .map_err(ineligible)?
        .without_reconstruction();
        Ok(Self {
            encoder,
            sink,
            frames: 0,
            size: (settings.width, settings.height),
            last_time: None,
        })
    }

    /// Encodes the picture presented at `time`. A picture waiting as a B
    /// picture is coded as a reference picture first when `time` is more
    /// than [`B_GAP`] after it.
    pub(crate) fn send_frame(&mut self, pixels: Pixels, time: i64) -> Result<(), Error> {
        let picture = pixels
            .into_cpu()
            .map_err(|_| Error::NativeIneligible("native H.264 needs CPU planes"))?;
        if picture.format() != PixelFormat::YUV420P
            || (picture.width(), picture.height()) != self.size
        {
            return Err(Error::NativeIneligible(
                "native H.264 needs fixed-size 4:2:0 pictures",
            ));
        }
        let view = |index: usize, width, height| {
            let plane = picture
                .planes()
                .get(index)
                .ok_or(Error::NativeIneligible("native H.264 needs three planes"))?;
            Plane::new(plane.data(), plane.stride(), width, height).map_err(ineligible)
        };
        let (width, height) = (picture.width() as usize, picture.height() as usize);
        if self
            .last_time
            .is_some_and(|last| i128::from(time) - i128::from(last) > B_GAP)
        {
            let units = self.encoder.finish().map_err(ineligible)?;
            self.write(units)?;
        }
        let units = self
            .encoder
            .encode(coreav_h264_encoder::Picture {
                y: view(0, width, height)?,
                cb: view(1, width / 2, height / 2)?,
                cr: view(2, width / 2, height / 2)?,
            })
            .map_err(ineligible)?;
        self.frames += 1;
        self.last_time = Some(time);
        self.write(units)
    }

    fn write(&mut self, units: Vec<coreav_h264_encoder::AccessUnit>) -> Result<(), Error> {
        for access in units {
            for nal in &access.nals {
                self.sink.write(&[0, 0, 0, 1]).map_err(Error::Encode)?;
                self.sink.write(nal).map_err(Error::Encode)?;
            }
        }
        Ok(())
    }

    pub(crate) fn frames_sent(&self) -> u64 {
        self.frames
    }

    /// Writes the pictures the encoder still holds and returns the sink.
    pub(crate) fn finish(mut self) -> Result<S, Error> {
        let units = self.encoder.finish().map_err(ineligible)?;
        self.write(units)?;
        Ok(self.sink)
    }
}

fn ineligible(_: coreav_h264_encoder::Error) -> Error {
    Error::NativeIneligible("the picture exceeds native H.264 settings or coding limits")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::encoder::{FrameRate, Profile};

    #[derive(Default)]
    struct Bytes(Vec<u8>);
    impl Sink for Bytes {
        fn write(&mut self, data: &[u8]) -> Result<bool, coreav_decode::Error> {
            self.0.extend_from_slice(data);
            Ok(true)
        }
    }

    fn picture() -> coreav_frame::Picture {
        coreav_frame::Picture::new(
            18,
            34,
            PixelFormat::YUV420P,
            [(24, 34), (16, 17), (16, 17)]
                .into_iter()
                .map(|(stride, rows)| coreav_frame::Plane::new(vec![128; stride * rows], stride))
                .collect(),
        )
        .unwrap()
    }

    fn settings(threads: u32) -> EncoderSettings {
        EncoderSettings {
            threads: Some(threads),
            color: color(ColorInfo::default()),
            ..EncoderSettings::new(18, 34, PixelFormat::YUV420P, FrameRate { num: 30, den: 1 })
        }
    }

    #[test]
    fn padded_planes_and_every_quality_mode_are_thread_independent() {
        for rate in [
            RateMode::Crf(10),
            RateMode::Crf(23),
            RateMode::Crf(51),
            RateMode::FixedQp(10),
            RateMode::FixedQp(51),
        ] {
            let mut expected = None;
            for threads in [0, 1, 2, 8, 128] {
                let mut encoder = Encoder::new(
                    &settings(threads),
                    NativeH264::new(rate),
                    1_000_000,
                    Bytes::default(),
                )
                .unwrap();
                for time in 0..3 {
                    encoder.send_frame(Pixels::Cpu(picture()), time).unwrap();
                }
                assert_eq!(encoder.frames_sent(), 3);
                let bytes = encoder.finish().unwrap().0;
                assert!(!bytes.is_empty());
                if let Some(expected) = &expected {
                    assert_eq!(&bytes, expected);
                } else {
                    expected = Some(bytes);
                }
            }
        }
    }

    #[test]
    fn a_gap_too_wide_for_mp4_composition_offsets_ends_a_b_picture_wait() {
        let b_pictures = |gap: i64| {
            let mut encoder = Encoder::new(
                &settings(1),
                NativeH264::new(RateMode::FixedQp(28)),
                1_000_000,
                Bytes::default(),
            )
            .unwrap();
            for time in [0, 10, 10 + gap, 20 + gap] {
                encoder.send_frame(Pixels::Cpu(picture()), time).unwrap();
            }
            let bytes = encoder.finish().unwrap().0;
            bytes
                .windows(5)
                .filter(|unit| unit == &[0, 0, 0, 1, 0x01])
                .count()
        };
        let widest = B_GAP as i64;
        assert_eq!(b_pictures(10), 2);
        assert_eq!(b_pictures(widest), 2);
        assert_eq!(b_pictures(widest + 1), 1);
    }

    #[test]
    fn library_limits_are_retryable_without_counting_a_failed_picture() {
        let request = NativeH264::new(RateMode::Crf(23));
        let mut encoder = Encoder::new(&settings(1), request, 1, Bytes::default()).unwrap();
        assert!(matches!(
            encoder.send_frame(Pixels::Cpu(picture()), 0),
            Err(Error::NativeIneligible(_))
        ));
        assert_eq!(encoder.frames_sent(), 0);
        assert!(encoder.finish().unwrap().0.is_empty());
        for (width, height) in [(14, 16), (16, 14), (1922, 16), (16, 1082), (17, 16)] {
            let settings = EncoderSettings {
                width,
                height,
                ..settings(1)
            };
            assert!(matches!(
                Encoder::new(&settings, request, 1_000_000, Bytes::default()),
                Err(Error::NativeIneligible(_))
            ));
        }
        let settings = EncoderSettings {
            sample_aspect: Some((4, 3)),
            ..settings(1)
        };
        assert!(Encoder::new(&settings, request, 1_000_000, Bytes::default()).is_ok());
        for (profile, level) in [(Some(Profile::Main), None), (None, Some(30))] {
            let mut settings = settings.clone();
            settings.constraints.profile = profile;
            settings.constraints.level = level;
            assert!(matches!(
                Encoder::new(&settings, request, 1_000_000, Bytes::default()),
                Err(Error::NativeIneligible(_))
            ));
        }
        let settings = EncoderSettings {
            sample_aspect: Some((65536, 65535)),
            ..settings
        };
        assert!(matches!(
            Encoder::new(&settings, request, 1_000_000, Bytes::default()),
            Err(Error::NativeIneligible(_))
        ));
    }

    #[test]
    fn sample_aspect_is_exact_and_preserves_unspecified_and_square_bytes() {
        for value in [
            None,
            Some((0, 1)),
            Some((1, 0)),
            Some((1, 1)),
            Some((u64::MAX, u64::MAX)),
        ] {
            assert_eq!(aspect(value).unwrap(), SampleAspectRatio::default());
        }
        assert_eq!(
            aspect(Some((16 * 1_000_000_000, 15 * 1_000_000_000))).unwrap(),
            SampleAspectRatio::new(16, 15).unwrap()
        );
        assert!(aspect(Some((u64::MAX, u64::MAX - 1))).is_err());
        assert!(aspect(Some((65536, 65535))).is_err());
        let mut previous = None;
        for sample_aspect in [None, Some((0, 1)), Some((1, 1)), Some((16, 16))] {
            let settings = EncoderSettings {
                sample_aspect,
                ..settings(1)
            };
            let mut encoder = Encoder::new(
                &settings,
                NativeH264::new(RateMode::Crf(23)),
                1_000_000,
                Bytes::default(),
            )
            .unwrap();
            encoder.send_frame(Pixels::Cpu(picture()), 0).unwrap();
            let bytes = encoder.finish().unwrap().0;
            if let Some(previous) = &previous {
                assert_eq!(&bytes, previous);
            }
            previous = Some(bytes);
        }
    }

    #[test]
    fn fractional_rate_and_declared_aspect_are_thread_independent() {
        let mut previous = None;
        for threads in [0, 1, 2, 8] {
            let settings = EncoderSettings {
                frame_rate: FrameRate {
                    num: 30000,
                    den: 1001,
                },
                sample_aspect: Some((16, 15)),
                ..settings(threads)
            };
            let mut encoder = Encoder::new(
                &settings,
                NativeH264::new(RateMode::FixedQp(28)),
                1_000_000,
                Bytes::default(),
            )
            .unwrap();
            for time in 0..3 {
                encoder.send_frame(Pixels::Cpu(picture()), time).unwrap();
            }
            let bytes = encoder.finish().unwrap().0;
            if let Some(previous) = &previous {
                assert_eq!(&bytes, previous);
            }
            previous = Some(bytes);
        }
    }
}
