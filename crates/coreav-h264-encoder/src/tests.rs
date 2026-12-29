#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;
use bits::{Bits, Sink};

std::thread_local! {
    pub(crate) static MOTION_RESERVE_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static SLOT_RESERVE_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static B_PICTURES: std::cell::Cell<usize> = const { std::cell::Cell::new(crate::api::B_PICTURES) };
    pub(crate) static MAIN_PROFILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static FORCED_B: std::cell::Cell<Option<(crate::motion::Layout, usize)>> = const { std::cell::Cell::new(None) };
    pub(crate) static CAVLC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static MIXED_B: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    pub(crate) static MIXED_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static MIXED_FORCED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static REFUSED_B_ORDER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Codes every picture of a fixed GOP as an IDR or P picture, for tests of
/// the P picture path.
pub(crate) fn p_only() {
    B_PICTURES.set(0);
}

/// Codes with the 4x4 transform alone, in the Main profile, for tests that
/// need streams of a known size or syntax.
pub(crate) fn main_profile() {
    MAIN_PROFILE.set(true);
}

fn settings(width: usize, height: usize, qp: u8) -> Settings {
    Settings {
        frame_rate: FrameRate::default(),
        sample_aspect_ratio: SampleAspectRatio::default(),
        width,
        height,
        rate_mode: RateMode::FixedQp(qp),
        deblocking: Deblocking::Disabled,
        gop: Gop::AllIntra,
        colour: Colour {
            full_range: false,
            primaries: 1,
            transfer: 1,
            matrix: 1,
            chroma_location: 0,
        },
    }
}

#[test]
fn rational_signalling_rejects_zero_and_unrepresentable_values() {
    for (num, den) in [(0, 1), (1, 0), (0, 0), (u32::MAX, 1), (1 << 31, 1)] {
        assert_eq!(FrameRate::new(num, den), Err(Error::Settings));
    }
    for (num, den) in [
        (0, 1),
        (1, 0),
        (0, 0),
        (65536, 1),
        (1, 65536),
        (u32::MAX, 2),
    ] {
        assert_eq!(SampleAspectRatio::new(num, den), Err(Error::Settings));
    }
    assert_eq!(
        FrameRate::new(60000, 2002).unwrap().as_ratio(),
        (30000, 1001)
    );
    assert_eq!(
        FrameRate::new(u32::MAX, u32::MAX).unwrap().as_ratio(),
        (1, 1)
    );
    assert_eq!(
        FrameRate::new(u32::MAX / 2, u32::MAX).unwrap().as_ratio(),
        (u32::MAX / 2, u32::MAX)
    );
    for (num, den, tick, scale) in [
        (u32::MAX, u32::MAX - 1, (u32::MAX - 1) / 2, u32::MAX),
        (1, u32::MAX, u32::MAX, 2),
        (u32::MAX / 2, u32::MAX, u32::MAX, u32::MAX - 1),
    ] {
        let rate = FrameRate::new(num, den).unwrap();
        assert_eq!(rate.timing(), (tick, u64::from(scale)));
        let mut s = settings(16, 16, 26);
        s.frame_rate = rate;
        let encoder = Encoder::new(s, Limits::default()).unwrap();
        let mut bits = Bits::new(1000);
        syntax::sps(&mut bits, &encoder).unwrap();
        assert!(!bits.nal(0x67).unwrap().is_empty());
    }
    assert_eq!(
        SampleAspectRatio::new(80000, 66000).unwrap().as_ratio(),
        (40, 33)
    );
    assert_eq!(
        SampleAspectRatio::new(u32::MAX, u32::MAX)
            .unwrap()
            .as_ratio(),
        (1, 1)
    );
    let mut s = settings(1920, 1080, 26);
    s.frame_rate = FrameRate::new(983040, 8160).unwrap();
    assert!(Encoder::new(s, Limits::default()).is_ok());
    s.frame_rate = FrameRate::new(983041, 8160).unwrap();
    assert!(matches!(
        Encoder::new(s, Limits::default()),
        Err(Error::Limit)
    ));
}

#[test]
fn vui_rationals_preserve_syntax_and_native_picture_roundtrips() {
    p_only();
    let sars = [
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
        (17, 13),
        (65535, 65534),
    ];
    let output = std::env::var_os("H264_VUI_FIXTURE_DIR").map(std::path::PathBuf::from);
    if let Some(path) = &output {
        std::fs::create_dir_all(path).unwrap();
    }
    let y = [128; 256];
    let uv = [128; 64];
    let picture = Picture {
        y: Plane::new(&y, 16, 16, 16).unwrap(),
        cb: Plane::new(&uv, 8, 8, 8).unwrap(),
        cr: Plane::new(&uv, 8, 8, 8).unwrap(),
    };
    for (num, den) in [
        (24000, 1001),
        (25, 1),
        (30000, 1001),
        (50, 1),
        (60, 1),
        (30, 1),
        (25, 2),
    ] {
        for (index, (width, height)) in sars.into_iter().enumerate() {
            let mut s = settings(16, 16, 26);
            s.frame_rate = FrameRate::new(num, den).unwrap();
            s.sample_aspect_ratio = SampleAspectRatio::new(width, height).unwrap();
            s.gop = Gop::Fixed { idr_interval: 32 };
            let mut encoder = Encoder::new(s, Limits::default()).unwrap();
            let mut decoder = coreav_h264::Decoder::with_kernels(
                coreav_h264::Scalar,
                coreav_h264::Limits::default(),
            )
            .with_mode(coreav_h264::Mode::EveryPicture);
            let mut stream = Vec::new();
            for frame in 0..64 {
                let au = encoder.encode_one(picture).unwrap();
                assert_eq!(au.nals.len(), if frame % 32 == 0 { 6 } else { 1 });
                if frame % 32 == 0 {
                    let mut r = nal_reader(&au.nals[0]);
                    assert_eq!(r.u(24), 0x640033);
                    for expected in [0, 1, 0, 0] {
                        assert_eq!(r.ue(), expected);
                    }
                    assert_eq!(r.u(2), 0);
                    for expected in [0, 2, 1] {
                        assert_eq!(r.ue(), expected);
                    }
                    assert_eq!(r.bit(), 0);
                    assert_eq!(r.ue(), 0);
                    assert_eq!(r.ue(), 0);
                    assert_eq!(r.u(4), 0b1101);
                    assert_eq!(r.bit(), 1);
                    assert_eq!(r.u(8), if index < 16 { index as u32 + 1 } else { 255 });
                    if index >= 16 {
                        assert_eq!(r.u(16), width);
                        assert_eq!(r.u(16), height);
                    }
                    assert_eq!(r.bit(), 0);
                    assert_eq!(r.bit(), 1);
                    assert_eq!(r.u(5), 0b10101);
                    assert_eq!(r.u(24), 0x010101);
                    assert_eq!(r.bit(), 1);
                    assert_eq!(r.ue(), 0);
                    assert_eq!(r.ue(), 0);
                    assert_eq!(r.bit(), 1);
                    assert_eq!(r.u(32), if den % 2 == 0 { den / 2 } else { den });
                    assert_eq!(r.u(32), if den % 2 == 0 { num } else { 2 * num });
                    assert_eq!(r.bit(), 1);
                    assert_eq!(r.u(4), 0);
                }
                for nal in &au.nals {
                    stream.extend_from_slice(&[0, 0, 0, 1]);
                    stream.extend_from_slice(nal);
                    decoder.decode_nal(nal).unwrap();
                }
                decoder.end_access_unit().unwrap();
            }
            decoder.flush().unwrap();
            let pictures = decoder.take_pictures();
            assert_eq!(pictures.len(), 64);
            for picture in pictures {
                let (cb, cr) = picture.chroma();
                assert!(
                    picture
                        .luma()
                        .rows()
                        .chain(cb.rows())
                        .chain(cr.rows())
                        .flatten()
                        .all(|&sample| sample == 128)
                );
            }
            if let Some(path) = &output {
                std::fs::write(
                    path.join(format!("{num}-{den}-{width}-{height}.h264")),
                    stream,
                )
                .unwrap();
            }
        }
    }
}

#[derive(Default)]
struct Reader {
    bytes: Vec<u8>,
    at: usize,
}
impl Reader {
    fn bit(&mut self) -> u32 {
        let b = (self.bytes[self.at / 8] >> (7 - self.at % 8)) & 1;
        self.at += 1;
        u32::from(b)
    }
    fn u(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| v * 2 + self.bit())
    }
    fn ue(&mut self) -> u32 {
        let mut n = 0;
        while self.bit() == 0 {
            n += 1;
            assert!(n < 32);
        }
        (1 << n) - 1 + self.u(n)
    }
    fn vlc(&mut self, codes: impl IntoIterator<Item = (usize, u32)>) -> usize {
        let codes: Vec<_> = codes.into_iter().filter(|(_, v)| *v & 31 != 0).collect();
        let mut v = 0;
        for n in 1..=16 {
            v = v * 2 + self.bit();
            if let Some((i, _)) = codes.iter().find(|(_, c)| *c & 31 == n && *c >> 5 == v) {
                return *i;
            }
        }
        unreachable!("invalid VLC")
    }
}

fn reader(w: Bits) -> Reader {
    let nal = w.nal(0x65).unwrap();
    nal_reader(&nal)
}

fn nal_reader(nal: &[u8]) -> Reader {
    let mut bytes = Vec::new();
    let mut zeros = 0;
    for &b in nal.iter().skip(1) {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        bytes.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    Reader { bytes, at: 0 }
}

fn read_residual(r: &mut Reader, max: usize, nc: i32) -> Vec<i32> {
    let column = match nc {
        -1 => 4,
        0..=1 => 0,
        2..=3 => 1,
        4..=7 => 2,
        _ => 3,
    };
    let token = r.vlc(
        vlc::TOKENS
            .iter()
            .enumerate()
            .map(|(i, row)| (i, row[column])),
    );
    let total = token / 4;
    let trailing = token % 4;
    let mut levels = Vec::new();
    for _ in 0..trailing {
        levels.push(if r.bit() == 0 { 1 } else { -1 });
    }
    let mut suffix = u32::from(total > 10 && trailing < 3);
    for i in trailing..total {
        let mut prefix = 0;
        while r.bit() == 0 {
            prefix += 1;
            assert!(prefix <= 15);
        }
        let size = if prefix == 14 && suffix == 0 {
            4
        } else if prefix >= 15 {
            prefix - 3
        } else {
            suffix
        };
        let mut code = (prefix << suffix) + r.u(size);
        if prefix >= 15 && suffix == 0 {
            code += 15;
        }
        if i == trailing && trailing < 3 {
            code += 2;
        }
        let level = if code % 2 == 0 {
            (code as i32 + 2) / 2
        } else {
            -(code as i32 + 1) / 2
        };
        levels.push(level);
        suffix = suffix.max(1);
        if suffix < 6 && level.unsigned_abs() > 3 << (suffix - 1) {
            suffix += 1;
        }
    }
    let mut zeros = if total == 0 || total == max {
        0
    } else {
        let table = if max == 4 {
            &vlc::CHROMA_ZEROS[..]
        } else {
            &vlc::ZEROS[..]
        };
        r.vlc(table[total - 1].iter().copied().enumerate())
    };
    let mut runs = Vec::new();
    for _ in 1..total {
        let run = if zeros == 0 {
            0
        } else {
            r.vlc(vlc::RUNS[zeros.min(7) - 1].iter().copied().enumerate())
        };
        zeros -= run;
        runs.push(run);
    }
    if total > 0 {
        runs.push(zeros);
    }
    let mut result = vec![0; max];
    let mut p = 0;
    for (level, run) in levels.into_iter().zip(runs).rev() {
        p += run;
        result[p] = level;
        p += 1;
    }
    result
}

#[test]
fn every_finite_vlc_mapping_has_a_unique_prefix_and_roundtrips() {
    let mut tables: Vec<Vec<u32>> = (0..5)
        .map(|c| vlc::TOKENS.iter().map(|r| r[c]).collect())
        .collect();
    tables.extend(vlc::ZEROS.iter().map(|r| r.to_vec()));
    tables.extend(vlc::CHROMA_ZEROS.iter().map(|r| r.to_vec()));
    tables.extend(vlc::RUNS.iter().map(|r| r.to_vec()));
    assert_eq!(tables[0].iter().filter(|&&v| v != 0).count(), 62);
    assert_eq!(tables[4].iter().filter(|&&v| v != 0).count(), 14);
    for (i, row) in vlc::ZEROS.iter().enumerate() {
        assert_eq!(row.iter().filter(|&&v| v != 0).count(), 16 - i);
    }
    for (i, row) in vlc::RUNS.iter().enumerate() {
        assert_eq!(
            row.iter().filter(|&&v| v != 0).count(),
            if i == 6 { 15 } else { i + 2 }
        );
    }
    for table in tables {
        for (i, &code) in table.iter().enumerate().filter(|(_, v)| **v != 0) {
            let mut w = Bits::new(100);
            w.code(code).unwrap();
            let mut r = reader(w);
            assert_eq!(r.vlc(table.iter().copied().enumerate()), i);
            assert_eq!(r.at, code as usize & 31);
            for (j, &other) in table.iter().enumerate().filter(|(_, v)| **v != 0) {
                if i == j || code & 31 > other & 31 {
                    continue;
                }
                assert_ne!(code >> 5, (other >> 5) >> ((other & 31) - (code & 31)));
            }
        }
    }
    let mut cbp = vlc::INTRA_CBP.to_vec();
    cbp.sort();
    assert_eq!(cbp, (0..48).collect::<Vec<_>>());
    assert_eq!(&vlc::INTRA_CBP[..4], &[47, 31, 15, 0]);
}

fn scanned_block<'a>(
    scanned: &[i32],
    raster: &'a mut [i32; 16],
    dc: &'a mut [i32; 4],
) -> cavlc::Block<'a> {
    if scanned.len() == 4 {
        dc.copy_from_slice(scanned);
        return cavlc::Block::ChromaDc(dc);
    }
    let skip = 16 - scanned.len();
    for (&value, &position) in scanned.iter().zip(&transform::SCAN[skip..]) {
        raster[position] = value;
    }
    cavlc::Block::Raster {
        levels: raster,
        skip,
    }
}

#[test]
fn residuals_roundtrip_sparse_dense_signed_and_suffix_boundaries() {
    for max in [4, 15, 16] {
        for nc in if max == 4 {
            vec![-1]
        } else {
            vec![0, 1, 2, 3, 4, 7, 8, 16]
        } {
            for level in [
                -2048, -100, -25, -13, -7, -4, -3, -2, -1, 0, 1, 2, 3, 4, 7, 13, 25, 100, 2048,
            ] {
                for position in 0..max {
                    let mut levels = vec![0; max];
                    levels[position] = level;
                    for dense in [false, true] {
                        if dense {
                            for (p, v) in levels.iter_mut().enumerate() {
                                *v = if p % 3 == 0 {
                                    1
                                } else if p % 3 == 1 {
                                    -1
                                } else {
                                    level
                                };
                            }
                        }
                        let (mut raster, mut dc) = ([0; 16], [0; 4]);
                        let block = scanned_block(&levels, &mut raster, &mut dc);
                        let mut w = Bits::new(1000);
                        let total = cavlc::residual(&mut w, block, nc).unwrap();
                        let cost = cavlc::Cost::new(block).unwrap();
                        assert_eq!(cost.total, total);
                        assert_eq!(cost.bits(nc).unwrap(), w.len);
                        let bits = w.len;
                        let mut r = reader(w);
                        assert_eq!(read_residual(&mut r, max, nc), levels, "max={max} nc={nc}");
                        assert_eq!(r.at, bits);
                    }
                }
            }
        }
    }
}

#[test]
fn unrepresentable_levels_fail_without_wrapping() {
    let mut w = Bits::new(usize::MAX);
    assert_eq!(
        cavlc::residual(&mut w, cavlc::Block::ChromaDc(&[i32::MIN, 0, 0, 0]), -1),
        Err(Error::Coefficient)
    );
    assert_eq!(
        cavlc::Cost::new(cavlc::Block::ChromaDc(&[i32::MIN, 0, 0, 0])).map(|cost| cost.total),
        Err(Error::Coefficient)
    );
}

#[test]
fn bit_writer_has_checked_fields_and_emulation_prevention() {
    let mut w = Bits::new(100);
    for x in [0, 1, 2, 3, 4, 31, 32, u32::MAX] {
        w.ue(x).unwrap();
    }
    assert!(w.u(3, 8).is_err());
    assert!(w.u(65, 0).is_err());
    let mut w = Bits::new(100);
    w.u(24, 1).unwrap();
    w.u(24, 2).unwrap();
    w.u(24, 3).unwrap();
    w.u(24, 0).unwrap();
    let nal = w.nal(0x65).unwrap();
    assert!(
        nal.windows(3)
            .all(|v| v != [0, 0, 0] && v != [0, 0, 1] && v != [0, 0, 2])
    );
    assert!(nal.windows(3).any(|v| v == [0, 0, 3]));
    let mut w = Bits::new(1);
    assert_eq!(w.u(9, 0), Err(Error::Limit));
}

#[test]
fn forward_basis_and_dc_paths_have_explicit_scales() {
    for p in 0..16 {
        let mut impulse = [0; 16];
        impulse[p] = 1;
        let f = transform::forward(&impulse, &[0; 16], 0, 4).unwrap();
        assert_eq!(f.dc(), 1);
        assert_eq!(f.coefficients().iter().map(|v| v.abs()).max(), Some(4));
    }
    for qp in 10..=51 {
        for (sign, source, prediction) in [(-1, [0; 16], [255; 16]), (1, [255; 16], [0; 16])] {
            let f = transform::forward(&source, &prediction, 0, 4).unwrap();
            assert_eq!(f.dc(), sign * 4080);
            assert!(f.coefficients().iter().skip(1).all(|&v| v == 0));
            let quant = transform::Quant::of(qp).unwrap();
            let q = quant.levels(&f, false);
            assert!(q.iter().skip(1).all(|&v| v == 0));
            let mut block = prediction.to_vec();
            quant.reconstruct(&q, None, &mut block, 0, 4).unwrap();
            assert!(block.iter().all(|&v| v == block[0]));
            let (levels, dc) = transform::luma_dc([sign * 16; 16], qp).unwrap();
            assert!(levels.iter().skip(1).all(|&v| v == 0));
            assert!(dc.iter().all(|&v| v == dc[0]));
            let (levels, dc) =
                transform::chroma_dc([sign * 16; 4], transform::chroma_qp(qp)).unwrap();
            assert!(levels.iter().skip(1).all(|&v| v == 0));
            assert!(dc.iter().all(|&v| v == dc[0]));
        }
    }
    for (qp, expected) in [(29, 29), (30, 29), (31, 30), (34, 32), (39, 35), (51, 39)] {
        assert_eq!(transform::chroma_qp(qp), expected);
    }
}

#[test]
fn checked_views_and_sequence_bounds_reject_before_allocation() {
    assert!(Plane::new(&[], usize::MAX, 16, usize::MAX).is_err());
    assert!(Plane::new(&[0; 16], 3, 4, 4).is_err());
    assert!(Plane::new(&[0; 15], 4, 4, 4).is_err());
    assert!(Plane::new(&[0; 19], 5, 4, 4).is_ok());
    for (w, h, q) in [
        (15, 16, 26),
        (16, 17, 26),
        (1922, 16, 26),
        (16, 1082, 26),
        (16, 16, 9),
        (16, 16, 52),
    ] {
        assert!(Encoder::new(settings(w, h, q), Limits::default()).is_err());
    }
    assert!(Encoder::new(settings(1920, 1080, 26), Limits::default()).is_ok());
    assert!(
        Encoder::new(
            settings(16, 16, 26),
            Limits {
                coded_pixels: 255,
                ..Limits::default()
            }
        )
        .is_err()
    );
}

#[test]
fn late_failure_preserves_the_sequence_and_next_idr_identity() {
    let data = [128; 256];
    let chroma = [128; 64];
    let picture = Picture {
        y: Plane::new(&data, 16, 16, 16).unwrap(),
        cb: Plane::new(&chroma, 8, 8, 8).unwrap(),
        cr: Plane::new(&chroma, 8, 8, 8).unwrap(),
    };
    let mut reference = Encoder::new(settings(16, 16, 26), Limits::default()).unwrap();
    let first = reference.encode_one(picture).unwrap();
    let mut encoder = Encoder::new(
        settings(16, 16, 26),
        Limits {
            total_bytes: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(encoder.encode_one(picture).unwrap_err(), Error::Limit);
    encoder.limits.total_bytes = 1_000_000;
    assert_eq!(encoder.encode_one(picture).unwrap().nals, first.nals);
    assert_eq!(
        encoder.encode_one(picture).unwrap().nals,
        reference.encode_one(picture).unwrap().nals
    );
    encoder.limits.frames = 2;
    assert_eq!(encoder.encode_one(picture).unwrap_err(), Error::Limit);
}

#[test]
fn unspecified_primaries_cannot_signal_derived_colour_matrices() {
    for matrix in [12, 13] {
        let mut s = settings(16, 16, 26);
        s.colour.primaries = 2;
        s.colour.matrix = matrix;
        assert!(matches!(
            Encoder::new(s, Limits::default()),
            Err(Error::Settings)
        ));
        s.colour.primaries = 1;
        assert!(Encoder::new(s, Limits::default()).is_ok());
    }
}

fn dense_bytes() -> [u8; 384] {
    let mut state = 17u32;
    let mut bytes = [0u8; 384];
    for value in &mut bytes {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *value = state as u8;
    }
    bytes
}

#[test]
fn a_small_textured_picture_uses_the_level_ceiling_not_a_raw_size_fraction() {
    let bytes = dense_bytes();
    let picture = Picture {
        y: Plane::new(&bytes[..256], 16, 16, 16).unwrap(),
        cb: Plane::new(&bytes[256..320], 8, 8, 8).unwrap(),
        cr: Plane::new(&bytes[320..], 8, 8, 8).unwrap(),
    };
    let mut encoder = Encoder::new(settings(16, 16, 16), Limits::default()).unwrap();
    let au = encoder.encode_one(picture).unwrap();
    assert!(au.nals.iter().map(Vec::len).sum::<usize>() > 192);
    let mut limited = Encoder::new(
        settings(16, 16, 16),
        Limits {
            access_unit_bytes: 192,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(limited.encode_one(picture).unwrap_err(), Error::Limit);
}

#[test]
fn every_access_unit_byte_cap_below_the_coded_size_is_a_prompt_refusal() {
    let mut bytes = [0u8; 384];
    let mut state = 42u32;
    for byte in &mut bytes {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    let picture = Picture {
        y: Plane::new(&bytes[..256], 16, 16, 16).unwrap(),
        cb: Plane::new(&bytes[256..320], 8, 8, 8).unwrap(),
        cr: Plane::new(&bytes[320..], 8, 8, 8).unwrap(),
    };
    for gop in [Gop::AllIntra, Gop::Fixed { idr_interval: 250 }] {
        let size = |cap| {
            let limits = Limits {
                access_unit_bytes: cap,
                ..Limits::default()
            };
            let mut s = settings(16, 16, 28);
            s.gop = gop;
            let mut encoder = Encoder::with_threads(s, limits, 1).unwrap();
            encoder
                .encode_one(picture)
                .map(|au| au.nals.iter().map(Vec::len).sum::<usize>())
        };
        let total = size(Limits::default().access_unit_bytes).unwrap();
        let least = size(total - 1).unwrap();
        assert!(least < total);
        for cap in 1..total + 8 {
            let start = std::time::Instant::now();
            let result = size(cap);
            assert!(
                start.elapsed() < std::time::Duration::from_secs(1),
                "cap {cap}"
            );
            if gop != Gop::AllIntra && (least.saturating_sub(12)..least).contains(&cap) {
                // Coded without the transform's parameter sets, it would fit.
                assert!(result.is_ok_and(|size| size <= cap), "cap {cap}");
                continue;
            }
            assert_eq!(
                result,
                if cap < least {
                    Err(Error::Limit)
                } else if cap < total {
                    Ok(least)
                } else {
                    Ok(total)
                },
                "{gop:?}, cap {cap}"
            );
        }
    }
}

/// Noise `spread` 1/128 of full range wide around mid-grey. With a spread of
/// 96, 32x32 macroblocks fit clause A.3.1's limit at QP 14 only when intra
/// bits weigh more than the rate weight.
fn noisy_bytes(width: usize, height: usize, spread: i32) -> Vec<u8> {
    let mut state = 19u32;
    (0..width * height * 3 / 2)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (128 + ((state & 255) as i32 - 128) * spread / 128) as u8
        })
        .collect()
}

#[test]
fn an_i_picture_too_dense_for_its_finer_qp_is_coded_as_in_an_all_intra_sequence() {
    let noisy = noisy_bytes(32, 32, 96);
    let dense = dense_bytes();
    let mut fallen_back = 0;
    for (raw, size) in [(&noisy[..], 32), (&dense[..], 16)] {
        for qp in 10..=24 {
            let [intra, predicted] = [Gop::AllIntra, Gop::Fixed { idr_interval: 250 }].map(|gop| {
                let mut s = settings(size, size, qp);
                s.gop = gop;
                Encoder::new(s, Limits::default())
                    .unwrap()
                    .encode_one(raw_picture(raw, size, size))
                    .map(|unit| unit.reconstruction)
            });
            assert_eq!(predicted.is_ok(), intra.is_ok(), "{size}, QP {qp}");
            assert!(predicted.is_ok() || size == 16 || qp < 14, "QP {qp}");
            fallen_back += usize::from(predicted.is_ok() && predicted == intra);
        }
    }
    assert!(fallen_back > 0);
}

#[test]
fn dense_low_qp_content_is_refused_without_advancing_sequence_state() {
    let bytes = dense_bytes();
    let dense = Picture {
        y: Plane::new(&bytes[..256], 16, 16, 16).unwrap(),
        cb: Plane::new(&bytes[256..320], 8, 8, 8).unwrap(),
        cr: Plane::new(&bytes[320..], 8, 8, 8).unwrap(),
    };
    let flat = [128; 384];
    let picture = Picture {
        y: Plane::new(&flat[..256], 16, 16, 16).unwrap(),
        cb: Plane::new(&flat[256..320], 8, 8, 8).unwrap(),
        cr: Plane::new(&flat[320..], 8, 8, 8).unwrap(),
    };
    let mut encoder = Encoder::new(settings(16, 16, 10), Limits::default()).unwrap();
    let mut reference = Encoder::new(settings(16, 16, 10), Limits::default()).unwrap();
    assert_eq!(
        encoder.encode_one(dense).unwrap_err(),
        Error::MacroblockLimit
    );
    let first = encoder.encode_one(picture).unwrap();
    let expected = reference.encode_one(picture).unwrap();
    assert_eq!(first.nals, expected.nals);
    assert_eq!(first.reconstruction, expected.reconstruction);
    let expected = reference.encode_one(picture).unwrap();
    encoder.limits.frames = 2;
    encoder.limits.total_bytes = first
        .nals
        .iter()
        .chain(&expected.nals)
        .map(Vec::len)
        .sum::<usize>() as u64;
    assert_eq!(
        encoder.encode_one(dense).unwrap_err(),
        Error::MacroblockLimit
    );
    let second = encoder.encode_one(picture).unwrap();
    assert_eq!(second.nals, expected.nals);
    assert_eq!(second.reconstruction, expected.reconstruction);
    assert_eq!(encoder.encode_one(picture).unwrap_err(), Error::Limit);
}

#[test]
fn enabled_filter_reconstructs_the_complete_picture_before_cropping() {
    let (width, height) = (18, 22);
    let y: Vec<_> = (0..width * height)
        .map(|p| 16 + ((p % width * 3 + p / width * 5) % 220) as u8)
        .collect();
    let cb: Vec<_> = (0..width * height / 4)
        .map(|p| 32 + (p % 97) as u8)
        .collect();
    let cr: Vec<_> = (0..width * height / 4)
        .map(|p| 180 - (p % 83) as u8)
        .collect();
    let picture = Picture {
        y: Plane::new(&y, width, width, height).unwrap(),
        cb: Plane::new(&cb, width / 2, width / 2, height / 2).unwrap(),
        cr: Plane::new(&cr, width / 2, width / 2, height / 2).unwrap(),
    };
    let mut s = settings(width, height, 28);
    let original = Encoder::new(s, Limits::default())
        .unwrap()
        .encode_one(picture)
        .unwrap();
    s.deblocking = Deblocking::Enabled;
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    let mut expected = Vec::new();
    for _ in 0..2 {
        let au = encoder.encode_one(picture).unwrap();
        assert_ne!(au.reconstruction, original.reconstruction);
        expected.push(au.reconstruction);
        for nal in &au.nals {
            decoder.decode_nal(nal).unwrap();
        }
        decoder.end_access_unit().unwrap();
    }
    decoder.flush().unwrap();
    let pictures = decoder.take_pictures();
    assert_eq!(pictures.len(), expected.len());
    for (picture, expected) in pictures.iter().zip(expected) {
        let (cb, cr) = picture.chroma();
        let actual: Vec<_> = picture
            .luma()
            .rows()
            .chain(cb.rows())
            .chain(cr.rows())
            .flatten()
            .copied()
            .collect();
        assert_eq!(actual, expected);
    }
    assert!(decoder.warnings().is_empty());
    assert_eq!(decoder.warnings_dropped(), 0);
}

#[test]
fn fixed_gop_reconstructs_every_cropped_picture_and_rejects_zero_interval() {
    let (width, height) = (18, 18);
    let mut s = settings(width, height, 34);
    s.gop = Gop::Fixed { idr_interval: 0 };
    assert!(matches!(
        Encoder::new(s, Limits::default()),
        Err(Error::Settings)
    ));
    s.gop = Gop::Fixed { idr_interval: 2 };
    s.deblocking = Deblocking::Enabled;
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    let mut expected = std::collections::VecDeque::new();
    let mut count = 0;
    for f in 0..3 {
        let y: Vec<_> = (0..width * height)
            .map(|p| 32 + ((p % width + f) * 3 + p / width * 5) as u8)
            .collect();
        let cb: Vec<_> = (0..width * height / 4)
            .map(|p| 64 + ((p % 9 + f) * 7 + p / 9 * 3) as u8)
            .collect();
        let cr: Vec<_> = (0..width * height / 4)
            .map(|p| 180 - ((p % 9 + f) * 3 + p / 9 * 5) as u8)
            .collect();
        let au = encoder
            .encode_one(Picture {
                y: Plane::new(&y, width, width, height).unwrap(),
                cb: Plane::new(&cb, width / 2, width / 2, height / 2).unwrap(),
                cr: Plane::new(&cr, width / 2, width / 2, height / 2).unwrap(),
            })
            .unwrap();
        assert_eq!(au.nals.last().unwrap()[0], if f == 1 { 0x61 } else { 0x65 });
        expected.push_back(au.reconstruction);
        for nal in &au.nals {
            decoder.decode_nal(nal).unwrap();
        }
        decoder.end_access_unit().unwrap();
        for picture in decoder.take_pictures() {
            let (cb, cr) = picture.chroma();
            let samples: Vec<_> = picture
                .luma()
                .rows()
                .chain(cb.rows())
                .chain(cr.rows())
                .flatten()
                .copied()
                .collect();
            assert_eq!(samples, expected.pop_front().unwrap());
            count += 1;
        }
    }
    decoder.flush().unwrap();
    for picture in decoder.take_pictures() {
        let (cb, cr) = picture.chroma();
        let samples: Vec<_> = picture
            .luma()
            .rows()
            .chain(cb.rows())
            .chain(cr.rows())
            .flatten()
            .copied()
            .collect();
        assert_eq!(samples, expected.pop_front().unwrap());
        count += 1;
    }
    assert_eq!(count, 3);
    assert!(expected.is_empty());
    assert!(decoder.warnings().is_empty());
    assert_eq!(decoder.warnings_dropped(), 0);
}

#[test]
fn p_failure_retains_reference_identity_and_frame_number() {
    p_only();
    let mut s = settings(16, 16, 34);
    s.gop = Gop::Fixed { idr_interval: 3 };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let y = [104; 256];
    let cb = [92; 64];
    let cr = [156; 64];
    let picture = Picture {
        y: Plane::new(&y, 16, 16, 16).unwrap(),
        cb: Plane::new(&cb, 8, 8, 8).unwrap(),
        cr: Plane::new(&cr, 8, 8, 8).unwrap(),
    };
    let mut reference = Encoder::new(s, Limits::default()).unwrap();
    assert_eq!(
        encoder.encode_one(picture).unwrap().nals,
        reference.encode_one(picture).unwrap().nals
    );
    encoder.limits.total_bytes = 1;
    assert_eq!(encoder.encode_one(picture).unwrap_err(), Error::Limit);
    encoder.limits.total_bytes = Limits::default().total_bytes;
    let retried = encoder.encode_one(picture).unwrap();
    let fresh = reference.encode_one(picture).unwrap();
    assert_eq!(retried.nals, fresh.nals);
    assert_eq!(retried.reconstruction, fresh.reconstruction);
    assert_eq!(
        encoder.encode_one(picture).unwrap().nals,
        reference.encode_one(picture).unwrap().nals
    );
    assert_eq!(
        encoder.encode_one(picture).unwrap().nals,
        reference.encode_one(picture).unwrap().nals
    );
    assert!(api::zeros::<u8>(usize::MAX).is_err());
}

#[test]
fn references_are_kept_only_for_a_following_p_picture() {
    p_only();
    let y = [104; 256];
    let cb = [92; 64];
    let cr = [156; 64];
    let picture = Picture {
        y: Plane::new(&y, 16, 16, 16).unwrap(),
        cb: Plane::new(&cb, 8, 8, 8).unwrap(),
        cr: Plane::new(&cr, 8, 8, 8).unwrap(),
    };
    for (gop, frames, kept) in [
        (
            Gop::Fixed { idr_interval: 3 },
            7,
            [true, true, false, true, true, false, false],
        ),
        (
            Gop::Fixed { idr_interval: 2 },
            4,
            [true, false, true, false, false, false, false],
        ),
        (Gop::AllIntra, 3, [false; 7]),
    ] {
        let mut s = settings(16, 16, 34);
        s.gop = gop;
        let limits = Limits {
            frames,
            ..Limits::default()
        };
        let mut encoder = Encoder::with_threads(s, limits, 1).unwrap();
        for kept in kept.iter().take(frames as usize) {
            encoder.encode_one(picture).unwrap();
            assert_eq!(encoder.reference.is_some(), *kept);
        }
        assert_eq!(encoder.encode_one(picture).unwrap_err(), Error::Limit);
    }
}

#[test]
fn refused_decision_storage_fails_without_advancing_sequence_state() {
    p_only();
    let (width, height) = (64, 48);
    let mut s = settings(width, height, 30);
    s.gop = Gop::Fixed { idr_interval: 3 };
    let mut encoder = Encoder::with_threads(s, Limits::default(), 1).unwrap();
    let mut reference = Encoder::with_threads(s, Limits::default(), 1).unwrap();
    for frame in 0..4 {
        let raw: Vec<_> = (0..width * height * 3 / 2)
            .map(|p| (70 + (p % width * 5 + p / width * 3 + frame * 11) % 89) as u8)
            .collect();
        let picture = raw_picture(&raw, width, height);
        let motion = encoder.previous_motion.clone();
        SLOT_RESERVE_REFUSED.set(true);
        let refused = encoder.encode_one(picture);
        SLOT_RESERVE_REFUSED.set(false);
        assert_eq!(refused.unwrap_err(), Error::Allocation);
        assert_eq!(encoder.previous_motion, motion);
        let retried = encoder.encode_one(picture).unwrap();
        let fresh = reference.encode_one(picture).unwrap();
        assert_eq!(retried.nals, fresh.nals);
        assert_eq!(retried.reconstruction, fresh.reconstruction);
        assert_eq!(encoder.previous_motion, reference.previous_motion);
    }
}

#[test]
fn refused_motion_field_reservation_fails_without_advancing_sequence_state() {
    p_only();
    let mut s = settings(16, 16, 34);
    s.gop = Gop::Fixed { idr_interval: 3 };
    let y = [104; 256];
    let cb = [92; 64];
    let cr = [156; 64];
    let picture = Picture {
        y: Plane::new(&y, 16, 16, 16).unwrap(),
        cb: Plane::new(&cb, 8, 8, 8).unwrap(),
        cr: Plane::new(&cr, 8, 8, 8).unwrap(),
    };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let mut reference = Encoder::new(s, Limits::default()).unwrap();
    for _ in 0..4 {
        let motion = encoder.previous_motion.clone();
        MOTION_RESERVE_REFUSED.set(true);
        let refused = encoder.encode_one(picture);
        MOTION_RESERVE_REFUSED.set(false);
        assert_eq!(refused.unwrap_err(), Error::Allocation);
        assert_eq!(encoder.previous_motion, motion);
        let retried = encoder.encode_one(picture).unwrap();
        let fresh = reference.encode_one(picture).unwrap();
        assert_eq!(retried.nals, fresh.nals);
        assert_eq!(retried.reconstruction, fresh.reconstruction);
        assert_eq!(encoder.previous_motion, reference.previous_motion);
    }
}

#[test]
fn complete_skip_sequence_wraps_frame_numbers_then_resets_at_idr() {
    p_only();
    let mut s = settings(16, 16, 34);
    s.gop = Gop::Fixed { idr_interval: 17 };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    let y = [128; 256];
    let c = [128; 64];
    let picture = Picture {
        y: Plane::new(&y, 16, 16, 16).unwrap(),
        cb: Plane::new(&c, 8, 8, 8).unwrap(),
        cr: Plane::new(&c, 8, 8, 8).unwrap(),
    };
    let mut expected = std::collections::VecDeque::new();
    let mut parameters = None;
    let mut count = 0;
    for f in 0..19 {
        let au = encoder.encode_one(picture).unwrap();
        let idr = f % 17 == 0;
        let mut reader = nal_reader(au.nals.last().unwrap());
        assert_eq!(reader.ue(), 0);
        assert_eq!(reader.ue(), if idr { 7 } else { 5 });
        assert_eq!(reader.ue(), 0);
        assert_eq!(reader.u(4), if idr { 0 } else { f % 17 % 16 });
        if idr {
            assert_eq!(reader.ue(), f / 17 % 2);
            assert_eq!(reader.u(2), 0);
        } else {
            assert_eq!(reader.u(3), 0);
            assert_eq!(reader.ue(), 0);
        }
        assert_eq!(reader.ue(), if idr { 9 } else { 15 });
        assert_eq!(reader.ue(), 1);
        while reader.at % 8 != 0 {
            assert_eq!(reader.bit(), 1);
        }
        if !idr {
            assert_eq!(&reader.bytes[reader.at / 8..], [0xcc, 0x80]);
        }
        assert_eq!(au.nals.len(), if idr { 6 } else { 1 });
        if idr {
            let sets = au.nals[..5].to_vec();
            if let Some(previous) = &parameters {
                assert_eq!(&sets, previous);
            } else {
                parameters = Some(sets);
            }
        }
        assert_eq!(au.reconstruction, [128; 384]);
        expected.push_back(au.reconstruction);
        for nal in &au.nals {
            decoder.decode_nal(nal).unwrap();
        }
        decoder.end_access_unit().unwrap();
        for picture in decoder.take_pictures() {
            let (cb, cr) = picture.chroma();
            let actual: Vec<_> = picture
                .luma()
                .rows()
                .chain(cb.rows())
                .chain(cr.rows())
                .flatten()
                .copied()
                .collect();
            assert_eq!(actual, expected.pop_front().unwrap());
            count += 1;
        }
    }
    decoder.flush().unwrap();
    for picture in decoder.take_pictures() {
        let (cb, cr) = picture.chroma();
        let actual: Vec<_> = picture
            .luma()
            .rows()
            .chain(cb.rows())
            .chain(cr.rows())
            .flatten()
            .copied()
            .collect();
        assert_eq!(actual, expected.pop_front().unwrap());
        count += 1;
    }
    assert_eq!(count, 19);
    assert!(expected.is_empty());
    assert!(decoder.warnings().is_empty());
    assert_eq!(decoder.warnings_dropped(), 0);
}

#[test]
fn disabled_all_intra_bytes_preserve_the_original_synthetic_stream() {
    let expected = concat!(
        "00000001674d4033da7a6a020203e0000003002000000790800000000168ee3e800000000168538fa000000001658884",
        "22bb2d47dd93b37ca2063e10cf2db2d3dcc69120af311dd27b76a45622226bb9e95e771ea356b88a236700000001674d",
        "4033da7a6a020203e0000003002000000790800000000168ee3e800000000168538fa00000000165888208bfbb1460b3",
        "80f3e1d315ab87e4a0dde386dce7cd037c0d8143b7063581fcd373d2bcee3d46ad711446ce00000001674d4033da7a6a",
        "020203e0000003002000000790800000000168ee3e800000000168538fa00000000165888422bb11d154b0671885fba1",
        "feb9e27ab3f80e628efbb1e1f4c0ba85216e267554af3b8f51ab5c4511b380",
    );
    for gop in [Gop::AllIntra, Gop::Fixed { idr_interval: 1 }] {
        let mut s = settings(16, 16, 28);
        s.gop = gop;
        let mut encoder = Encoder::new(s, Limits::default()).unwrap();
        let mut output = Vec::new();
        for f in 0..3 {
            let y: Vec<_> = (0..256)
                .map(|p| (16 + ((p % 16 + f) * 7 + p / 16 * 5) % 220) as u8)
                .collect();
            let cb: Vec<_> = (0..64)
                .map(|p| (32 + (p % 8 * 9 + p / 8 * 7 + f) % 180) as u8)
                .collect();
            let cr: Vec<_> = (0..64)
                .map(|p| (180 - (p % 8 * 3 + p / 8 * 11 + f) % 140) as u8)
                .collect();
            let au = encoder
                .encode_one(Picture {
                    y: Plane::new(&y, 16, 16, 16).unwrap(),
                    cb: Plane::new(&cb, 8, 8, 8).unwrap(),
                    cr: Plane::new(&cr, 8, 8, 8).unwrap(),
                })
                .unwrap();
            assert!(
                encoder.reference.is_none(),
                "{gop:?} retains no coded reference"
            );
            for nal in au.nals {
                output.extend([0, 0, 0, 1]);
                output.extend(nal);
            }
        }
        let actual: String = output.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(actual, expected);
    }
}

fn xorshift(seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..384)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn encode_16x16(encoder: &mut Encoder, raw: &[u8]) -> Result<String> {
    let (y, uv) = raw.split_at(256);
    let (cb, cr) = uv.split_at(64);
    let au = encoder.encode_one(Picture {
        y: Plane::new(y, 16, 16, 16).unwrap(),
        cb: Plane::new(cb, 8, 8, 8).unwrap(),
        cr: Plane::new(cr, 8, 8, 8).unwrap(),
    })?;
    Ok(au
        .nals
        .iter()
        .flat_map(|nal| [0, 0, 0, 1].iter().chain(nal))
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[test]
fn idr_shortlist_falls_back_to_every_candidate_when_none_is_admitted() {
    for (seed, qp) in [(5, 16), (18, 16), (20, 16), (10, 15)] {
        let mut encoder = Encoder::new(settings(16, 16, qp), Limits::default()).unwrap();
        let r = encode_16x16(&mut encoder, &xorshift(seed));
        assert!(r.is_ok(), "{seed} {qp} {:?}", r.err());
    }
}

#[test]
fn p_intra_fallback_keeps_every_candidate() {
    p_only();
    main_profile();
    let mut s = settings(16, 16, 16);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    encode_16x16(&mut encoder, &[128; 384]).unwrap();
    let p = encode_16x16(&mut encoder, &xorshift(1)).unwrap();
    let expected = concat!(
        "000000016199080aa9af5776427ecc",
        "bc00102e38086027f305eb27a727e6af780c040d54204d355ae7e13546d4ff78000203600e4142da10d18ed248ae6534",
        "780025e80200e1c960fe279d3ce07be0c05d58009783266dcdbc6749d28d7c000100500e90210e0c1eb38f8be3708a1f",
        "0000401014c805e4f695b15aaa0551d7e043921e7760cd7941c9becda21d780002014183af309a2bbb41e3cb275079e0",
        "4380b613eed0e320d9021361c75f004041e623ad85d2f923589a252bf08101340c69d2c2c3723e6755f69e0040a00358",
        "fc976f7d099fe6a9e21f032800124180ce7e44b749bbc5cf9e01000aa123293fc59942787592628f0000c10014a36b0c",
        "12ca4971af92a5e02000101180800808000406810732001600020120382edb094dbcb231dca287fdc2006100a15ddad0",
        "b22c2974835e0020e18e3681bb3c0da036f53b4e20001004000101200b0712f9954c3d838a9000038102800080212442",
        "f120e10e34d3159a00008028a002c660e5ae7756a2ecb67b80031c012d85153e75b498d199927d02002034e7f5699c28",
        "7db441d680",
    );
    assert_eq!(p, expected);
}

#[test]
fn thread_counts_preserve_streams_reconstruction_and_sequence_rollback() {
    for (width, height) in [(16, 80), (18, 34), (32, 48), (80, 66), (96, 96)] {
        for qp in [22, 37] {
            for deblocking in [Deblocking::Disabled, Deblocking::Enabled] {
                let mut settings = settings(width, height, qp);
                settings.deblocking = deblocking;
                settings.gop = Gop::Fixed { idr_interval: 3 };
                let mut encoders: Vec<_> = [1, 2, 3, 8]
                    .into_iter()
                    .map(|threads| {
                        Encoder::with_threads(settings, Limits::default(), threads).unwrap()
                    })
                    .collect();
                let mut control = Encoder::with_threads(settings, Limits::default(), 1).unwrap();
                assert!(Encoder::with_threads(settings, Limits::default(), 0).is_err());
                for frame in 0..5 {
                    let mut seed = 0x81f259a3u32 + frame;
                    let raw: Vec<_> = (0..width * height * 3 / 2)
                        .map(|p| {
                            seed ^= seed << 13;
                            seed ^= seed >> 17;
                            seed ^= seed << 5;
                            (80 + (p + frame as usize * 3) % 64 + (seed as usize % 16)) as u8
                        })
                        .collect();
                    let (y, uv) = raw.split_at(width * height);
                    let (cb, cr) = uv.split_at(width * height / 4);
                    let picture = Picture {
                        y: Plane::new(y, width, width, height).unwrap(),
                        cb: Plane::new(cb, width / 2, width / 2, height / 2).unwrap(),
                        cr: Plane::new(cr, width / 2, width / 2, height / 2).unwrap(),
                    };
                    let expected = control.encode(picture).unwrap();
                    for encoder in &mut encoders {
                        let motion = encoder.previous_motion.clone();
                        let old = encoder.limits.access_unit_bytes;
                        encoder.limits.access_unit_bytes = 1;
                        let first = encoder.encode(picture);
                        encoder.limits.access_unit_bytes = old;
                        let units = match first {
                            Ok(units) => {
                                assert!(units.is_empty() && expected.is_empty());
                                units
                            }
                            Err(error) => {
                                assert_eq!(error, Error::Limit);
                                let old = encoder.limits.total_bytes;
                                encoder.limits.total_bytes = 0;
                                assert!(matches!(encoder.encode(picture), Err(Error::Limit)));
                                assert_eq!(encoder.previous_motion, motion);
                                encoder.limits.total_bytes = old;
                                encoder.encode(picture).unwrap()
                            }
                        };
                        assert_eq!(units.len(), expected.len());
                        for (unit, expected) in units.iter().zip(&expected) {
                            assert_eq!(unit.nals, expected.nals);
                            assert_eq!(unit.reconstruction, expected.reconstruction);
                            assert_eq!(unit.presentation, expected.presentation);
                        }
                    }
                    let motion = &control.previous_motion;
                    assert_eq!(motion.len(), width.div_ceil(16) * height.div_ceil(16));
                    if frame % 3 == 0 {
                        assert!(motion.iter().all(|mb| mb.intra));
                    }
                    for encoder in &encoders {
                        assert_eq!(&encoder.previous_motion, motion);
                    }
                }
                let expected = control.finish().unwrap();
                for encoder in &mut encoders {
                    let units = encoder.finish().unwrap();
                    assert_eq!(units.len(), expected.len());
                    for (unit, expected) in units.iter().zip(&expected) {
                        assert_eq!(unit.nals, expected.nals);
                        assert_eq!(unit.reconstruction, expected.reconstruction);
                    }
                }
            }
        }
    }
}

fn xorshift_bytes(mut state: u32) -> impl Iterator<Item = u8> {
    std::iter::repeat_with(move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state >> 24) as u8
    })
}

fn slice_qp(nal: &[u8]) -> u8 {
    let mut r = nal_reader(nal);
    r.ue();
    r.ue();
    r.ue();
    r.u(4);
    if nal[0] == 0x65 {
        r.ue();
        r.u(2);
    } else {
        r.u(3);
        r.ue();
    }
    let code = r.ue();
    let delta = if code % 2 == 0 {
        -(code as i32 / 2)
    } else {
        (code as i32 + 1) / 2
    };
    (26 + delta) as u8
}

fn raw_picture(raw: &[u8], width: usize, height: usize) -> Picture<'_> {
    let (y, uv) = raw.split_at(width * height);
    let (cb, cr) = uv.split_at(width * height / 4);
    Picture {
        y: Plane::new(y, width, width, height).unwrap(),
        cb: Plane::new(cb, width / 2, width / 2, height / 2).unwrap(),
        cr: Plane::new(cr, width / 2, width / 2, height / 2).unwrap(),
    }
}

#[test]
fn rate_modes_validate_quality_at_the_boundary() {
    assert_eq!(RateMode::default(), RateMode::FixedQp(26));
    for value in 0..=255 {
        for mode in [RateMode::FixedQp(value), RateMode::Crf(value)] {
            let mut s = settings(16, 16, 26);
            s.rate_mode = mode;
            let result = Encoder::with_threads(s, Limits::default(), 1);
            if (10..=51).contains(&value) {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(Error::Settings)));
            }
        }
    }
}

#[test]
fn crf_activity_bands_offsets_clamps_and_quality_order() {
    for (amplitude, correction) in [
        (0, -1),
        (7, -1),
        (8, 0),
        (11, 0),
        (12, 1),
        (23, 1),
        (24, 2),
        (47, 2),
        (48, 2),
        (127, 2),
    ] {
        let mut raw = vec![0; 19 * 18 - 1];
        for y in 0..18 {
            for x in 0..18 {
                raw[y * 19 + x] = if x % 2 == 0 {
                    128 - amplitude
                } else {
                    128 + amplitude
                };
            }
        }
        let plane = Plane::new(&raw, 19, 18, 18).unwrap();
        let activity = Some(crate::rate::activity(plane).unwrap());
        for idr in [false, true] {
            let mut previous = 0;
            for crf in 10..=51 {
                let qp = crate::rate::picture_qp(RateMode::Crf(crf), activity, idr, 0).unwrap();
                let expected =
                    (i16::from(crf) + (correction - i16::from(idr)).max(-1)).clamp(10, 51) as u8;
                assert_eq!(qp, expected);
                assert!(qp >= previous);
                previous = qp;
                assert_eq!(
                    crate::rate::picture_qp(RateMode::FixedQp(crf), None, idr, 0).unwrap(),
                    crf
                );
            }
        }
    }
}

#[test]
fn crf_activity_matches_the_sample_by_sample_definition() {
    fn defined(luma: Plane<'_>) -> u64 {
        let mut sad = 0;
        for top in (0..luma.height).step_by(8) {
            for left in (0..luma.width).step_by(8) {
                let mut block = Vec::new();
                for y in top..(top + 8).min(luma.height) {
                    for x in left..(left + 8).min(luma.width) {
                        block.push(u64::from(luma.sample(x, y).unwrap()));
                    }
                }
                let mean = block.iter().sum::<u64>() / block.len() as u64;
                sad += block.iter().map(|s| s.abs_diff(mean)).sum::<u64>();
            }
        }
        sad / (luma.width * luma.height) as u64
    }
    let mut seed = 1u32;
    let mut seen = std::collections::BTreeSet::new();
    for (width, height) in [
        (1, 1),
        (7, 9),
        (8, 8),
        (9, 7),
        (16, 16),
        (18, 18),
        (23, 40),
        (64, 15),
        (130, 34),
        (256, 8),
        (300, 17),
        (531, 24),
    ] {
        for padding in [0, 1, 13] {
            let stride = width + padding;
            for swing in [0u32, 1, 12, 24, 60, 100, 255] {
                for cell in [1, 3, 8] {
                    let levels: Vec<u8> = (0..stride * height)
                        .map(|_| {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            ((seed >> 16) % (swing + 1) + (255 - swing) / 2) as u8
                        })
                        .collect();
                    let mut raw: Vec<u8> = (0..stride * height)
                        .map(|at| levels[at / stride / cell * stride + at % stride / cell])
                        .collect();
                    for (at, sample) in raw.iter_mut().enumerate() {
                        if at % stride >= width {
                            *sample = if at % 2 == 0 { 0 } else { 255 };
                        }
                    }
                    raw.truncate((height - 1) * stride + width);
                    let luma = Plane::new(&raw, stride, width, height).unwrap();
                    let activity = crate::rate::activity(luma).unwrap();
                    assert_eq!(
                        activity,
                        defined(luma),
                        "{width}x{height}, stride {stride}, swing {swing}, cell {cell}"
                    );
                    seen.insert(activity);
                }
            }
        }
    }
    assert!(
        seen.contains(&0) && seen.iter().any(|&a| a > 60),
        "{seen:?}"
    );
}

#[test]
fn leaving_the_reconstruction_out_keeps_the_stream() {
    let (width, height) = (64, 48);
    let mut s = settings(width, height, 26);
    s.gop = Gop::Fixed { idr_interval: 24 };
    s.deblocking = Deblocking::Enabled;
    for threads in [1, 3] {
        let mut whole = Encoder::with_threads(s, Limits::default(), threads).unwrap();
        let mut bare = Encoder::with_threads(s, Limits::default(), threads)
            .unwrap()
            .without_reconstruction();
        let mut order = Vec::new();
        let mut check = |whole: Vec<AccessUnit>, bare: Vec<AccessUnit>| {
            assert_eq!(whole.len(), bare.len());
            for (whole, bare) in whole.iter().zip(&bare) {
                assert_eq!(whole.nals, bare.nals);
                assert_eq!(whole.presentation, bare.presentation);
                assert_eq!(whole.reconstruction.len(), width * height * 3 / 2);
                assert!(bare.reconstruction.is_empty());
                order.push(whole.presentation);
            }
        };
        for frame in 0..40 {
            let light = if matches!(frame, 8 | 13 | 18) { 70 } else { 0 };
            let raw: Vec<u8> = (0..width * height * 3 / 2)
                .map(|at| ((at % width + frame) / 4 * 23 + at / width / 4 * 41) % 160 + light)
                .map(|sample| sample as u8)
                .collect();
            let picture = raw_picture(&raw, width, height);
            check(
                whole.encode(picture).unwrap(),
                bare.encode(picture).unwrap(),
            );
        }
        check(whole.finish().unwrap(), bare.finish().unwrap());
        assert_eq!(order.len(), 40);
        assert!(!order.is_sorted(), "B pictures were coded");
    }
}

/// The QP of a CABAC slice of a sequence with B pictures and no flashes.
fn cabac_slice_qp(nal: &[u8]) -> u8 {
    let (idr, reference) = (nal[0] & 31 == 5, nal[0] >> 5 != 0);
    let mut r = nal_reader(nal);
    r.ue();
    let b = r.ue() == 6;
    assert_eq!(r.ue(), 0, "a CABAC picture parameter set");
    r.u(4);
    if idr {
        r.ue();
    }
    r.u(crate::syntax::POC_LSB_BITS);
    if b {
        r.u(1);
    }
    if idr {
        r.u(2);
    } else {
        if r.u(1) == 1 {
            r.ue();
            if b {
                r.ue();
            }
        }
        for _ in 0..if b { 2 } else { 1 } {
            if r.u(1) == 1 {
                while r.ue() != 3 {
                    r.ue();
                }
            }
        }
        if reference && r.u(1) == 1 {
            while r.ue() != 0 {
                r.ue();
            }
        }
        r.ue();
    }
    let code = r.ue() as i32;
    let delta = (code + 1) / 2 * if code % 2 == 0 { -1 } else { 1 };
    (26 + delta) as u8
}

#[test]
fn each_picture_of_a_crf_run_takes_the_qp_of_its_own_activity() {
    let (width, height) = (64, 48);
    let crf = 26;
    for b_pictures in 1..=3 {
        B_PICTURES.set(b_pictures);
        for threads in [1, 3] {
            let mut s = settings(width, height, 26);
            s.rate_mode = RateMode::Crf(crf);
            s.gop = Gop::Fixed { idr_interval: 20 };
            let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
            let amplitude = |frame: usize| 7 + [0u8, 1, 1, 0, 1, 0, 0, 0, 1, 1, 0][frame % 11];
            let mut calls = Vec::new();
            for frame in 0..47 {
                let raw: Vec<u8> = (0..width * height * 3 / 2)
                    .map(|at| {
                        let (x, y) = (at % width, at / width);
                        // One macroblock changes slightly, for long runs.
                        let mean = match (x / 8 + y / 8) % 2 {
                            _ if y >= height => return 128,
                            0 if x < 16 && y < 16 => 100 + (frame * 2 % 60) as u8,
                            0 => 100,
                            _ => 140,
                        };
                        if at % 2 == 0 {
                            mean - amplitude(frame)
                        } else {
                            mean + amplitude(frame)
                        }
                    })
                    .collect();
                calls.push(encoder.encode(raw_picture(&raw, width, height)).unwrap());
            }
            calls.push(encoder.finish().unwrap());
            let mut lengths = std::collections::BTreeSet::new();
            for units in calls.iter().filter(|units| !units.is_empty()) {
                lengths.insert(units.len());
                let offsets: &[i16] = match units.len() {
                    4 => &[0, 5, 6, 6],
                    3 => &[0, 4, 4],
                    2 => &[0, 4],
                    _ => &[0],
                };
                for (unit, offset) in units.iter().zip(offsets) {
                    let presentation = unit.presentation as usize;
                    let offset = if presentation % 20 == 0 { -3 } else { *offset };
                    let correction = i16::from(amplitude(presentation)) - 8;
                    assert_eq!(
                        i16::from(cabac_slice_qp(unit.nals.last().unwrap())),
                        i16::from(crf) + correction + offset,
                        "picture {presentation}, runs of {b_pictures}"
                    );
                }
            }
            assert!(lengths.contains(&(b_pictures + 1)), "{lengths:?}");
        }
    }
}

#[test]
fn crf_streams_preserve_worker_identity_and_failed_call_state() {
    p_only();
    for (width, height) in [(16, 80), (18, 34), (64, 80)] {
        for deblocking in [Deblocking::Disabled, Deblocking::Enabled] {
            for crf in [10, 23, 51] {
                let mut s = settings(width, height, 26);
                s.rate_mode = RateMode::Crf(crf);
                s.gop = Gop::Fixed { idr_interval: 3 };
                s.deblocking = deblocking;
                let mut encoders: Vec<_> = [1, 2, 8]
                    .into_iter()
                    .map(|n| Encoder::with_threads(s, Limits::default(), n).unwrap())
                    .collect();
                let mut control = Encoder::with_threads(s, Limits::default(), 1).unwrap();
                for frame in 0..5 {
                    let amplitude = [0, 9, 18, 30, 50][frame];
                    let mut raw = vec![128; width * height * 3 / 2];
                    for (at, value) in raw.iter_mut().enumerate() {
                        *value = if at % 2 == 0 {
                            128 - amplitude
                        } else {
                            128 + amplitude
                        };
                    }
                    let picture = raw_picture(&raw, width, height);
                    let mut outputs = Vec::new();
                    for encoder in &mut encoders {
                        let old = encoder.limits.total_bytes;
                        encoder.limits.total_bytes = 0;
                        assert!(matches!(encoder.encode_one(picture), Err(Error::Limit)));
                        encoder.limits.total_bytes = old;
                        outputs.push(encoder.encode_one(picture).unwrap());
                    }
                    let correction = [-1, 0, 1, 2, 2][frame];
                    let finer = if frame % 3 == 0 { 3 } else { 0 };
                    let expected_qp = (i16::from(crf) + correction - finer).clamp(10, 51) as u8;
                    assert_eq!(slice_qp(outputs[0].nals.last().unwrap()), expected_qp);
                    let expected = control.encode_one(picture).unwrap();
                    assert_eq!(outputs[0].nals, expected.nals);
                    assert_eq!(outputs[0].reconstruction, expected.reconstruction);
                    for other in &outputs[1..] {
                        assert_eq!(other.nals, outputs[0].nals);
                        assert_eq!(other.reconstruction, outputs[0].reconstruction);
                    }
                }
            }
        }
    }
}

#[test]
fn crf_widely_separated_values_have_expected_sequence_trends() {
    p_only();
    let (width, height) = (32, 48);
    let mut totals = Vec::new();
    for crf in [16, 40] {
        let mut s = settings(width, height, 26);
        s.rate_mode = RateMode::Crf(crf);
        s.gop = Gop::Fixed { idr_interval: 3 };
        s.deblocking = Deblocking::Enabled;
        let mut encoder = Encoder::with_threads(s, Limits::default(), 1).unwrap();
        let (mut bytes, mut sse) = (0usize, 0u64);
        for frame in 0..6 {
            let raw: Vec<_> = (0..width * height * 3 / 2)
                .map(|p| (32 + (p % width * 3 + p / width * 5 + frame * 7) % 190) as u8)
                .collect();
            let au = encoder
                .encode_one(raw_picture(&raw, width, height))
                .unwrap();
            bytes += au.nals.iter().map(Vec::len).sum::<usize>();
            sse += raw
                .iter()
                .zip(&au.reconstruction)
                .map(|(&a, &b)| i64::from(a).abs_diff(i64::from(b)).pow(2))
                .sum::<u64>();
        }
        totals.push((bytes, sse));
    }
    assert!(totals[0].0 > totals[1].0);
    assert!(totals[0].1 < totals[1].1);
}

#[test]
fn low_activity_crf_never_stacks_refresh_and_activity_quality_boosts() {
    p_only();
    let (width, height) = (32, 48);
    for crf in [10u8, 18, 23, 28, 51] {
        let mut s = settings(width, height, crf.saturating_sub(1).max(10));
        s.gop = Gop::Fixed { idr_interval: 3 };
        s.deblocking = Deblocking::Enabled;
        let mut cqp = Encoder::with_threads(s, Limits::default(), 1).unwrap();
        s.rate_mode = RateMode::Crf(crf);
        let mut quality = Encoder::with_threads(s, Limits::default(), 8).unwrap();
        for frame in 0..6 {
            let raw: Vec<_> = (0..width * height * 3 / 2)
                .map(|p| (112 + (p % width + p / width + frame) % 16) as u8)
                .collect();
            let picture = raw_picture(&raw, width, height);
            let fixed = cqp.encode_one(picture).unwrap();
            let adaptive = quality.encode_one(picture).unwrap();
            assert_eq!(adaptive.nals, fixed.nals);
            assert_eq!(adaptive.reconstruction, fixed.reconstruction);
        }
    }
}

#[test]
fn eight_worker_textured_multirow_p_pictures_match_independent_decoding() {
    p_only();
    let (width, height) = (320, 128);
    let mut settings = settings(width, height, 27);
    settings.gop = Gop::Fixed { idr_interval: 32 };
    settings.deblocking = Deblocking::Enabled;
    let mut encoder = Encoder::with_threads(settings, Limits::default(), 8).unwrap();
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    let mut expected = Vec::new();
    let chroma = vec![128; width * height / 4];
    for frame in 0..4 {
        let y: Vec<_> = (0..width * height)
            .map(|p| {
                if frame == 0 {
                    128
                } else {
                    let (x, y) = (p % width + frame * 3, p / width);
                    (16 + (x * 13 + y * 7 + x / 7 * (y / 3) * 11 + frame * 19) % 224) as u8
                }
            })
            .collect();
        let output = encoder
            .encode_one(Picture {
                y: Plane::new(&y, width, width, height).unwrap(),
                cb: Plane::new(&chroma, width / 2, width / 2, height / 2).unwrap(),
                cr: Plane::new(&chroma, width / 2, width / 2, height / 2).unwrap(),
            })
            .unwrap();
        let mut syntax = nal_reader(output.nals.last().unwrap());
        assert_eq!(syntax.ue(), 0);
        assert_eq!(syntax.ue(), if frame == 0 { 7 } else { 5 });
        expected.push(output.reconstruction);
        for nal in &output.nals {
            decoder.decode_nal(nal).unwrap();
        }
        decoder.end_access_unit().unwrap();
    }
    decoder.flush().unwrap();
    let decoded = decoder.take_pictures();
    assert_eq!(decoded.len(), expected.len());
    for (frame, reference) in decoded.iter().zip(expected) {
        let (cb, cr) = frame.chroma();
        let actual: Vec<_> = frame
            .luma()
            .rows()
            .chain(cb.rows())
            .chain(cr.rows())
            .flatten()
            .copied()
            .collect();
        assert_eq!(actual, reference);
    }
    assert!(decoder.warnings().is_empty());
    assert_eq!(decoder.warnings_dropped(), 0);
}

fn decoded_planes(nals: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    for nal in nals {
        decoder.decode_nal(nal).unwrap();
    }
    decoder.end_access_unit().unwrap();
    decoder.flush().unwrap();
    assert!(decoder.warnings().is_empty());
    decoder
        .take_pictures()
        .iter()
        .map(|picture| {
            let (cb, cr) = picture.chroma();
            picture
                .luma()
                .rows()
                .chain(cb.rows())
                .chain(cr.rows())
                .flatten()
                .copied()
                .collect()
        })
        .collect()
}

#[test]
fn a_picture_whose_cabac_macroblock_exceeds_the_limit_is_coded_with_cavlc() {
    p_only();
    let mut s = settings(16, 16, 16);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let mut nals = Vec::new();
    let mut expected = Vec::new();
    let texture: Vec<u8> = (0..384).map(|i| (96 + i * 7 % 61) as u8).collect();
    for (raw, cabac) in [
        (vec![128; 384], true),
        (xorshift(1), false),
        (texture, true),
    ] {
        let (y, uv) = raw.split_at(256);
        let (cb, cr) = uv.split_at(64);
        let au = encoder
            .encode_one(Picture {
                y: Plane::new(y, 16, 16, 16).unwrap(),
                cb: Plane::new(cb, 8, 8, 8).unwrap(),
                cr: Plane::new(cr, 8, 8, 8).unwrap(),
            })
            .unwrap();
        let idr = nals.is_empty();
        let sets: Vec<_> = au.nals[..au.nals.len() - 1]
            .iter()
            .filter(|nal| nal[0] == 0x68)
            .map(|nal| {
                let mut pps = nal_reader(nal);
                let id = pps.ue();
                assert_eq!(pps.ue(), 0);
                assert_eq!(pps.bit() == 0, id % 2 == 1);
                id
            })
            .collect();
        assert_eq!(au.nals.len(), if idr { 6 } else { 1 });
        assert_eq!(sets, if idr { vec![0, 1, 2, 3] } else { vec![] });
        let mut slice = nal_reader(au.nals.last().unwrap());
        slice.ue();
        slice.ue();
        assert_eq!(slice.ue(), if cabac { 0 } else { 3 });
        nals.extend(au.nals);
        expected.push(au.reconstruction);
    }
    assert_eq!(decoded_planes(&nals), expected);
}

#[test]
fn cabac_zero_words_complete_the_bin_bound_of_a_slice() {
    for (bins, macroblocks) in [(0, 1), (1000, 1), (5000, 1), (20_000, 4), (100_000, 2)] {
        let data = [0x5a, 0x80];
        let writer = Bits::new(1 << 20);
        let nal = writer.cabac_nal(0x65, &data, bins, macroblocks).unwrap();
        let body = 1 + data.len();
        let words = (nal.len() - body) / 3;
        assert_eq!(nal.len(), body + 3 * words);
        assert!(nal[body..].chunks(3).all(|w| w == [0, 0, 3]));
        let bound = |bytes: usize| 3 * bins <= 32 * bytes + 288 * macroblocks;
        assert!(bound(nal.len()));
        assert!(words == 0 || !bound(nal.len() - 3));
    }
    assert_eq!(
        Bits::new(8).cabac_nal(0x65, &[0x80], 10_000, 1),
        Err(Error::Limit)
    );
}

fn moving_frame(kind: usize, width: usize, height: usize, t: usize) -> Vec<u8> {
    let mut seed = 0x9e37_79b9u32 ^ (t as u32).wrapping_mul(0x85eb_ca6b) ^ kind as u32;
    (0..width * height * 3 / 2)
        .map(|p| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let (x, y) = if p < width * height {
                (p % width, p / width)
            } else {
                let c = (p - width * height) % (width * height / 4);
                (c % (width / 2) * 2, c / (width / 2) * 2)
            };
            match kind {
                0 => {
                    let (x, y) = (x + t * 4, y + t * 2);
                    (40 + (x * 5 + y * 3) % 97 + (x / 9 + y / 5) % 3 * 31) as u8
                }
                1 => (16 + seed % 224) as u8,
                2 => (100 + (x / 8 + y / 8) % 2 * 40) as u8,
                4 if t < 3 => (100 + (x / 8 + y / 8) % 2 * 40) as u8,
                4 => (60 + (x + y) / 4 % 2 * 120) as u8,
                5 => {
                    let x = x + if y < height / 2 { t * 4 } else { 0 };
                    (40 + (x * 5 + y * 3) % 97 + (x / 9 + y / 5) % 3 * 31) as u8
                }
                _ => {
                    let x = x + if y < height / 2 { t * 2 } else { 0 };
                    (60 + (x * x / 7 + y * 11) % 120 + seed as usize % 4) as u8
                }
            }
        })
        .collect()
}

fn slice_header(nal: &[u8]) -> (u32, u32) {
    let mut syntax = nal_reader(nal);
    assert_eq!(syntax.ue(), 0);
    let kind = syntax.ue();
    (kind, syntax.ue())
}

#[test]
fn b_pictures_decode_to_the_reconstruction_in_output_order() {
    for (width, height) in [(48, 32), (50, 34), (96, 64)] {
        for qp in [16, 26, 38] {
            for (interval, frames) in [(4, 9), (5, 12), (32, 10)] {
                for kind in 0..5 {
                    let mut s = settings(width, height, qp);
                    B_PICTURES.set(1 + (kind + qp as usize / 2) % 3);
                    s.gop = Gop::Fixed {
                        idr_interval: interval,
                    };
                    s.deblocking = if (kind + qp as usize) % 2 == 0 {
                        Deblocking::Enabled
                    } else {
                        Deblocking::Disabled
                    };
                    let mut streams = Vec::new();
                    for threads in [1, 8] {
                        let mut encoder =
                            Encoder::with_threads(s, Limits::default(), threads).unwrap();
                        let mut units = Vec::new();
                        for t in 0..frames {
                            let raw = moving_frame(kind, width, height, t);
                            units.extend(encoder.encode(raw_picture(&raw, width, height)).unwrap());
                        }
                        units.extend(encoder.finish().unwrap());
                        assert!(encoder.finish().unwrap().is_empty());
                        streams.push(units);
                    }
                    let units = &streams[0];
                    for other in &streams[1..] {
                        assert_eq!(other.len(), units.len());
                        for (a, b) in units.iter().zip(other) {
                            assert_eq!(a.nals, b.nals);
                            assert_eq!(a.reconstruction, b.reconstruction);
                            assert_eq!(a.presentation, b.presentation);
                        }
                    }
                    assert_eq!(units.len(), frames);
                    let mut presented = vec![false; frames];
                    let mut kinds = Vec::new();
                    let b = |at: Option<usize>| {
                        at.and_then(|at| units.get(at))
                            .is_some_and(|unit| slice_header(unit.nals.last().unwrap()).0 == 6)
                    };
                    for (at, unit) in units.iter().enumerate() {
                        let position = usize::try_from(unit.presentation).unwrap();
                        assert!(!presented[position]);
                        presented[position] = true;
                        let (slice_type, _) = slice_header(unit.nals.last().unwrap());
                        let middle = B_PICTURES.get() == 3
                            && !b(at.checked_sub(1))
                            && (0..3).all(|run| b(Some(at + run)))
                            && !b(Some(at + 3));
                        if middle {
                            assert_eq!(units[at - 1].presentation, unit.presentation + 2);
                        }
                        assert_eq!(
                            unit.nals.last().unwrap()[0],
                            match slice_type {
                                7 => 0x65,
                                6 if middle => 0x41,
                                6 => 0x01,
                                _ => 0x61,
                            }
                        );
                        kinds.push((position, slice_type));
                    }
                    for (index, &(position, slice_type)) in kinds.iter().enumerate() {
                        let idr = position % interval as usize == 0;
                        assert_eq!(slice_type == 7, idr);
                        if slice_type == 6 {
                            let anchor = kinds[..index]
                                .iter()
                                .rev()
                                .find(|(_, kind)| *kind != 6)
                                .unwrap();
                            assert!(anchor.0 > position);
                            assert!(anchor.0 - position <= B_PICTURES.get());
                        }
                    }
                    let gaps = (1..frames).filter(|p| p % interval as usize != 0).count();
                    assert!(kinds.iter().any(|(_, kind)| *kind == 6) || gaps < 2);
                    let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
                    let mut expected: Vec<_> = units.iter().collect();
                    expected.sort_by_key(|unit| unit.presentation);
                    let decoded = decoded_pictures(&nals);
                    assert_eq!(decoded.len(), frames);
                    for (picture, unit) in decoded.iter().zip(expected) {
                        assert_eq!(
                            picture, &unit.reconstruction,
                            "{width}x{height} QP {qp} interval {interval} kind {kind} picture {}",
                            unit.presentation
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn every_two_partition_b_type_decodes_to_the_reconstruction_in_both_entropy_coders() {
    let (width, height) = (64, 48);
    let mut kinds = std::collections::BTreeSet::new();
    for layout in [
        crate::motion::Layout::Horizontal,
        crate::motion::Layout::Vertical,
    ] {
        for pair in 0..9 {
            for cavlc in [false, true] {
                let mut s = settings(width, height, 24 + pair as u8 % 3 * 6);
                s.gop = Gop::Fixed { idr_interval: 32 };
                s.deblocking = if (pair + usize::from(cavlc)) % 2 == 0 {
                    Deblocking::Enabled
                } else {
                    Deblocking::Disabled
                };
                B_PICTURES.set(1);
                let mut encoder = Encoder::with_threads(s, Limits::default(), 1).unwrap();
                let mut units = Vec::new();
                for t in 0..3 {
                    let raw = moving_frame(pair % 5, width, height, t);
                    FORCED_B.set(Some((layout, pair)));
                    CAVLC.set(cavlc);
                    let coded = encoder.encode(raw_picture(&raw, width, height));
                    FORCED_B.set(None);
                    CAVLC.set(false);
                    units.extend(coded.unwrap());
                }
                units.extend(encoder.finish().unwrap());
                let headers: Vec<_> = units
                    .iter()
                    .map(|unit| (unit.presentation, slice_header(unit.nals.last().unwrap())))
                    .collect();
                let pps = 3 * u32::from(cavlc);
                assert_eq!(headers, [(0, (7, pps)), (2, (5, pps)), (1, (6, pps))]);
                if cavlc {
                    let mut syntax = nal_reader(units[2].nals.last().unwrap());
                    assert_eq!([syntax.ue(), syntax.ue(), syntax.ue()], [0, 6, 3]);
                    syntax.u(4 + syntax::POC_LSB_BITS);
                    assert_eq!(syntax.u(4), 0b1000);
                    syntax.ue();
                    if syntax.ue() == 0 {
                        syntax.ue();
                        syntax.ue();
                    }
                    assert_eq!(syntax.ue(), 0);
                    let mb_type = syntax.ue();
                    let expected =
                        4 + 2 * pair + usize::from(layout == crate::motion::Layout::Vertical);
                    assert_eq!(mb_type as usize, expected);
                    kinds.insert(mb_type);
                }
                let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
                let mut expected: Vec<_> = units.iter().collect();
                expected.sort_by_key(|unit| unit.presentation);
                let expected: Vec<_> = expected
                    .iter()
                    .map(|unit| unit.reconstruction.clone())
                    .collect();
                assert_eq!(
                    decoded_pictures(&nals),
                    expected,
                    "{layout:?} pair {pair} CAVLC {cavlc}"
                );
            }
        }
    }
    assert_eq!(kinds, (4..22).collect());
}

#[test]
fn mixed_two_partition_b_macroblocks_decode_to_the_reconstruction() {
    let mut forced = 0;
    let sizes = [(64, 48), (50, 34), (32, 96), (112, 16)];
    for (case, &(width, height)) in sizes.iter().enumerate() {
        for cavlc in [false, true] {
            let seed = 1000 * case as u64 + u64::from(cavlc);
            let mut s = settings(width, height, [16, 26, 38, 30][case]);
            s.gop = Gop::Fixed { idr_interval: 32 };
            s.deblocking = if (case + usize::from(cavlc)) % 2 == 0 {
                Deblocking::Enabled
            } else {
                Deblocking::Disabled
            };
            B_PICTURES.set(1 + case % 2);
            MIXED_CALLS.set(0);
            MIXED_FORCED.set(0);
            let mut encoder = Encoder::with_threads(s, Limits::default(), 1).unwrap();
            let mut units = Vec::new();
            for t in 0..7 {
                let raw = moving_frame(case + 1, width, height, t);
                MIXED_B.set(Some(seed));
                CAVLC.set(cavlc);
                let coded = encoder.encode(raw_picture(&raw, width, height));
                MIXED_B.set(None);
                CAVLC.set(false);
                units.extend(coded.unwrap());
            }
            MIXED_B.set(Some(seed));
            CAVLC.set(cavlc);
            let tail = encoder.finish();
            MIXED_B.set(None);
            CAVLC.set(false);
            units.extend(tail.unwrap());
            forced += MIXED_FORCED.get();
            let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
            let mut expected: Vec<_> = units.iter().collect();
            expected.sort_by_key(|unit| unit.presentation);
            let expected: Vec<_> = expected
                .iter()
                .map(|unit| unit.reconstruction.clone())
                .collect();
            assert_eq!(
                decoded_pictures(&nals),
                expected,
                "{width}x{height} CAVLC {cavlc}"
            );
        }
    }
    assert!(forced >= 100, "{forced} forced macroblocks");
}

#[test]
fn a_b_picture_whose_cabac_macroblock_exceeds_the_limit_is_coded_with_cavlc() {
    let mut s = settings(16, 16, 12);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let mut encoder = Encoder::new(s, Limits::default()).unwrap();
    let flat = vec![128; 384];
    let mut units = Vec::new();
    for raw in [&flat, &xorshift(1), &flat] {
        units.extend(encoder.encode(raw_picture(raw, 16, 16)).unwrap());
    }
    units.extend(encoder.finish().unwrap());
    let headers: Vec<_> = units
        .iter()
        .map(|unit| (unit.presentation, slice_header(unit.nals.last().unwrap())))
        .collect();
    assert_eq!(headers, [(0, (7, 0)), (2, (5, 0)), (1, (6, 3))]);
    assert!(units[1..].iter().all(|unit| unit.nals.len() == 1));
    let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
    let mut expected: Vec<_> = units.iter().collect();
    expected.sort_by_key(|unit| unit.presentation);
    let expected: Vec<_> = expected
        .iter()
        .map(|unit| unit.reconstruction.clone())
        .collect();
    assert_eq!(decoded_pictures(&nals), expected);
}

pub(crate) fn decoded_pictures(nals: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    for nal in nals {
        decoder.decode_nal(nal).unwrap();
        if matches!(nal[0] & 0x1f, 1 | 5) {
            decoder.end_access_unit().unwrap();
        }
    }
    decoder.flush().unwrap();
    assert!(decoder.warnings().is_empty());
    assert_eq!(decoder.warnings_dropped(), 0);
    decoder
        .take_pictures()
        .iter()
        .map(|picture| {
            let (cb, cr) = picture.chroma();
            picture
                .luma()
                .rows()
                .chain(cb.rows())
                .chain(cr.rows())
                .flatten()
                .copied()
                .collect()
        })
        .collect()
}

#[test]
fn a_failed_b_picture_keeps_its_group_waiting_and_changes_no_sequence_state() {
    let (width, height) = (96, 64);
    let mut s = settings(width, height, 26);
    s.gop = Gop::Fixed { idr_interval: 32 };
    // Where macroblocks choose their transform size, a group past a limit is
    // coded coarser before it fails.
    for (kind, main, share) in [(0, true, 1), (4, true, 1), (0, false, 4), (4, false, 4)] {
        MAIN_PROFILE.set(main);
        let frames: Vec<_> = (0..8)
            .map(|t| moving_frame(kind, width, height, t))
            .collect();
        let mut reference = Encoder::with_threads(s, Limits::default(), 1).unwrap();
        let mut expected = Vec::new();
        for raw in &frames {
            expected.push(reference.encode(raw_picture(raw, width, height)).unwrap());
        }
        expected.push(reference.finish().unwrap());
        let mut encoder = Encoder::with_threads(s, Limits::default(), 3).unwrap();
        let mut total = 0;
        let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>() as u64;
        for (call, units) in expected.iter().enumerate() {
            let run = |encoder: &mut Encoder| match frames.get(call) {
                Some(raw) => encoder.encode(raw_picture(raw, width, height)),
                None => encoder.finish(),
            };
            for coded in 0..units.len() {
                let allowed = total + units[..coded].iter().map(size).sum::<u64>() / share;
                let motion = encoder.previous_motion.clone();
                encoder.limits.total_bytes = allowed;
                assert_eq!(run(&mut encoder).unwrap_err(), Error::Limit);
                encoder.limits.total_bytes = Limits::default().total_bytes;
                assert_eq!(encoder.previous_motion, motion);
            }
            let actual = run(&mut encoder).unwrap();
            assert_eq!(actual.len(), units.len());
            for (a, b) in actual.iter().zip(units) {
                assert_eq!(a.nals, b.nals);
                assert_eq!(a.reconstruction, b.reconstruction);
                assert_eq!(a.presentation, b.presentation);
                total += size(a);
            }
        }
        let lengths: Vec<_> = expected.iter().map(Vec::len).collect();
        assert!(lengths.contains(&2));
        if kind == 4 {
            assert_eq!(lengths.last(), Some(&3));
        } else {
            assert!(lengths.contains(&4));
            assert_eq!(lengths.last(), Some(&1));
        }
    }
}

#[test]
fn a_picture_after_pictures_with_the_8x8_transform_fits_where_it_fits_after_others() {
    let (width, height) = (48, 48);
    let mut larger = 0;
    for case in 0..256 {
        let mut s = settings(width, height, [10, 14, 20, 26][case % 4]);
        s.gop = Gop::Fixed { idr_interval: 250 };
        s.deblocking = Deblocking::Disabled;
        let mut frames: Vec<_> = (0..2 + case % 3)
            .map(|t| moving_frame([0, 2, 5, 3][case / 4 % 4], width, height, t))
            .collect();
        let noisy = frames.last_mut().unwrap();
        for (sample, noise) in noisy.iter_mut().zip(xorshift_bytes(case as u32 + 1)) {
            *sample = sample.saturating_add(noise % (8 + case as u8 % 64));
        }
        let encode = |cap: usize| -> Result<Vec<AccessUnit>> {
            let limits = Limits {
                access_unit_bytes: cap,
                ..Limits::default()
            };
            let mut encoder = Encoder::with_threads(s, limits, 1)?;
            let mut units = Vec::new();
            for raw in &frames {
                units.extend(encoder.encode(raw_picture(raw, width, height))?);
            }
            units.extend(encoder.finish()?);
            Ok(units)
        };
        let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
        let largest = |units: &[AccessUnit]| units.iter().map(size).max().unwrap();
        MAIN_PROFILE.set(true);
        let without = encode(1_000_000);
        MAIN_PROFILE.set(false);
        let Ok(without) = without else {
            continue;
        };
        let cap = largest(&without);
        larger += usize::from(largest(&encode(1_000_000).unwrap()) > cap);
        let units = encode(cap).unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(largest(&units) <= cap, "{case}");
    }
    assert!(larger > 10, "{larger}");
}

#[test]
fn an_earlier_b_picture_failure_wins_over_a_later_one_at_every_worker_count() {
    // Without a choice of transform size, no coarser attempt follows the first.
    MAIN_PROFILE.set(true);
    let (width, height) = (96, 64);
    let mut s = settings(width, height, 26);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let frames: Vec<_> = (0..8).map(|t| moving_frame(0, width, height, t)).collect();
    let mut control = Encoder::with_threads(s, Limits::default(), 1).unwrap();
    let mut total = 0;
    let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>() as u64;
    for (call, raw) in frames.iter().enumerate() {
        let units = control.encode(raw_picture(raw, width, height)).unwrap();
        if units.len() == 4 {
            for threads in [1, 2, 3, 8] {
                for (refused, budget, expected) in [
                    (None, Some(1), Error::Limit),
                    (Some(2), None, Error::Allocation),
                    (Some(2), Some(1), Error::Limit),
                    (Some(1), Some(2), Error::Allocation),
                    (Some(3), Some(2), Error::Limit),
                ] {
                    let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
                    for frame in &frames[..call] {
                        encoder.encode(raw_picture(frame, width, height)).unwrap();
                    }
                    if let Some(coded) = budget {
                        encoder.limits.total_bytes =
                            total + units[..coded].iter().map(size).sum::<u64>();
                    }
                    REFUSED_B_ORDER.set(refused.map(|b: usize| units[b].presentation as u32));
                    let error = encoder.encode(raw_picture(raw, width, height)).unwrap_err();
                    REFUSED_B_ORDER.set(None);
                    assert_eq!(
                        error, expected,
                        "{threads} threads, refused {refused:?}, budget {budget:?}"
                    );
                    encoder.limits.total_bytes = Limits::default().total_bytes;
                    let retried = encoder.encode(raw_picture(raw, width, height)).unwrap();
                    assert_eq!(retried.len(), units.len());
                    for (a, b) in retried.iter().zip(&units) {
                        assert_eq!(a.nals, b.nals);
                        assert_eq!(a.reconstruction, b.reconstruction);
                    }
                }
            }
            return;
        }
        total += units.iter().map(size).sum::<u64>();
    }
    panic!("the fixture coded no run of three B pictures");
}

#[test]
fn worker_counts_preserve_streams_and_failures_for_every_b_run_length_and_size() {
    let encode = |s: Settings, threads: usize, kind: usize, limit: Option<usize>| {
        let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
        let mut trace = Vec::new();
        for t in 0..15 {
            let raw = moving_frame(kind, s.width, s.height, t);
            let picture = raw_picture(&raw, s.width, s.height);
            if let Some(limit) = limit.filter(|_| t % 2 == 1) {
                encoder.limits.access_unit_bytes = limit;
            }
            let first = encoder.encode(picture);
            encoder.limits.access_unit_bytes = Limits::default().access_unit_bytes;
            let units = match first {
                Ok(units) => units,
                Err(error) => {
                    trace.push(Err((t, error)));
                    encoder.encode(picture).unwrap()
                }
            };
            trace.extend(
                units
                    .into_iter()
                    .map(|u| Ok((u.nals, u.reconstruction, u.presentation))),
            );
        }
        trace.extend(
            encoder
                .finish()
                .unwrap()
                .into_iter()
                .map(|u| Ok((u.nals, u.reconstruction, u.presentation))),
        );
        trace
    };
    let mut failures = 0;
    for (width, height) in [(16, 16), (64, 16), (34, 18), (96, 64)] {
        for kind in [0, 1, 4] {
            for most in 1..=3 {
                for (deblocking, interval, qp) in
                    [(Deblocking::Enabled, 32, 26), (Deblocking::Disabled, 7, 34)]
                {
                    B_PICTURES.set(most);
                    let mut s = settings(width, height, qp);
                    s.deblocking = deblocking;
                    s.gop = Gop::Fixed {
                        idr_interval: interval,
                    };
                    let limits: &[Option<usize>] = if (width, height) == (96, 64) && kind < 2 {
                        &[None, Some(60), Some(200), Some(700)]
                    } else {
                        &[None]
                    };
                    for &limit in limits {
                        let expected = encode(s, 1, kind, limit);
                        failures += expected.iter().filter(|t| t.is_err()).count();
                        for threads in [2, 3, 8] {
                            assert!(
                                encode(s, threads, kind, limit) == expected,
                                "{width}x{height} kind {kind} at most {most} B, {interval}, limit {limit:?}, {threads} threads"
                            );
                        }
                    }
                }
            }
        }
    }
    B_PICTURES.set(crate::api::B_PICTURES);
    assert!(failures > 0);
}

#[test]
fn the_frame_limit_and_the_next_idr_picture_end_a_group_with_a_reference_picture() {
    let (width, height) = (32, 32);
    for (interval, frames, lengths) in [
        (32, 5, [1, 0, 2, 0, 2, 0, 0]),
        (32, 6, [1, 0, 2, 0, 2, 1, 0]),
        (4, 7, [1, 0, 2, 1, 1, 0, 2]),
        (2, 7, [1, 1, 1, 1, 1, 1, 1]),
    ] {
        let mut s = settings(width, height, 30);
        s.gop = Gop::Fixed {
            idr_interval: interval,
        };
        let limits = Limits {
            frames,
            ..Limits::default()
        };
        let mut encoder = Encoder::with_threads(s, limits, 2).unwrap();
        let mut presented = Vec::new();
        for (t, length) in lengths.iter().take(frames as usize).enumerate() {
            let raw = moving_frame(1, width, height, t);
            let units = encoder.encode(raw_picture(&raw, width, height)).unwrap();
            assert_eq!(units.len(), *length, "interval {interval}, picture {t}");
            presented.extend(units.iter().map(|unit| unit.presentation));
        }
        assert!(encoder.finish().unwrap().is_empty());
        let raw = moving_frame(1, width, height, 0);
        assert_eq!(
            encoder
                .encode(raw_picture(&raw, width, height))
                .unwrap_err(),
            Error::Limit
        );
        presented.sort_unstable();
        assert_eq!(presented, (0..frames).collect::<Vec<_>>());
    }
}

#[test]
fn moving_b_pictures_run_longer_only_after_ones_that_cost_a_tenth_of_their_reference_picture() {
    let (width, height) = (96, 64);
    for (kind, longest) in [(0, 4), (1, 2)] {
        let mut s = settings(width, height, 26);
        s.gop = Gop::Fixed { idr_interval: 32 };
        let mut encoder = Encoder::with_threads(s, Limits::default(), 1).unwrap();
        let mut groups = Vec::new();
        for t in 0..24 {
            let raw = moving_frame(kind, width, height, t);
            let units = encoder.encode(raw_picture(&raw, width, height)).unwrap();
            if !units.is_empty() {
                groups.push(units);
            }
        }
        let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
        let mut allowed = 2;
        for group in &groups {
            assert!(
                group.len() <= allowed,
                "kind {kind}: {} pictures",
                group.len()
            );
            if group.len() > 1 {
                let outer = &group[if group.len() == 4 { 2 } else { 1 }..];
                let b: usize = outer.iter().map(size).sum();
                allowed = if b * 10 < size(&group[0]) * outer.len() {
                    api::B_PICTURES + 1
                } else {
                    2
                };
            }
        }
        assert_eq!(
            groups.iter().map(Vec::len).max(),
            Some(longest),
            "kind {kind}"
        );
    }
}

/// How a picture of [`changing_frames`] differs from the one before it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// It does not.
    Same,
    /// One macroblock of 24 is new.
    Patch,
    /// Every macroblock is new.
    Cut,
    /// Every macroblock is new, and the next picture steps from the one
    /// before this one.
    Flash,
}

/// 96x64 pictures of 4x4 blocks of random luma, the first new and each next
/// one `steps` away.
fn changing_frames(steps: &[Step]) -> Vec<Vec<u8>> {
    let mut seed = 0x2545_f491u32;
    let mut fill = |frame: &mut [u8], x0: usize, y0: usize, width: usize, height: usize| {
        for by in (y0..y0 + height).step_by(4) {
            for bx in (x0..x0 + width).step_by(4) {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                for y in by..by + 4 {
                    frame[y * 96 + bx..y * 96 + bx + 4].fill(16 + (seed >> 8) as u8 % 224);
                }
            }
        }
    };
    let mut base = vec![128; 96 * 64 * 3 / 2];
    fill(&mut base, 0, 0, 96, 64);
    let mut frames = vec![base.clone()];
    for step in steps {
        let mut frame = base.clone();
        match step {
            Step::Same => {}
            Step::Patch => fill(&mut frame, 32, 16, 16, 16),
            Step::Cut | Step::Flash => fill(&mut frame, 0, 0, 96, 64),
        }
        if *step != Step::Flash {
            base.clone_from(&frame);
        }
        frames.push(frame);
    }
    frames
}

/// The access units each call returns for `count` pictures that stay the same
/// except where `lit` shows one other picture, and then for `finish`, after
/// they decoded to the reconstruction. Units of the calls from `at` on are
/// capped at `cap` bytes.
fn flashing(
    lit: &[usize],
    count: usize,
    idr_interval: u32,
    cap: (usize, usize),
) -> Vec<Vec<AccessUnit>> {
    let mut frames = changing_frames(&vec![Step::Same; count - 1]);
    let flash = changing_frames(&[Step::Flash]).remove(1);
    for &at in lit {
        frames[at].clone_from(&flash);
    }
    coded_calls(&frames, idr_interval, cap)
}

/// The access units each call returns for `frames` of 96x64, and then for
/// `finish`, as in [`flashing`].
fn coded_calls(
    frames: &[Vec<u8>],
    idr_interval: u32,
    (at, cap): (usize, usize),
) -> Vec<Vec<AccessUnit>> {
    let mut s = settings(96, 64, 26);
    s.gop = Gop::Fixed { idr_interval };
    let mut encoder = Encoder::with_threads(s, Limits::default(), 2).unwrap();
    let mut calls = Vec::new();
    for (index, raw) in frames.iter().enumerate() {
        if index == at {
            encoder.limits.access_unit_bytes = cap;
        }
        calls.push(encoder.encode(raw_picture(raw, 96, 64)).unwrap());
    }
    calls.push(encoder.finish().unwrap());
    let mut units: Vec<_> = calls.iter().flatten().collect();
    let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
    units.sort_by_key(|unit| unit.presentation);
    let decoded = decoded_pictures(&nals);
    assert_eq!(decoded.len(), frames.len());
    for (decoded, unit) in decoded.iter().zip(&units) {
        assert_eq!(decoded, &unit.reconstruction);
    }
    calls
}

fn unit_size(unit: &AccessUnit) -> usize {
    unit.nals.iter().map(Vec::len).sum()
}

fn presentations(units: &[AccessUnit]) -> Vec<u64> {
    units.iter().map(|unit| unit.presentation).collect()
}

const UNCAPPED: (usize, usize) = (0, 1_000_000);

/// The reference pictures a decoder holds (clause 8.2.5): the frame_num of
/// the short-term ones in decoding order, whether there is a long-term one,
/// and whether MaxLongTermFrameIdx allows one. `delta` is the slice_qp_delta
/// of the last P or reference B slice.
#[derive(Default)]
struct Marked {
    short: Vec<u32>,
    long: bool,
    allowed: bool,
    delta: i32,
}

impl Marked {
    /// Marks a coded slice's picture and those before it, and returns whether
    /// it becomes the long-term reference picture.
    fn mark(&mut self, nal: &[u8]) -> bool {
        if nal[0] == 0x65 {
            *self = Self {
                short: vec![0],
                ..Self::default()
            };
            return false;
        }
        if nal[0] == 0x01 {
            return false;
        }
        let mut r = nal_reader(nal);
        assert_eq!(r.ue(), 0);
        let b = r.ue() == 6;
        let cabac = r.ue() == 0;
        let number = r.u(4);
        assert!(!self.short.contains(&number), "{number} is held");
        r.u(crate::syntax::POC_LSB_BITS);
        if b {
            r.bit();
        }
        let active = if r.bit() == 1 { r.ue() + 1 } else { 1 };
        assert!(active as usize <= self.short.len() + usize::from(self.long));
        if r.bit() == 1 {
            loop {
                match r.ue() {
                    0 => {
                        let back = r.ue() + 1;
                        assert!(self.short.contains(&((number + 16 - back) % 16)));
                    }
                    2 => assert!(self.long && r.ue() == 0),
                    end => {
                        assert_eq!(end, 3);
                        break;
                    }
                }
            }
        }
        assert!(!b || r.bit() == 0);
        let mut keeps = false;
        if r.bit() == 1 {
            loop {
                match r.ue() {
                    1 => {
                        let gone = (number + 16 - r.ue() - 1) % 16;
                        let at = self.short.iter().position(|&short| short == gone);
                        self.short.remove(at.unwrap());
                    }
                    2 => {
                        assert!(self.long && r.ue() == 0);
                        self.long = false;
                    }
                    4 => {
                        assert_eq!(r.ue(), 1);
                        self.allowed = true;
                    }
                    6 => {
                        assert!(self.allowed && r.ue() == 0);
                        keeps = true;
                    }
                    end => {
                        assert_eq!(end, 0);
                        break;
                    }
                }
            }
        } else if self.short.len() + usize::from(self.long) == crate::api::REFERENCES {
            self.short.remove(0);
        }
        if cabac {
            r.ue();
        }
        let code = r.ue() as i32;
        self.delta = if code % 2 == 0 {
            -code / 2
        } else {
            code / 2 + 1
        };
        if keeps {
            self.long = true;
        } else {
            self.short.push(number);
        }
        assert!(self.short.len() + usize::from(self.long) <= crate::api::REFERENCES);
        keeps
    }
}

/// The units of `calls` with their output positions, sizes and whether they
/// hold a P picture.
fn coded(calls: &[Vec<AccessUnit>]) -> Vec<(u64, usize, bool)> {
    let units = calls.iter().flatten();
    units
        .map(|unit| {
            let nal = unit.nals.last().unwrap();
            let p = nal[0] != 0x65 && nal[0] != 0x01 && {
                let mut r = nal_reader(nal);
                r.ue();
                r.ue() == 5
            };
            (unit.presentation, unit_size(unit), p)
        })
        .collect()
}

#[test]
fn a_repeated_flash_is_kept_beside_the_other_reference_pictures_once_the_light_returns() {
    let calls = flashing(&[3, 8, 13, 14, 19], 23, 32, UNCAPPED);
    // The first flash is a B picture. The second waits beside the pictures
    // held, which are coded with it once the picture after it arrives. That
    // one is a P picture.
    assert_eq!(presentations(&calls[6]), [4, 3]);
    assert_eq!(presentations(&calls[8]), []);
    assert_eq!(presentations(&calls[9]), [7, 5, 6, 8, 9]);
    let first = unit_size(&calls[9][3]);
    assert!(first > 300);
    // Later flashes are predicted from it, also two in a row.
    assert_eq!(presentations(&calls[14]), []);
    let units = coded(&calls);
    for at in [8, 13, 14, 19] {
        let &(_, size, p) = units.iter().find(|unit| unit.0 == at).unwrap();
        assert!(p && (at == 8 || size * 8 < first), "{at}: {size}");
    }
    // One picture alone has the middle B picture's QP, and two do not.
    let mut held = Marked::default();
    let mut deltas = Vec::new();
    for unit in calls.iter().flatten() {
        if held.mark(unit.nals.last().unwrap()) {
            deltas.push((unit.presentation, held.delta));
        }
    }
    assert_eq!(deltas, [(8, 5), (13, 0), (14, 0), (19, 5)]);
}

#[test]
fn a_flash_kept_after_a_light_that_stayed_on_is_there_for_the_next_one() {
    let lit: Vec<_> = [3].into_iter().chain(8..14).chain([20, 27]).collect();
    let calls = flashing(&lit, 32, 60, UNCAPPED);
    let mut held = Marked::default();
    let mut kept = Vec::new();
    for unit in calls.iter().flatten() {
        let keeps = held.mark(unit.nals.last().unwrap());
        assert!(keeps || held.long != kept.is_empty(), "{kept:?}");
        if keeps {
            kept.push(unit.presentation);
        }
    }
    assert_eq!(kept, [20, 27]);
}

#[test]
fn a_light_that_stays_on_is_predicted_from_the_flash_kept_and_releases_it() {
    let lit: Vec<_> = [3, 8].into_iter().chain(13..24).chain([36, 41]).collect();
    let calls = flashing(&lit, 50, 60, UNCAPPED);
    // Three pictures wait, and the fourth shows that the light stays on.
    for call in &calls[13..16] {
        assert_eq!(presentations(call), []);
    }
    assert!(!calls[16].is_empty());
    let mut held = Marked::default();
    let mut long = Vec::new();
    for unit in calls.iter().flatten() {
        let before = held.long;
        held.mark(unit.nals.last().unwrap());
        if held.long != before {
            long.push((unit.presentation, held.long));
        }
    }
    let [(8, true), (from, false), (again, true)] = long[..] else {
        panic!("{long:?}");
    };
    assert!((13..17).contains(&from) && [36, 41].contains(&again));
    let units = coded(&calls);
    let light = units.iter().filter(|unit| (13..24).contains(&unit.0));
    assert!(light.map(|unit| unit.1).max() < Some(100), "{units:?}");
}

#[test]
fn a_picture_unlike_the_flash_before_it_ends_the_wait() {
    let mut frames = changing_frames(&[Step::Same; 18]);
    let flash = changing_frames(&[Step::Flash]).remove(1);
    for at in [3, 8, 14] {
        frames[at].clone_from(&flash);
    }
    frames[15] = changing_frames(&[Step::Cut, Step::Flash]).remove(2);
    let calls = coded_calls(&frames, 32, UNCAPPED);
    let first = calls[14..]
        .iter()
        .flatten()
        .find(|unit| unit.presentation > 13);
    assert!(first.unwrap().presentation > 14);
}

#[test]
fn a_flash_over_a_pan_is_predicted_from_where_the_last_one_was() {
    let frames: Vec<_> = (0..24)
        .map(|at| {
            let mut frame = vec![128; 96 * 64 * 3 / 2];
            for (p, sample) in frame[..96 * 64].iter_mut().enumerate() {
                let (x, y) = ((p % 96 + at * 2) as f32, (p / 96) as f32);
                let wave = (x * 0.31 + y * 0.17).sin() + (x * 0.11 - y * 0.23).sin();
                let level = if [3, 9, 15].contains(&at) {
                    190.0
                } else {
                    80.0
                };
                *sample = (level + wave * 30.0) as u8;
            }
            frame
        })
        .collect();
    let units: Vec<_> = coded_calls(&frames, 32, UNCAPPED)
        .into_iter()
        .flatten()
        .collect();
    let size = |at| unit_size(units.iter().find(|unit| unit.presentation == at).unwrap());
    assert!(size(15) * 2 < size(9));
}

#[test]
fn a_flash_too_large_as_a_reference_picture_is_a_b_picture() {
    let kept = unit_size(&flashing(&[3, 8], 18, 32, UNCAPPED)[9][3]);
    let calls = flashing(&[3, 8], 18, 32, (8, kept - 10));
    // The groups are those of a flash that did not repeat.
    assert_eq!(presentations(&calls[8]), []);
    assert_eq!(presentations(&calls[9]), [6, 5]);
    assert_eq!(presentations(&calls[10]), [10, 8, 7, 9]);
}

#[test]
fn flashes_kept_at_any_point_of_a_sequence_decode_to_the_reconstruction() {
    let mut kept = 0;
    for idr_interval in [7, 12, 32] {
        for dark in 1..=6 {
            for light in 1..=4 {
                for start in 0..3 {
                    let lit: Vec<_> = (0..34)
                        .filter(|at| (at + start) % (dark + light) >= dark)
                        .collect();
                    // The stream ends dark or lit.
                    for count in [31, 34] {
                        let lit: Vec<_> = lit.iter().copied().filter(|&at| at < count).collect();
                        let calls = flashing(&lit, count, idr_interval, UNCAPPED);
                        let mut held = Marked::default();
                        for unit in calls.iter().flatten() {
                            kept += usize::from(held.mark(unit.nals.last().unwrap()));
                        }
                    }
                }
            }
        }
    }
    assert!(kept > 300, "{kept}");
}

#[test]
fn flashes_that_wait_keep_their_activity_for_a_crf() {
    let mut frames = changing_frames(&[Step::Same; 33]);
    let flash = changing_frames(&[Step::Flash]).remove(1);
    for at in [5, 11, 12, 18, 19, 20, 27] {
        frames[at].clone_from(&flash);
    }
    for raw in [&frames[0], &flash] {
        let activity = crate::rate::activity(raw_picture(raw, 96, 64).y).unwrap();
        assert!(activity >= 24, "both pictures add 2 to a CRF: {activity}");
    }
    let mut held = Marked::default();
    let mut kept = 0;
    let [fixed, crf] = [RateMode::FixedQp(26), RateMode::Crf(24)].map(|mode| {
        let mut s = settings(96, 64, 26);
        s.rate_mode = mode;
        s.gop = Gop::Fixed { idr_interval: 32 };
        let mut encoder = Encoder::with_threads(s, Limits::default(), 2).unwrap();
        let mut nals = Vec::new();
        for raw in &frames {
            let units = encoder.encode(raw_picture(raw, 96, 64)).unwrap();
            nals.extend(units.into_iter().map(|unit| unit.nals));
        }
        nals.extend(encoder.finish().unwrap().into_iter().map(|unit| unit.nals));
        nals
    });
    for nals in &crf {
        kept += usize::from(held.mark(nals.last().unwrap()));
    }
    assert!(kept > 2, "{kept}");
    assert_eq!(fixed, crf);
}

/// Asserts that the nearest earlier reference picture of no B picture in
/// output order is the long-term one, and returns how often one was kept.
fn no_b_picture_starts_from_the_flash<'a>(
    units: impl IntoIterator<Item = &'a AccessUnit>,
) -> usize {
    let mut held = Marked::default();
    let (mut kept, mut flash) = (0, None);
    let mut references = Vec::new();
    for unit in units {
        let nal = unit.nals.last().unwrap();
        let at = unit.presentation;
        let mut r = nal_reader(nal);
        r.ue();
        if r.ue() == 6 {
            let before = references.iter().filter(|&&other| other < at).max();
            assert!(before.is_none() || before != flash.as_ref(), "{at}");
        }
        if nal[0] != 0x01 {
            references.push(at);
        }
        if held.mark(nal) {
            flash = Some(at);
            kept += 1;
        } else if !held.long {
            flash = None;
        }
    }
    kept
}

#[test]
fn the_picture_after_a_kept_flash_is_a_p_picture() {
    let mut kept = 0;
    for idr_interval in [12, 32] {
        for dark in 2..=7 {
            for light in 1..=3 {
                for start in 0..4 {
                    let lit: Vec<_> = (0..36)
                        .filter(|at| (at + start) % (dark + light) >= dark)
                        .collect();
                    let calls = flashing(&lit, 36, idr_interval, UNCAPPED);
                    kept += no_b_picture_starts_from_the_flash(calls.iter().flatten());
                }
            }
        }
    }
    assert!(kept > 100, "{kept}");
}

#[test]
fn the_oldest_reference_picture_goes_before_its_frame_num_comes_round() {
    let mut seed = 7u64;
    let mut fill = |frame: &mut [u8], blocks: std::ops::Range<usize>| {
        for block in blocks {
            for p in 0..256 {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let (x, y) = (block % 6 * 16 + p % 16, block / 6 * 16 + p / 16);
                frame[y * 96 + x] = 20 + ((seed >> 33) % 200) as u8;
            }
        }
        (seed >> 40) as usize
    };
    let mut scene = vec![128; 96 * 64 * 3 / 2];
    fill(&mut scene, 0..24);
    let mut light = scene.clone();
    let mut next = fill(&mut light, 0..24);
    let mut kept = 0;
    for rounds in 0..7 {
        // After each three lit pictures one light stays on: d and x show the
        // scene with other blocks of their own, and y changes it.
        let pattern = format!("aaaLy{}yyyyyyyyyyyy", "LLLdLxy".repeat(rounds));
        let frames: Vec<_> = pattern
            .bytes()
            .map(|at| {
                let mut frame = scene.clone();
                match at {
                    b'L' => frame.clone_from(&light),
                    b'd' => next = fill(&mut frame, 0..3),
                    b'x' => next = fill(&mut frame, 3..6),
                    b'y' => {
                        let block = 8 + next % 12;
                        next = fill(&mut scene, block..block + 1);
                        frame.clone_from(&scene);
                    }
                    _ => {}
                }
                frame
            })
            .collect();
        let mut held = Marked::default();
        for unit in coded_calls(&frames, 250, UNCAPPED).iter().flatten() {
            kept += usize::from(held.mark(unit.nals.last().unwrap()));
        }
    }
    assert!(kept > 40, "{kept}");
}

#[test]
fn b_runs_grow_to_three_while_little_changes() {
    use Step::{Cut, Flash, Patch, Same};
    let mut s = settings(96, 64, 26);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let cases: [(&[Step], &[&[u64]]); 6] = [
        // Little changes: three B pictures though each costs as much as the
        // reference picture.
        (
            &[Patch; 8],
            &[
                &[0],
                &[],
                &[],
                &[],
                &[4, 2, 1, 3],
                &[],
                &[],
                &[],
                &[8, 6, 5, 7],
                &[],
            ],
        ),
        // Nothing changes: the bytes of the last group decide.
        (
            &[Same; 8],
            &[
                &[0],
                &[],
                &[],
                &[],
                &[2, 1],
                &[],
                &[4, 3],
                &[],
                &[6, 5],
                &[8, 7],
            ],
        ),
        // Everything changes: the bytes decide without a wait.
        (
            &[Cut; 6],
            &[&[0], &[], &[2, 1], &[], &[4, 3], &[], &[6, 5], &[]],
        ),
        // One changed picture inside the run does not end it.
        (
            &[Patch, Flash, Patch, Patch],
            &[&[0], &[], &[], &[], &[4, 2, 1, 3], &[]],
        ),
        // A cut where the run would end splits it.
        (
            &[Patch, Patch, Patch, Cut, Patch, Patch],
            &[&[0], &[], &[], &[], &[2, 1], &[4, 3], &[], &[6, 5]],
        ),
        // A cut inside the run splits it one picture later.
        (
            &[Patch, Cut, Patch, Patch],
            &[&[0], &[], &[], &[2, 1], &[], &[4, 3]],
        ),
    ];
    for (steps, expected) in cases {
        let frames = changing_frames(steps);
        let mut streams = Vec::new();
        for threads in [1, 3] {
            let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
            let mut calls = Vec::new();
            for raw in &frames {
                calls.push(encoder.encode(raw_picture(raw, 96, 64)).unwrap());
            }
            calls.push(encoder.finish().unwrap());
            let order: Vec<Vec<_>> = calls
                .iter()
                .map(|units| units.iter().map(|unit| unit.presentation).collect())
                .collect();
            assert_eq!(order, expected, "{steps:?}, {threads} threads");
            streams.push(calls);
        }
        let units: Vec<_> = streams[0].iter().flatten().collect();
        for (a, b) in units.iter().zip(streams[1].iter().flatten()) {
            assert_eq!(a.nals, b.nals);
            assert_eq!(a.reconstruction, b.reconstruction);
        }
        let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
        let mut shown = units.clone();
        shown.sort_by_key(|unit| unit.presentation);
        for (decoded, unit) in decoded_pictures(&nals).iter().zip(shown) {
            assert_eq!(decoded, &unit.reconstruction, "{steps:?}");
        }
    }
}

#[test]
fn a_failed_split_of_a_waiting_run_changes_no_sequence_state() {
    use Step::{Cut, Patch};
    let mut s = settings(96, 64, 26);
    s.gop = Gop::Fixed { idr_interval: 32 };
    let frames = changing_frames(&[Patch, Patch, Patch, Cut, Patch, Patch, Patch, Patch]);
    let call = |encoder: &mut Encoder, t: usize| match frames.get(t) {
        Some(raw) => encoder.encode(raw_picture(raw, 96, 64)),
        None => encoder.finish(),
    };
    for (main, share) in [(true, 1), (false, 4)] {
        MAIN_PROFILE.set(main);
        let mut control = Encoder::with_threads(s, Limits::default(), 1).unwrap();
        let mut encoder = Encoder::with_threads(s, Limits::default(), 3).unwrap();
        let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>() as u64;
        let (mut total, mut splits) = (0, 0);
        for t in 0..=frames.len() {
            let expected = call(&mut control, t).unwrap();
            if expected.first().is_some_and(|u| u.presentation < t as u64) && t < frames.len() {
                splits += 1;
            }
            for coded in 0..expected.len() {
                encoder.limits.total_bytes =
                    total + expected[..coded].iter().map(size).sum::<u64>() / share;
                assert_eq!(call(&mut encoder, t).unwrap_err(), Error::Limit);
                encoder.limits.total_bytes = Limits::default().total_bytes;
            }
            let units = call(&mut encoder, t).unwrap();
            assert_eq!(units.len(), expected.len());
            for (a, b) in units.iter().zip(&expected) {
                assert_eq!(a.nals, b.nals);
                assert_eq!(a.reconstruction, b.reconstruction);
                assert_eq!(a.presentation, b.presentation);
                total += size(a);
            }
        }
        assert!(splits > 0);
    }
}

#[test]
fn a_longer_b_run_with_a_picture_past_the_access_unit_limit_is_coded_as_shorter_ones() {
    // Each picture has one more new macroblock in its top row.
    let mut frames = changing_frames(&[Step::Cut]);
    let new = frames.pop().unwrap();
    for t in 1..5 {
        let mut frame = frames[0].clone();
        for y in 0..16 {
            frame[y * 96..y * 96 + t * 16].copy_from_slice(&new[y * 96..y * 96 + t * 16]);
        }
        frames.push(frame);
    }
    let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
    let order = |units: &[AccessUnit]| units.iter().map(|u| u.presentation).collect::<Vec<_>>();
    // Inside the sequence, before an IDR picture, at the frame limit and in `finish`.
    for (interval, most, count, longer, shorter) in [
        (32, 32, 5, &[4, 2, 1, 3][..], &[2, 1][..]),
        (5, 32, 5, &[4, 2, 1, 3], &[2, 1, 4, 3]),
        (32, 5, 5, &[4, 2, 1, 3], &[2, 1, 4, 3]),
        (32, 32, 4, &[3, 1, 2], &[2, 1, 3]),
    ] {
        let mut s = settings(96, 64, 26);
        s.gop = Gop::Fixed {
            idr_interval: interval,
        };
        let limits = Limits {
            frames: most,
            ..Limits::default()
        };
        // Every picture but the last call's is coded or held first.
        let start = || {
            let mut encoder = Encoder::with_threads(s, limits, 2).unwrap();
            let mut units = Vec::new();
            for raw in &frames[..4] {
                units.extend(encoder.encode(raw_picture(raw, 96, 64)).unwrap());
            }
            assert_eq!(units.len(), 1);
            (encoder, units)
        };
        let call = |encoder: &mut Encoder| match frames[..count].get(4) {
            Some(raw) => encoder.encode(raw_picture(raw, 96, 64)),
            None => encoder.finish(),
        };
        let expected = call(&mut start().0).unwrap();
        assert_eq!(order(&expected), longer);
        let largest = size(&expected[0]);
        // Shorter groups need one access unit limit for each picture of the
        // group left in the sequence's.
        for (spare, order_of) in [(0, shorter), (1, longer)] {
            let (mut encoder, units) = start();
            let bytes: usize = units.iter().map(size).sum();
            encoder.limits.access_unit_bytes = largest - 1;
            encoder.limits.total_bytes = (bytes + (largest - 1) * longer.len() - spare) as u64;
            if let Ok(coded) = call(&mut encoder) {
                assert_eq!(order(&coded), order_of);
            } else {
                assert_eq!(spare, 1);
            }
        }
        let (mut fits, mut refused) = (0, 0);
        for limit in (largest / 4..largest).rev().step_by(16) {
            let (mut encoder, mut units) = start();
            encoder.limits.access_unit_bytes = limit;
            let coded = call(&mut encoder);
            encoder.limits.access_unit_bytes = limits.access_unit_bytes;
            let Ok(coded) = coded else {
                refused += 1;
                let retried = call(&mut encoder).unwrap();
                for (a, b) in retried.iter().zip(&expected) {
                    assert_eq!(a.nals, b.nals);
                    assert_eq!(a.reconstruction, b.reconstruction);
                }
                continue;
            };
            assert_eq!(refused, 0, "a lower limit than a refused one fits");
            assert_eq!(order(&coded), shorter);
            fits += 1;
            assert!(coded.iter().all(|unit| size(unit) <= limit));
            units.extend(coded);
            units.extend(encoder.finish().unwrap());
            let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
            units.sort_by_key(|unit| unit.presentation);
            let decoded = decoded_pictures(&nals);
            assert_eq!(decoded.len(), count);
            for (decoded, unit) in decoded.iter().zip(&units) {
                assert_eq!(decoded, &unit.reconstruction);
            }
        }
        assert!(fits > 0 && refused > 0);
    }
}

#[test]
fn a_group_whose_shorter_ones_hold_a_picture_past_the_access_unit_limit_is_coded_whole() {
    main_profile();
    use Step::{Cut, Flash, Same};
    let size = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
    let order = |units: &[AccessUnit]| units.iter().map(|u| u.presentation).collect::<Vec<_>>();
    // A flash fits as a B picture and not as a P picture. In still video the
    // rule makes it a P picture. Before a cut, the P picture four ahead fits
    // only when coded for size: inside the sequence, before an IDR picture, at
    // the frame limit and in `finish`. The last case has two B pictures.
    let still = [Same, Same, Same, Flash, Same, Same, Same, Same];
    let cut = [Same, Cut, Same, Flash, Same, Cut, Same, Same, Same];
    let short = [Same, Cut, Same, Flash, Cut];
    let two = [Same, Flash, Cut, Same, Same];
    for (steps, interval, most, at, free, whole) in [
        (&still[..], 32, 32, 6, &[4, 3][..], &[6, 4, 3, 5][..]),
        (&cut[..], 32, 32, 6, &[6, 4, 3, 5], &[6, 4, 3, 5]),
        (&cut[..6], 7, 32, 6, &[6, 4, 3, 5], &[6, 4, 3, 5]),
        (&cut[..6], 32, 7, 6, &[6, 4, 3, 5], &[6, 4, 3, 5]),
        (&short[..], 32, 32, 6, &[5, 3, 4], &[5, 3, 4]),
        (&two[..], 32, 32, 3, &[2, 1], &[3, 1, 2]),
    ] {
        let mut frames = changing_frames(steps);
        for sample in frames.iter_mut().flat_map(|f| &mut f[..96 * 64]) {
            *sample = 96 + *sample / 24;
        }
        if let Some(last) = steps.iter().rposition(|step| *step == Cut) {
            // The last cut is to a noisy ramp, which costs less than the flash
            // and still less when coded for size.
            for (at, sample) in frames[last + 1..]
                .iter_mut()
                .flat_map(|f| f[..96 * 64].iter_mut().enumerate())
            {
                let noise = (at as u32 + 1).wrapping_mul(2_654_435_761) >> 24;
                *sample = (40 + at % 96 + at / 192 + noise as usize % 6) as u8;
            }
        }
        let mut s = settings(96, 64, 26);
        s.gop = Gop::Fixed {
            idr_interval: interval,
        };
        let limits = Limits {
            frames: most,
            ..Limits::default()
        };
        let encode = |cap: usize| {
            let mut encoder = Encoder::with_threads(s, limits, 2).unwrap();
            let mut calls = Vec::new();
            for picture in 0..=frames.len() {
                if picture == at {
                    encoder.limits.access_unit_bytes = cap;
                }
                calls.push(match frames.get(picture) {
                    Some(raw) => encoder.encode(raw_picture(raw, 96, 64)).unwrap(),
                    None => encoder.finish().unwrap(),
                });
            }
            calls
        };
        let calls = encode(limits.access_unit_bytes);
        assert_eq!(order(&calls[at]), free);
        // Coding the flash for size does not make it fit.
        let cap = size(&calls[at][0]) * 19 / 20;
        let calls = encode(cap);
        assert_eq!(order(&calls[at]), whole);
        assert!(calls[at..].iter().flatten().all(|unit| size(unit) <= cap));
        let mut units: Vec<_> = calls.into_iter().flatten().collect();
        let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
        units.sort_by_key(|unit| unit.presentation);
        let decoded = decoded_pictures(&nals);
        assert_eq!(decoded.len(), frames.len());
        for (decoded, unit) in decoded.iter().zip(&units) {
            assert_eq!(decoded, &unit.reconstruction);
        }
    }
}

#[test]
fn runs_of_three_b_pictures_match_every_worker_count_and_decode_to_the_reconstruction() {
    let (width, height) = (96, 64);
    for kind in [0, 4, 5] {
        let mut s = settings(width, height, 26);
        s.gop = Gop::Fixed { idr_interval: 32 };
        s.deblocking = Deblocking::Enabled;
        let mut streams = Vec::new();
        for threads in [1, 2, 3, 8] {
            let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
            let mut units = Vec::new();
            for t in 0..18 {
                let raw = moving_frame(kind, width, height, t);
                units.extend(encoder.encode(raw_picture(&raw, width, height)).unwrap());
            }
            units.extend(encoder.finish().unwrap());
            streams.push(units);
        }
        let units = &streams[0];
        for other in &streams[1..] {
            assert_eq!(other.len(), units.len());
            for (a, b) in units.iter().zip(other) {
                assert_eq!(a.nals, b.nals);
                assert_eq!(a.reconstruction, b.reconstruction);
                assert_eq!(a.presentation, b.presentation);
            }
        }
        let (mut run, mut longest) = (0, 0);
        for unit in units {
            if slice_header(unit.nals.last().unwrap()).0 == 6 {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
        let mut expected: Vec<_> = units.iter().collect();
        expected.sort_by_key(|unit| unit.presentation);
        let decoded = decoded_pictures(&nals);
        assert_eq!(decoded.len(), expected.len());
        for (picture, unit) in decoded.iter().zip(expected) {
            assert_eq!(picture, &unit.reconstruction, "kind {kind}");
        }
        assert_eq!(longest, crate::api::B_PICTURES, "kind {kind}");
        assert!(
            units
                .iter()
                .any(|unit| unit.nals.last().unwrap()[0] == 0x41),
            "kind {kind}"
        );
    }
}

/// A picture of `kind` 0 whose content repeats every three pictures, as the
/// original, its negative or shifted, so that the nearest reference picture
/// of a P picture rarely matches and an older one does.
fn cycling_frame(width: usize, height: usize, t: usize) -> Vec<u8> {
    let base = moving_frame(0, width, height, 0);
    match t % 3 {
        0 => base,
        1 => base.iter().map(|&v| 255 - v).collect(),
        _ => moving_frame(0, width, height, 1),
    }
}

#[test]
fn p_pictures_predict_from_older_reference_pictures_and_decode_to_the_reconstruction() {
    let (width, height) = (96, 64);
    let mut s = settings(width, height, 28);
    s.gop = Gop::Fixed { idr_interval: 32 };
    s.deblocking = Deblocking::Enabled;
    let mut streams = Vec::new();
    let mut indices = std::collections::BTreeSet::new();
    let mut active = std::collections::BTreeSet::new();
    for threads in [1, 3] {
        let mut encoder = Encoder::with_threads(s, Limits::default(), threads).unwrap();
        assert_eq!(encoder.reference_frames(), crate::api::REFERENCES as u32);
        let mut units = Vec::new();
        for t in 0..25 {
            let raw = cycling_frame(width, height, t);
            let coded = encoder.encode(raw_picture(&raw, width, height)).unwrap();
            if let Some(first) = coded.first()
                && slice_header(first.nals.last().unwrap()).0 == 5
            {
                for mb in encoder.previous_motion.iter().filter(|mb| !mb.intra) {
                    indices.extend(mb.refs[0].iter().copied());
                }
                active.insert(slice_active(first.nals.last().unwrap()));
            }
            units.extend(coded);
        }
        units.extend(encoder.finish().unwrap());
        streams.push(units);
    }
    let units = &streams[0];
    for (a, b) in units.iter().zip(&streams[1]) {
        assert_eq!(a.nals, b.nals);
        assert_eq!(a.reconstruction, b.reconstruction);
    }
    assert!(indices.iter().any(|&index| index > 0), "{indices:?}");
    assert!(
        active.contains(&(crate::api::REFERENCES as u32)),
        "{active:?}"
    );
    let nals: Vec<_> = units.iter().flat_map(|unit| unit.nals.clone()).collect();
    let mut expected: Vec<_> = units.iter().collect();
    expected.sort_by_key(|unit| unit.presentation);
    let decoded = decoded_pictures(&nals);
    assert_eq!(decoded.len(), expected.len());
    for (picture, unit) in decoded.iter().zip(expected) {
        assert_eq!(picture, &unit.reconstruction);
    }
}

/// The num_ref_idx_l0_active of a P slice, read from its header.
fn slice_active(nal: &[u8]) -> u32 {
    let mut r = nal_reader(nal);
    assert_eq!((r.ue(), r.ue()), (0, 5));
    r.ue();
    r.u(4);
    r.u(crate::syntax::POC_LSB_BITS);
    if r.bit() == 1 { r.ue() + 1 } else { 1 }
}
