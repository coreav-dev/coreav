use super::{Error, Media, Track, ns_u, overflow, unsupported};
use coreav_mkv::write::{CodecId, Display, Flags, Pose};

pub(super) fn iso_codec(codec: coreav_isobmff::Codec) -> Result<CodecId, Error> {
    use coreav_isobmff::Codec;
    Ok(match codec {
        Codec::H264 => CodecId::H264,
        Codec::Hevc => CodecId::Hevc,
        Codec::Av1 => CodecId::Av1,
        Codec::Vp9 => CodecId::Vp9,
        Codec::Aac => CodecId::Aac,
        Codec::Opus => CodecId::Opus,
        Codec::Mp3 => CodecId::Mp3,
        Codec::Flac => CodecId::Flac,
        Codec::Ac3 => CodecId::Ac3,
        Codec::Eac3 => CodecId::Eac3,
        Codec::Alac => CodecId::Alac,
        _ => return Err(unsupported("an ISO codec without a Matroska mapping")),
    })
}

pub(super) fn codec_id(track: &coreav_mkv::Track) -> Result<CodecId, Error> {
    Ok(match track.codec_id.as_str() {
        "V_MPEG4/ISO/AVC" => CodecId::H264,
        "V_MPEGH/ISO/HEVC" => CodecId::Hevc,
        "V_AV1" => CodecId::Av1,
        "V_VP8" => CodecId::Vp8,
        "V_VP9" => CodecId::Vp9,
        "A_AAC" => CodecId::Aac,
        "A_OPUS" => CodecId::Opus,
        "A_MPEG/L3" => CodecId::Mp3,
        "A_VORBIS" => CodecId::Vorbis,
        "A_FLAC" => CodecId::Flac,
        "A_AC3" => CodecId::Ac3,
        "A_EAC3" => CodecId::Eac3,
        "A_ALAC" => CodecId::Alac,
        "A_PCM/INT/LIT" => CodecId::PcmS16le,
        "V_MJPEG" => CodecId::Mjpeg,
        "V_MS/VFW/FOURCC" if track.fourcc == Some(*b"MPNG") => CodecId::Png,
        _ => return Err(unsupported("a Matroska codec without an output mapping")),
    })
}

/// The `BITMAPINFOHEADER` that names PNG images of this size, with the 24 bits
/// for a pixel that FFmpeg states for every kind of PNG.
pub(super) fn png_header(width: u32, height: u32) -> Vec<u8> {
    let bytes = width.wrapping_mul(height).wrapping_mul(3);
    let mut header = Vec::with_capacity(40);
    for field in [40, width, height] {
        header.extend(u32::to_le_bytes(field));
    }
    for field in [1u16, 24] {
        header.extend(field.to_le_bytes());
    }
    header.extend(b"MPNG");
    for field in [bytes, 0, 0, 0, 0] {
        header.extend(field.to_le_bytes());
    }
    header
}

/// How a copied picture is shown whose pixels have this shape, unless the
/// reduced ratio is past 64 bits.
pub(super) fn shown(shape: Option<(u64, u64)>, (width, height): (u32, u32)) -> Option<Display> {
    let Some((h, v)) = shape.filter(|(h, v)| *h > 0 && *v > 0) else {
        return Some(Display::Unknown);
    };
    if h == v {
        return Some(Display::Encoded);
    }
    let (w, h) = (
        u128::from(width) * u128::from(h),
        u128::from(height) * u128::from(v),
    );
    let (mut divisor, mut rest) = (w, h);
    while rest != 0 {
        (divisor, rest) = (rest, divisor % rest);
    }
    let divisor = divisor.max(1);
    let (w, h) = (u64::try_from(w / divisor), u64::try_from(h / divisor));
    Some(Display::Ratio(w.ok()?, h.ok()?))
}

/// The same in pixels, the only unit that WebM has: the encoded height, and
/// the width that goes with it to the nearest pixel, as FFmpeg writes it. A
/// width past 64 bits stays a ratio, which the writer refuses.
pub(super) fn in_pixels(display: Display, (width, height): (u32, u32)) -> Display {
    match display {
        Display::Ratio(w, h) | Display::Centimetres(w, h) | Display::Inches(w, h) if h > 0 => {
            let (w, h, height) = (u128::from(w), u128::from(h), u128::from(height));
            let Ok(shown) = u64::try_from((2 * height * w + h) / (2 * h)) else {
                return display;
            };
            if shown == u64::from(width) {
                Display::Encoded
            } else {
                Display::Pixels(shown.max(1), height as u64)
            }
        }
        Display::Unknown => Display::Encoded,
        display => display,
    }
}

/// Marks the shape of a sample entry as unknown that only its H.264 or HEVC
/// stream can state.
pub(super) fn unstated(header: &mut Track, aspect: Option<(u32, u32)>) {
    let stream = matches!(header.codec, CodecId::H264 | CodecId::Hevc);
    if let Media::Video { display, .. } = &mut header.media {
        if stream && aspect.is_none_or(|aspect| aspect == (0, 0)) {
            *display = Display::Unknown;
        }
    }
}

/// How a track with this transformation matrix is turned in Matroska: a
/// mirror as a yaw of 180 degrees, then the turn as a roll. Only a matrix
/// that turns, mirrors and scales both axes alike has such angles; any other
/// (a shear, a perspective, two scales) gives none, as in FFmpeg.
pub(super) fn pose(matrix: &[i32; 9]) -> Pose {
    let [a, b, u, c, d, v, ..] = matrix.map(i64::from);
    let turns = a == d && b == -c;
    let mirrors = a == -d && b == c;
    if (u, v) != (0, 0) || (c, d) == (0, 0) || !(turns || mirrors) {
        return Pose::default();
    }
    Pose {
        yaw: if turns { 0.0 } else { 180.0 },
        roll: angle(c, d),
    }
}

/// The angle of the point `(x, y)`, not both 0, in degrees from -180 to 180.
/// Written out because `f64::atan2` makes the default `coreav` link the C math
/// library.
#[allow(clippy::cast_precision_loss)]
fn angle(y: i64, x: i64) -> f64 {
    let (up, across) = (y.unsigned_abs() as f64, x.unsigned_abs() as f64);
    let steep = up > across;
    let mut r = if steep { across / up } else { up / across };
    let mut angle = 0.0;
    // Above tan 22.5, atan r = 45 degrees + atan((r - 1) / (r + 1)).
    if r > core::f64::consts::SQRT_2 - 1.0 {
        r = (r - 1.0) / (r + 1.0);
        angle = 45.0;
    }
    // The Taylor series of atan; the next term is below 2^-64.
    let r2 = r * r;
    let series = (0..24)
        .rev()
        .fold(0.0, |sum, k| 1.0 / f64::from(2 * k + 1) - r2 * sum);
    angle += (r * series).to_degrees();
    if steep {
        angle = 90.0 - angle;
    }
    if x < 0 {
        angle = 180.0 - angle;
    }
    if y < 0 { -angle } else { angle }
}

/// The inverse of [`pose`]: the transformation matrix of a picture with this
/// yaw, pitch and roll, as FFmpeg writes it, without an offset. `None` for
/// angles that are not a turn or mirror in the picture's plane.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn matrix([yaw, pitch, roll]: [f64; 3]) -> Option<[i32; 9]> {
    let mirrored = yaw.abs() == 180.0;
    let stated = roll.is_finite() && roll.abs() < 1e9;
    if pitch != 0.0 || !(mirrored || yaw == 0.0) || !stated {
        return None;
    }
    let (sin, cos) = sin_cos(roll * core::f64::consts::PI / 180.0);
    // FFmpeg cuts the fraction of the 16.16 values off.
    let fixed = |v: f64| (v * 65_536.0) as i32;
    let (a, b) = if mirrored { (-cos, sin) } else { (cos, -sin) };
    Some([
        fixed(a),
        fixed(b),
        0,
        fixed(sin),
        fixed(cos),
        0,
        0,
        0,
        0x4000_0000,
    ])
}

/// The sine and cosine of `x` radians, below 2^27 quarter turns. Written out
/// for the same reason as [`angle`].
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn sin_cos(x: f64) -> (f64, f64) {
    use core::f64::consts::{FRAC_2_PI, FRAC_PI_2};
    // A quarter turn in two parts. The first has 26 bits, so its product with
    // the number of quarter turns is exact.
    let high = f64::from_bits(FRAC_PI_2.to_bits() & !0x7FF_FFFF);
    let low = (FRAC_PI_2 - high) + 6.123_233_995_736_766e-17;
    let quarters = (x * FRAC_2_PI + 0.5_f64.copysign(x)) as i64;
    let count = quarters as f64;
    let r = (x - count * high) - count * low;
    // The Taylor series up to r^21 and r^20, with r at most 45 degrees.
    let r2 = r * r;
    let series = |first: u32| {
        (0..9).rev().fold(0.0, |sum, k| {
            let n = f64::from(2 * k + first);
            (1.0 - r2 * sum) / (n * (n + 1.0))
        })
    };
    let sin = r - r * r2 * series(2);
    let half = 0.5 * r2;
    let near = 1.0 - half;
    let cos = near + ((1.0 - near) - half + half * r2 * series(3));
    match quarters.rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

pub(super) fn description(
    codec: CodecId,
    size: Option<(u32, u32)>,
    aspect: Option<(u32, u32)>,
    rate: Option<u32>,
    channels: Option<u32>,
    bits: Option<u32>,
    config: &[u8],
) -> Result<Track, Error> {
    let media = if let Some((width, height)) = size {
        Media::Video {
            width,
            height,
            pose: Pose::default(),
            colour: coreav_isobmff::Color::default(),
            interlaced: 0,
            field_order: 2,
            display: match aspect.filter(|aspect| *aspect != (0, 0)) {
                Some((a, b)) if a != b => Display::Pixels(
                    u64::from(width) * u64::from(a),
                    u64::from(height) * u64::from(b),
                ),
                _ => Display::Encoded,
            },
        }
    } else {
        Media::Audio {
            sample_rate: rate.unwrap_or(0),
            channels: channels.unwrap_or(0),
            bit_depth: bits,
        }
    };
    let private = match codec {
        CodecId::Aac => coreav_isobmff::esds_decoder_specific_info(config)
            .and_then(|(_, data)| data)
            .ok_or_else(|| unsupported("AAC without AudioSpecificConfig"))?
            .to_vec(),
        CodecId::Opus => opus_head(config)?,
        CodecId::Flac => {
            let mut p = b"fLaC".to_vec();
            p.extend_from_slice(
                config
                    .get(4..)
                    .ok_or_else(|| unsupported("invalid FLAC configuration"))?,
            );
            p
        }
        CodecId::Alac => config
            .get(4..)
            .ok_or_else(|| unsupported("invalid ALAC configuration"))?
            .to_vec(),
        CodecId::Mp3 | CodecId::Ac3 | CodecId::Eac3 | CodecId::Vp9 | CodecId::PcmS16le => {
            Vec::new()
        }
        _ => config.to_vec(),
    };
    Ok(Track {
        codec,
        private,
        media,
        default_duration_ns: None,
        codec_delay_ns: 0,
        seek_pre_roll_ns: if codec == CodecId::Opus {
            80_000_000
        } else {
            0
        },
        language: "und".into(),
        name: None,
        flags: Flags::default(),
    })
}

pub(super) fn set_delay(header: &mut Track, trim: u64, scale: u32) -> Result<(), Error> {
    if scale == 0 {
        return Err(unsupported("zero audio timescale"));
    }
    header.codec_delay_ns = if header.codec == CodecId::Opus {
        let samples = trim.checked_mul(48_000).ok_or_else(overflow)?;
        if samples % u64::from(scale) != 0 {
            return Err(unsupported("Opus trim is not a whole 48 kHz sample"));
        }
        let pre_skip = u16::try_from(samples / u64::from(scale))
            .map_err(|_| unsupported("Opus trim exceeds its pre-skip field"))?;
        header
            .private
            .get_mut(10..12)
            .ok_or_else(|| unsupported("invalid OpusHead"))?
            .copy_from_slice(&pre_skip.to_le_bytes());
        ns_u(u64::from(pre_skip), 48_000)?
    } else {
        ns_u(trim, u64::from(scale))?
    };
    Ok(())
}

pub(super) fn opus_duration(header: &[u8]) -> Result<u64, Error> {
    let toc = *header
        .first()
        .ok_or_else(|| unsupported("empty Opus packet"))?;
    let config = toc >> 3;
    let per_frame: u32 = match config {
        0..=11 => match config & 3 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        },
        12..=15 => 480 << (config & 1),
        _ => 120 << (config & 3),
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(
            *header
                .get(1)
                .ok_or_else(|| unsupported("truncated Opus packet"))?
                & 63,
        ),
    };
    let samples = per_frame
        .checked_mul(frames)
        .filter(|n| (1..=5760).contains(n))
        .ok_or_else(|| unsupported("invalid Opus packet duration"))?;
    ns_u(u64::from(samples), 48_000)
}

pub(super) fn entry(bytes: &[u8], audio: bool) -> Result<Track, Error> {
    replacement(bytes, audio, false)
}

/// The header of a replaced track. With `unknown_shape`, a video entry that
/// states no pixel shape is one of unknown shape instead of square.
pub(super) fn replacement(entry: &[u8], audio: bool, unknown_shape: bool) -> Result<Track, Error> {
    let codec = match entry.get(4..8) {
        Some(b"avc1" | b"avc3") => CodecId::H264,
        Some(b"hvc1" | b"hev1") => CodecId::Hevc,
        Some(b"av01") => CodecId::Av1,
        Some(b"vp09") => CodecId::Vp9,
        Some(b"mp4a") => CodecId::Aac,
        Some(b"Opus") => CodecId::Opus,
        _ => return Err(unsupported("unmapped replacement entry")),
    };
    let mut at = if audio { 36usize } else { 86usize };
    let mut config = &[][..];
    let mut aspect = None;
    let mut colour = None;
    while at < entry.len() {
        let size = be32(entry, at)? as usize;
        if size < 8 {
            return Err(unsupported("invalid replacement entry child"));
        }
        let end = at.checked_add(size).ok_or_else(overflow)?;
        let payload = entry
            .get(at + 8..end)
            .ok_or_else(|| unsupported("truncated replacement configuration"))?;
        match entry.get(at + 4..at + 8) {
            Some(b"avcC" | b"hvcC" | b"av1C" | b"vpcC" | b"esds" | b"dOps") => config = payload,
            Some(b"pasp") => aspect = Some((be32(payload, 0)?, be32(payload, 4)?)),
            Some(b"colr") => {
                if audio {
                    return Err(unsupported("colour on an audio replacement"));
                }
                let nclx = match payload.get(..4) {
                    Some(b"nclx") => true,
                    Some(b"nclc") => false,
                    _ => return Err(unsupported("unmapped replacement colour description")),
                };
                colour = Some(coreav_isobmff::Color {
                    primaries: Some(be16(payload, 4)?),
                    transfer: Some(be16(payload, 6)?),
                    matrix: Some(be16(payload, 8)?),
                    full_range: if nclx {
                        Some(*payload.get(10).ok_or_else(overflow)? & 0x80 != 0)
                    } else {
                        None
                    },
                });
            }
            _ => {}
        }
        at = end;
    }
    let mut header = description(
        codec,
        if audio {
            None
        } else {
            Some((u32::from(be16(entry, 32)?), u32::from(be16(entry, 34)?)))
        },
        aspect,
        if audio {
            Some(be32(entry, 32)? >> 16)
        } else {
            None
        },
        if audio {
            Some(u32::from(be16(entry, 24)?))
        } else {
            None
        },
        None,
        config,
    )?;
    if unknown_shape {
        unstated(&mut header, aspect);
    }
    if let Media::Video { colour: c, .. } = &mut header.media {
        let signalled = match codec {
            CodecId::H264 => {
                coreav_isobmff::parameter_set_color(coreav_isobmff::FourCc(*b"avcC"), config).map(
                    |mut color| {
                        color.full_range = Some(color.full_range.unwrap_or(false));
                        color
                    },
                )
            }
            _ => None,
        };
        *c = colour.or(signalled).unwrap_or_default();
        c.full_range = c.full_range.or(signalled.and_then(|v| v.full_range));
    }
    Ok(header)
}

fn opus_head(config: &[u8]) -> Result<Vec<u8>, Error> {
    if config.first() != Some(&0) || config.len() < 11 {
        return Err(unsupported("invalid dOps configuration"));
    }
    let mut p = b"OpusHead".to_vec();
    p.extend([1, *config.get(1).ok_or_else(overflow)?]);
    p.extend(be16(config, 2)?.to_le_bytes());
    p.extend(be32(config, 4)?.to_le_bytes());
    p.extend(be16(config, 8)?.to_le_bytes());
    p.extend_from_slice(config.get(10..).ok_or_else(overflow)?);
    Ok(p)
}
fn be16(b: &[u8], at: usize) -> Result<u16, Error> {
    Ok(u16::from_be_bytes(
        b.get(at..at + 2)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(overflow)?,
    ))
}
fn be32(b: &[u8], at: usize) -> Result<u32, Error> {
    Ok(u32::from_be_bytes(
        b.get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(overflow)?,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use coreav_isobmff::Color;

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn angles_are_those_of_atan2() {
        for step in 0..3600 {
            let (sin, cos) = (f64::from(step) / 10.0).to_radians().sin_cos();
            for scale in [100.0, 65_536.0, 2_147_483_647.0] {
                #[allow(clippy::cast_possible_truncation)]
                let (y, x) = ((sin * scale).round() as i64, (cos * scale).round() as i64);
                let expected = (y as f64).atan2(x as f64).to_degrees();
                assert!((angle(y, x) - expected).abs() < 1e-12, "{y} {x}");
            }
        }
        for (y, x, exact) in [
            (0, 5, 0.0),
            (5, 5, 45.0),
            (5, 0, 90.0),
            (0, -5, 180.0),
            (-5, 0, -90.0),
        ] {
            assert_eq!(angle(y, x), exact);
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn poses_give_the_matrix_of_the_sine_and_cosine() {
        const W: i32 = 0x4000_0000;
        let steps = (-7200..=7200).map(|step| f64::from(step) / 10.0);
        let others = [
            1e-5,
            -1e-9,
            29.999_930_435_999_335,
            123_456.789,
            -1e7,
            9.9e8,
        ];
        for roll in steps.chain(others) {
            let (sin, cos) = (roll * core::f64::consts::PI / 180.0).sin_cos();
            let (ours, theirs) = (sin_cos(roll * core::f64::consts::PI / 180.0), (sin, cos));
            assert!(
                (ours.0 - theirs.0).abs() < 3e-16,
                "{roll}: {ours:?} {theirs:?}"
            );
            assert!(
                (ours.1 - theirs.1).abs() < 3e-16,
                "{roll}: {ours:?} {theirs:?}"
            );
            let fixed = |v: f64| (v * 65_536.0) as i32;
            let (a, b, c, d) = (fixed(cos), fixed(-sin), fixed(sin), fixed(cos));
            assert_eq!(
                matrix([0.0, 0.0, roll]),
                Some([a, b, 0, c, d, 0, 0, 0, W]),
                "{roll}"
            );
            for yaw in [180.0, -180.0] {
                assert_eq!(
                    matrix([yaw, 0.0, roll]),
                    Some([-a, -b, 0, c, d, 0, 0, 0, W]),
                    "{roll}"
                );
            }
        }
        for angles in [
            [90.0, 0.0, 0.0],
            [179.0, 0.0, 90.0],
            [0.0, 5.0, 90.0],
            [180.0, 180.0, 0.0],
            [0.0, 0.0, 1e9],
            [0.0, 0.0, f64::NAN],
            [180.0, 0.0, f64::INFINITY],
            [f64::NAN, 0.0, 90.0],
            [0.0, f64::NAN, 90.0],
        ] {
            assert_eq!(matrix(angles), None, "{angles:?}");
        }
    }

    #[test]
    fn a_matrix_survives_as_a_pose() {
        const ONE: i32 = 0x1_0000;
        const W: i32 = 0x4000_0000;
        for (a, b, c, d) in [
            (ONE, 0, 0, ONE),
            (0, ONE, -ONE, 0),
            (-ONE, 0, 0, -ONE),
            (0, -ONE, ONE, 0),
            (-ONE, 0, 0, ONE),
            (ONE, 0, 0, -ONE),
            (0, ONE, ONE, 0),
            (0, -ONE, -ONE, 0),
        ] {
            let stated = [a, b, 0, c, d, 0, 0, 0, W];
            let Pose { yaw, roll } = pose(&stated);
            assert_eq!(matrix([yaw, 0.0, roll]), Some(stated));
        }
    }

    #[test]
    fn only_an_even_turn_or_mirror_has_a_pose() {
        const ONE: i32 = 0x1_0000;
        const W: i32 = 0x4000_0000;
        let of = |a, b, u, c, d, v| {
            let Pose { yaw, roll } = pose(&[a, b, u, c, d, v, 5, 7, W]);
            (yaw, roll)
        };
        assert_eq!(of(ONE, 0, 0, 0, ONE, 0), (0.0, 0.0));
        assert_eq!(of(0, ONE, 0, -ONE, 0, 0), (0.0, -90.0));
        assert_eq!(of(-ONE, 0, 0, 0, -ONE, 0), (0.0, 180.0));
        assert_eq!(of(0, -2 * ONE, 0, 2 * ONE, 0, 0), (0.0, 90.0));
        assert_eq!(of(-ONE, 0, 0, 0, ONE, 0), (180.0, 0.0));
        assert_eq!(of(ONE, 0, 0, 0, -ONE, 0), (180.0, 180.0));
        assert_eq!(of(0, ONE, 0, ONE, 0, 0), (180.0, 90.0));
        assert_eq!(of(0, -ONE, 0, -ONE, 0, 0), (180.0, -90.0));
        assert_eq!(of(0, i32::MIN, 0, i32::MIN, 0, 0), (180.0, -90.0));
        for (a, b, u, c, d, v) in [
            (0, 0, 0, 0, 0, 0),
            (0, ONE, 1, -ONE, 0, 0),
            (0, ONE, 0, -ONE, 0, 1),
            (0, ONE, 0, -ONE - 1, 0, 0),
            (1, ONE, 0, -ONE, 0, 0),
            (-ONE, 0, 0, 0, ONE + 1, 0),
            (0, i32::MAX, 0, i32::MIN, 0, 0),
        ] {
            assert_eq!(of(a, b, u, c, d, v), (0.0, 0.0), "{a} {b} {u} {c} {d} {v}");
        }
    }

    fn colour(config: &[u8], declared: Option<crate::mux::Nclx>) -> Color {
        let bytes = crate::mux::avc1_sample_entry(320, 240, config, None, declared).unwrap();
        match entry(&bytes, false).unwrap().media {
            Media::Video { colour, .. } => colour,
            _ => panic!("video replacement"),
        }
    }

    #[test]
    fn a_replaced_track_states_a_long_pixel_shape() {
        let config = [1, 66, 0, 30, 255, 224, 0];
        let shape = Some((101_407_788, 75_707_401));
        let bytes = crate::mux::avc1_sample_entry(308, 228, &config, shape, None).unwrap();
        let Media::Video { display, .. } = entry(&bytes, false).unwrap().media else {
            panic!("video replacement");
        };
        assert_eq!(display, Display::Pixels(31_233_598_704, 17_261_287_428));
    }

    #[test]
    fn replacement_colour_uses_its_own_readable_configuration_and_container_override() {
        let absent = [
            1, 66, 0, 30, 255, 225, 0, 8, 103, 66, 0, 30, 244, 10, 15, 200,
        ];
        let limited = [
            1, 66, 0, 30, 255, 225, 0, 13, 103, 66, 0, 30, 244, 10, 15, 211, 80, 16, 16, 16, 32,
        ];
        let full = [
            1, 66, 0, 30, 255, 225, 0, 13, 103, 66, 0, 30, 244, 10, 15, 211, 112, 16, 16, 16, 32,
        ];
        assert_eq!(
            colour(&absent, None),
            Color {
                full_range: Some(false),
                ..Color::default()
            }
        );
        for (config, full_range) in [(&limited, false), (&full, true)] {
            assert_eq!(
                colour(config, None),
                Color {
                    primaries: Some(1),
                    transfer: Some(1),
                    matrix: Some(1),
                    full_range: Some(full_range),
                }
            );
        }
        for config in [&absent[..12], &[1, 66, 0, 30, 255, 224, 0][..]] {
            assert_eq!(colour(config, None), Color::default());
        }
        assert_eq!(
            colour(
                &limited,
                Some(crate::mux::Nclx {
                    primaries: 9,
                    transfer: 16,
                    matrix: 1,
                    full_range: true,
                })
            ),
            Color {
                primaries: Some(9),
                transfer: Some(16),
                matrix: Some(1),
                full_range: Some(true)
            }
        );
        let mut nclc = crate::mux::avc1_sample_entry(
            320,
            240,
            &full,
            None,
            Some(crate::mux::Nclx {
                primaries: 9,
                transfer: 16,
                matrix: 1,
                full_range: false,
            }),
        )
        .unwrap();
        let at = nclc.windows(4).position(|v| v == b"nclx").unwrap();
        nclc[at..at + 4].copy_from_slice(b"nclc");
        nclc.pop();
        nclc[at - 8..at - 4].copy_from_slice(&18u32.to_be_bytes());
        let size = nclc.len() as u32;
        nclc[..4].copy_from_slice(&size.to_be_bytes());
        assert!(matches!(
            entry(&nclc, false).unwrap().media,
            Media::Video {
                colour: Color {
                    primaries: Some(9),
                    transfer: Some(16),
                    matrix: Some(1),
                    full_range: Some(true),
                },
                ..
            }
        ));
    }
}
