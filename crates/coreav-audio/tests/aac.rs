//! AAC LC through the pipeline, with the opt-in feature `aac`
//! (`docs/design/audio-decode.md`, "AAC-LC"), on Matroska files built
//! here from frames written here: noise bands (whose samples depend on
//! the packet and its position), damaged packets, thread counts, limits
//! and the refusals of HE-AAC.

#![cfg(feature = "aac")]
#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use core::ops::Range;
use coreav_audio::{
    Codec, Error, LimitKind, Limits, Options, OutputFormat, SampleFormat, Sink, Summary, Warning,
    decode,
};
use coreav_isobmff::SliceSource;

#[derive(Default)]
struct Keep {
    format: Option<OutputFormat>,
    wanted: Option<Range<u64>>,
    bytes: Vec<u8>,
}

impl Sink for Keep {
    fn start(&mut self, format: &OutputFormat) -> Result<(), Error> {
        self.format = Some(*format);
        Ok(())
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.bytes.extend_from_slice(samples);
        Ok(())
    }
    fn wanted(&self) -> Range<u64> {
        self.wanted.clone().unwrap_or(0..u64::MAX)
    }
}

/// Writes bits most significant first.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: u32, n: u32) {
        for i in (0..n).rev() {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            let bit = ((value >> i) & 1) as u8;
            *self.bytes.last_mut().unwrap() |= bit << (7 - self.used % 8);
            self.used += 1;
        }
    }
}

/// A small generator for the test streams.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }
}

/// An `AudioSpecificConfig`: AAC LC at 44.1 kHz, frames of 1,024.
fn config(object_type: u32, channel_configuration: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.put(object_type, 5);
    bits.put(4, 4);
    bits.put(channel_configuration, 4);
    bits.put(0, 3);
    bits.bytes
}

/// One long-window `individual_channel_stream()`: `noise` bands coded as
/// noise (codebook 13), each band's energy the first's, or no bands.
fn ics(bits: &mut Bits, rng: &mut Rng, noise: u32) {
    bits.put(100, 8); // global_gain
    bits.put(0, 1); // ics_reserved_bit
    bits.put(0, 2); // ONLY_LONG_SEQUENCE
    bits.put(rng.next() & 1, 1); // window_shape
    bits.put(noise, 6); // max_sfb
    bits.put(0, 1); // predictor_data_present
    if noise > 0 {
        bits.put(13, 4); // sect_cb
        let mut left = noise;
        while left >= 31 {
            bits.put(31, 5);
            left -= 31;
        }
        bits.put(left, 5);
        // The first energy, 9 bits; the others the same (Huffman 0).
        bits.put(280 + rng.next() % 16, 9);
        for _ in 1..noise {
            bits.put(0, 1);
        }
    }
    bits.put(0, 3); // pulse, TNS and gain control data absent
}

/// A `raw_data_block()` of one SCE (one channel) or one CPE (two), its
/// channels' bands noise or silent, then optionally a fill element whose
/// payload is SBR data.
fn frame(rng: &mut Rng, channels: u32, noise: bool, sbr: bool) -> Vec<u8> {
    let mut bits = Bits::default();
    let bands = if noise { 40 } else { 0 };
    if channels == 1 {
        bits.put(0, 3); // ID_SCE
        bits.put(0, 4);
        ics(&mut bits, rng, bands);
    } else {
        bits.put(1, 3); // ID_CPE
        bits.put(0, 4);
        bits.put(0, 1); // common_window
        ics(&mut bits, rng, bands);
        ics(&mut bits, rng, bands);
    }
    if sbr {
        bits.put(6, 3); // ID_FIL
        bits.put(2, 4); // count
        bits.put(0xd, 4); // EXT_SBR_DATA
        bits.put(0, 12);
    }
    bits.put(7, 3); // ID_END
    bits.bytes
}

/// `count` frames: mostly noise, some silent, every 97th damaged (cut
/// short or overwritten).
fn stream(count: usize, channels: u32, seed: u64) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|i| {
            let mut frame = frame(&mut rng, channels, i % 7 != 3, false);
            if i % 97 == 50 {
                if i % 2 == 0 {
                    frame.truncate(3);
                } else {
                    for b in frame.iter_mut().skip(2) {
                        *b = rng.next() as u8;
                    }
                }
            }
            frame
        })
        .collect()
}

/// `count` frames of one SCE, each followed by up to two coupling channels
/// of it, which other frames lack: independently switched or not, their
/// bands noise.
fn coupled_stream(count: usize, seed: u64) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let mut bits = Bits::default();
            bits.put(0, 3); // ID_SCE
            bits.put(0, 4);
            ics(&mut bits, &mut rng, 0);
            for tag in 0..rng.next() % 3 {
                bits.put(2, 3); // ID_CCE
                bits.put(tag, 4);
                bits.put(u32::from(rng.next() % 4 != 0), 1); // ind_sw_cce_flag
                bits.put(0, 3); // num_coupled_elements
                bits.put(0, 1); // cc_target_is_cpe
                bits.put(0, 4); // cc_target_tag_select
                bits.put(1, 1); // cc_domain
                bits.put(0, 1); // gain_element_sign
                bits.put(0, 2); // gain_element_scale
                ics(&mut bits, &mut rng, 12);
            }
            bits.put(7, 3); // ID_END
            bits.bytes
        })
        .collect()
}

fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.push(0x01);
    out.extend_from_slice(&(payload.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(payload);
    out
}

fn uint(id: &[u8], value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

/// A Matroska file with one audio track (`CodecPrivate` when `private` is
/// given) and one SimpleBlock per frame.
fn matroska(codec_id: &str, private: Option<&[u8]>, channels: u64, frames: &[Vec<u8>]) -> Vec<u8> {
    let mut header = Vec::new();
    header.extend(uint(&[0x42, 0x86], 1));
    header.extend(uint(&[0x42, 0xF7], 1));
    header.extend(uint(&[0x42, 0xF2], 4));
    header.extend(uint(&[0x42, 0xF3], 8));
    header.extend(element(&[0x42, 0x82], b"matroska"));
    header.extend(uint(&[0x42, 0x87], 4));
    header.extend(uint(&[0x42, 0x85], 2));
    let mut file = element(&[0x1A, 0x45, 0xDF, 0xA3], &header);
    let info = uint(&[0x2A, 0xD7, 0xB1], 1_000_000);
    let mut audio = element(&[0xB5], &44_100f64.to_be_bytes());
    audio.extend(uint(&[0x9F], channels));
    let mut entry = uint(&[0xD7], 1);
    entry.extend(uint(&[0x73, 0xC5], 1));
    entry.extend(uint(&[0x83], 2));
    entry.extend(element(&[0x86], codec_id.as_bytes()));
    if let Some(private) = private {
        entry.extend(element(&[0x63, 0xA2], private));
    }
    entry.extend(element(&[0xE1], &audio));
    let tracks = element(&[0x16, 0x54, 0xAE, 0x6B], &element(&[0xAE], &entry));
    let mut cluster = uint(&[0xE7], 0);
    for frame in frames {
        let mut block = vec![0x81, 0x00, 0x00, 0x80];
        block.extend_from_slice(frame);
        cluster.extend(element(&[0xA3], &block));
    }
    let mut segment = element(&[0x15, 0x49, 0xA9, 0x66], &info);
    segment.extend(tracks);
    segment.extend(element(&[0x1F, 0x43, 0xB6, 0x75], &cluster));
    file.extend(element(&[0x18, 0x53, 0x80, 0x67], &segment));
    file
}

fn aac_file(channels: u32, frames: &[Vec<u8>]) -> Vec<u8> {
    matroska(
        "A_AAC",
        Some(&config(2, channels)),
        u64::from(channels),
        frames,
    )
}

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

/// An `esds` payload (ISO/IEC 14496-1 7.2.6.5, 7.2.6.6) with the
/// `objectTypeIndication` `object_type` and the `DecoderSpecificInfo`
/// `specific`; `truncated` ends its `ES_Descriptor` inside the
/// `DecoderConfigDescriptor`.
fn esds(object_type: u8, specific: Option<&[u8]>, truncated: bool) -> Vec<u8> {
    let mut decoder = vec![object_type, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    if let Some(specific) = specific {
        decoder.extend([5, specific.len() as u8]);
        decoder.extend_from_slice(specific);
    }
    let mut es = vec![0, 1, 0, 4, decoder.len() as u8];
    es.extend(decoder);
    es.extend([6, 1, 2]);
    let len = if truncated { 3 + 2 + 5 } else { es.len() };
    [vec![0, 0, 0, 0, 3, len as u8], es].concat()
}

/// An M4A file of stereo 44.1 kHz `frames` whose `mp4a` sample entry
/// carries the `esds` payload `esds`.
fn mp4(esds: &[u8], frames: &[Vec<u8>]) -> Vec<u8> {
    stated_mp4(esds, frames, &Stated::new(frames))
}

/// What the tables of an MP4 file state about its frames.
struct Stated {
    timescale: u32,
    durations: Vec<u32>,
    sizes: Vec<u32>,
    /// Segment durations at 44.1 kHz and media times.
    edits: Vec<(u32, i32)>,
}

impl Stated {
    fn new(frames: &[Vec<u8>]) -> Self {
        Self {
            timescale: 44_100,
            durations: vec![1024; frames.len()],
            sizes: frames.iter().map(|f| f.len() as u32).collect(),
            edits: Vec::new(),
        }
    }
}

/// [`mp4`], with tables that state `stated`.
fn stated_mp4(esds: &[u8], frames: &[Vec<u8>], stated: &Stated) -> Vec<u8> {
    let count = frames.len() as u32;
    let total = stated
        .durations
        .iter()
        .fold(0u32, |sum, d| sum.wrapping_add(*d));
    let ftyp = bx(b"ftyp", b"M4A \0\0\0\0isom");
    let mdat = bx(b"mdat", &frames.concat());
    let offset = (ftyp.len() + 8) as u32;
    let matrix: Vec<u8> = [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    let mut mvhd = vec![0u8; 12];
    mvhd.extend_from_slice(&44_100u32.to_be_bytes());
    mvhd.extend_from_slice(&total.to_be_bytes());
    mvhd.extend_from_slice(&[0, 1, 0, 0, 1, 0]);
    mvhd.extend_from_slice(&[0; 10]);
    mvhd.extend_from_slice(&matrix);
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes());
    let mut tkhd = vec![0, 0, 0, 3];
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&total.to_be_bytes());
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0, 0, 0, 0, 0x01, 0x00, 0, 0]);
    tkhd.extend_from_slice(&matrix);
    tkhd.extend_from_slice(&[0; 8]);
    let mut mdhd = vec![0u8; 12];
    mdhd.extend_from_slice(&stated.timescale.to_be_bytes());
    mdhd.extend_from_slice(&total.to_be_bytes());
    mdhd.extend_from_slice(&[0x55, 0xC4, 0, 0]);
    let mut hdlr = vec![0u8; 8];
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0; 13]);
    let mut entry = vec![0u8; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 8]);
    entry.extend_from_slice(&2u16.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0; 4]);
    entry.extend_from_slice(&(44_100u32 << 16).to_be_bytes());
    entry.extend(bx(b"esds", esds));
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd.extend(bx(b"mp4a", &entry));
    let mut stts = vec![0; 4];
    stts.extend_from_slice(&count.to_be_bytes());
    for duration in &stated.durations {
        stts.extend_from_slice(&1u32.to_be_bytes());
        stts.extend_from_slice(&duration.to_be_bytes());
    }
    let mut stsc = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];
    stsc.extend_from_slice(&count.to_be_bytes());
    stsc.extend_from_slice(&1u32.to_be_bytes());
    let mut stsz = vec![0u8; 8];
    stsz.extend_from_slice(&count.to_be_bytes());
    for size in &stated.sizes {
        stsz.extend_from_slice(&size.to_be_bytes());
    }
    let mut stco = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stco.extend_from_slice(&offset.to_be_bytes());
    let stbl = [
        bx(b"stsd", &stsd),
        bx(b"stts", &stts),
        bx(b"stsc", &stsc),
        bx(b"stsz", &stsz),
        bx(b"stco", &stco),
    ]
    .concat();
    let dref = [&[0u8, 0, 0, 0, 0, 0, 0, 1][..], &bx(b"url ", &[0, 0, 0, 1])].concat();
    let minf = [
        bx(b"smhd", &[0; 8]),
        bx(b"dinf", &bx(b"dref", &dref)),
        bx(b"stbl", &stbl),
    ]
    .concat();
    let mdia = [bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr), bx(b"minf", &minf)].concat();
    let mut elst = vec![0; 4];
    elst.extend_from_slice(&(stated.edits.len() as u32).to_be_bytes());
    for (duration, time) in &stated.edits {
        elst.extend_from_slice(&duration.to_be_bytes());
        elst.extend_from_slice(&time.to_be_bytes());
        elst.extend_from_slice(&[0, 1, 0, 0]);
    }
    let edts = match stated.edits.is_empty() {
        true => Vec::new(),
        false => bx(b"edts", &bx(b"elst", &elst)),
    };
    let trak = [bx(b"tkhd", &tkhd), edts, bx(b"mdia", &mdia)].concat();
    let moov = [bx(b"mvhd", &mvhd), bx(b"trak", &trak)].concat();
    [ftyp, mdat, bx(b"moov", &moov)].concat()
}

fn decode_with(file: &[u8], threads: usize, limits: &Limits) -> Result<(Summary, Vec<u8>), Error> {
    let mut sink = Keep::default();
    let options = Options {
        threads,
        format: SampleFormat::F32,
        ..Options::default()
    };
    let summary = decode(SliceSource::new(file), &options, limits, &mut sink)?;
    Ok((summary, sink.bytes))
}

fn samples(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

#[test]
fn decodes_noise_bands_and_conceals_damaged_packets() {
    let frames = stream(400, 2, 1);
    let (summary, bytes) = decode_with(&aac_file(2, &frames), 1, &Limits::default()).unwrap();
    assert_eq!(summary.stream.codec, Codec::Aac);
    assert_eq!(summary.stream.sample_rate, 44_100);
    assert_eq!(summary.output.channel_mask, 0x3);
    assert_eq!(summary.packets, 400);
    assert_eq!(summary.samples, 400 * 1024);
    let damaged = (0..400).filter(|i| i % 97 == 50).count() as u64;
    assert!(
        summary
            .warnings
            .iter()
            .any(|w| matches!(w, Warning::Concealed { packets, .. } if *packets == damaged)),
        "{:?}",
        summary.warnings
    );
    let x = samples(&bytes);
    let loud = x.iter().filter(|v| v.abs() > 1e-4).count();
    assert!(loud > x.len() / 4, "{loud} of {}", x.len());
}

#[test]
fn bytes_after_the_last_element_are_damage_only_in_a_strict_decode() {
    let mut frames: Vec<_> = stream(8, 2, 1);
    let decode = |frames: &[Vec<u8>], strict: bool| {
        let options = Options {
            strict,
            ..Options::default()
        };
        let limits = Limits {
            max_decode_errors: 0,
            ..Limits::default()
        };
        let file = aac_file(2, frames);
        let mut sink = Keep::default();
        let summary = decode(SliceSource::new(&file), &options, &limits, &mut sink);
        summary.map(|summary| (summary.warnings, sink.bytes))
    };
    let clean = decode(&frames, false).unwrap();
    assert_eq!(decode(&frames, true).unwrap(), clean);
    // A silent frame: the noise of the others follows from their bytes.
    frames[3].push(0);
    assert_eq!(decode(&frames, false).unwrap(), clean);
    assert!(decode(&frames, true).is_err());
}

#[test]
fn a_tns_order_above_the_maximum_is_damage_only_in_a_strict_decode() {
    for (order, sound) in [(12, true), (13, false)] {
        let mut bits = Bits::default();
        bits.put(0, 3); // ID_SCE
        bits.put(0, 4);
        bits.put(100, 8); // global_gain
        bits.put(0, 11); // ics_info() of a long window without bands
        bits.put(0, 1); // pulse_data_present
        bits.put(1, 1); // tns_data_present
        bits.put(1, 2); // n_filt
        bits.put(0, 1); // coef_res: 3 bits
        bits.put(4, 6); // length
        bits.put(order, 5);
        bits.put(0, 2); // direction, coef_compress
        for _ in 0..order {
            bits.put(1, 3);
        }
        bits.put(0, 1); // gain_control_data_present
        bits.put(7, 3); // ID_END
        let file = aac_file(1, &[bits.bytes]);
        for strict in [false, true] {
            let options = Options {
                strict,
                ..Options::default()
            };
            let limits = Limits {
                max_decode_errors: 0,
                ..Limits::default()
            };
            let decoded = decode(
                SliceSource::new(&file),
                &options,
                &limits,
                &mut Keep::default(),
            );
            assert_eq!(decoded.is_ok(), sound || !strict, "order {order}, {strict}");
        }
    }
}

#[test]
fn elements_beyond_the_configuration_are_damage_only_in_a_strict_decode() {
    type Extra = fn(&mut Bits);
    let nothing: Extra = |_| {};
    let coupling: Extra = |bits| {
        bits.put(2, 3); // ID_CCE
        bits.put(0, 4);
        bits.put(1, 1); // ind_sw_cce_flag
        bits.put(0, 3); // num_coupled_elements
        bits.put(0, 5); // cc_target_is_cpe, cc_target_tag_select
        bits.put(1, 1); // cc_domain
        bits.put(0, 3); // gain_element_sign, gain_element_scale
        ics(bits, &mut Rng(1), 0);
    };
    let program: Extra = |bits| {
        bits.put(5, 3); // ID_PCE
        bits.put(0, 4);
        bits.put(1, 2); // object_type
        bits.put(4, 4); // sampling_frequency_index
        bits.put(1, 4); // num_front_channel_elements
        bits.put(0, 20); // no other element and no mixdown
        bits.put(0, 5); // front_element_is_cpe, front_element_tag_select
        bits.put(0, (8 - bits.used % 8) % 8);
        bits.put(0, 8); // comment_field_bytes
    };
    let fill: Extra = |bits| {
        bits.put(6, 3); // ID_FIL
        bits.put(2, 4); // count
        bits.put(0, 16);
    };
    let dynamic_range: Extra = |bits| {
        bits.put(6, 3);
        bits.put(1, 4);
        bits.put(0xb, 4); // EXT_DYNAMIC_RANGE
        bits.put(0, 4);
    };
    let data: Extra = |bits| {
        bits.put(4, 3); // ID_DSE
        bits.put(0, 5); // element_instance_tag, data_byte_align_flag
        bits.put(1, 8); // count
        bits.put(0, 8);
    };
    for (name, tag, extra, sound) in [
        ("nothing more", 0, nothing, true),
        ("another tag", 1, nothing, false),
        ("a coupling channel", 0, coupling, false),
        ("a program configuration", 0, program, false),
        ("padding", 0, fill, true),
        ("dynamic range control", 0, dynamic_range, false),
        ("data", 0, data, true),
    ] {
        let mut bits = Bits::default();
        bits.put(0, 3); // ID_SCE
        bits.put(tag, 4);
        ics(&mut bits, &mut Rng(1), 0);
        extra(&mut bits);
        bits.put(7, 3); // ID_END
        let file = aac_file(1, &[bits.bytes]);
        for strict in [false, true] {
            let options = Options {
                strict,
                ..Options::default()
            };
            let limits = Limits {
                max_decode_errors: 0,
                ..Limits::default()
            };
            let decoded = decode(
                SliceSource::new(&file),
                &options,
                &limits,
                &mut Keep::default(),
            );
            assert_eq!(decoded.is_ok(), sound || !strict, "{name}, {strict}");
        }
    }
}

/// Noise bands depend on the packet's position as well as its bytes: the
/// same packet frame after frame decodes to different noise, not to a
/// periodic signal.
#[test]
fn a_repeated_packet_does_not_repeat_its_noise() {
    let mut rng = Rng(7);
    let packet = frame(&mut rng, 1, true, false);
    let frames = vec![packet; 6];
    let (_, bytes) = decode_with(&aac_file(1, &frames), 1, &Limits::default()).unwrap();
    let x = samples(&bytes);
    // Blocks 2 and 3 are each one frame's output plus its predecessor's
    // overlap, from identical packets.
    assert_ne!(x[2048..3072], x[3072..4096]);
}

#[test]
fn threads_write_the_same_bytes() {
    for (channels, seed) in [(1, 2), (2, 3)] {
        let file = aac_file(channels, &stream(1500, channels, seed));
        let (one, bytes) = decode_with(&file, 1, &Limits::default()).unwrap();
        for threads in [2, 3, 8] {
            let (summary, other) = decode_with(&file, threads, &Limits::default()).unwrap();
            assert_eq!(summary, one, "{channels} channels, {threads} threads");
            assert!(other == bytes, "{channels} channels, {threads} threads");
        }
    }
}

/// A job of the pool starts after packets it did not decode, and a coupling
/// channel can overlap with any of them: with none that had it, with one many
/// jobs before, or with silence after a damaged packet.
#[test]
fn threads_write_the_same_bytes_when_coupling_channels_come_and_go() {
    let info = esds(0x40, Some(&config(2, 1)), false);
    let limits = Limits::default();
    for seed in 1..=4 {
        let mut frames = coupled_stream(3000, seed);
        for damaged in [255, 256, 700, 1023] {
            frames[damaged].truncate(3);
        }
        // One frame in 400 with the channels, so whole jobs lack them.
        let mut rng = Rng(seed);
        let sparse: Vec<_> = (0..3000)
            .map(|i| match i % 400 {
                0 => frames[i].clone(),
                _ if i == 1500 => vec![0],
                _ => frame(&mut rng, 1, false, false),
            })
            .collect();
        for frames in [&frames, &sparse] {
            let file = mp4(&info, frames);
            let (one, bytes) = decode_with(&file, 1, &limits).unwrap();
            for threads in [2, 3, 8] {
                let (summary, other) = decode_with(&file, threads, &limits).unwrap();
                assert_eq!(summary, one, "seed {seed}, {threads} threads");
                assert!(other == bytes, "seed {seed}, {threads} threads");
            }
        }
    }
}

/// Sixteen coupling channels, the last eight independently switched, in the
/// first frame and in one more, at every place around the end of the second
/// job: also when only a job's last packet needs an earlier job.
#[test]
fn threads_write_the_same_bytes_when_the_last_packet_of_a_job_needs_an_earlier_one() {
    let info = esds(0x40, Some(&config(2, 1)), false);
    let limits = Limits::default();
    let mut rng = Rng(9);
    let mut coupled = |channels: u32| {
        let mut bits = Bits::default();
        bits.put(0, 3); // ID_SCE
        bits.put(0, 4);
        ics(&mut bits, &mut rng, 0);
        for tag in 0..channels {
            bits.put(2, 3); // ID_CCE
            bits.put(tag, 4);
            bits.put(u32::from(tag >= 8), 1); // ind_sw_cce_flag
            bits.put(0, 3 + 1 + 4); // one target: SCE 0
            bits.put(1, 1); // cc_domain
            bits.put(0, 1 + 2); // gain_element_sign, gain_element_scale
            ics(&mut bits, &mut rng, 12);
        }
        bits.put(7, 3); // ID_END
        bits.bytes
    };
    let (none, sixteen) = (coupled(0), coupled(16));
    for place in 480..512 {
        let mut frames = vec![none.clone(); 520];
        frames[0].clone_from(&sixteen);
        frames[place].clone_from(&sixteen);
        let file = mp4(&info, &frames);
        let (one, bytes) = decode_with(&file, 1, &limits).unwrap();
        let (summary, other) = decode_with(&file, 2, &limits).unwrap();
        assert_eq!(summary, one, "packet {place}");
        assert!(other == bytes, "packet {place}");
    }
}

/// A decoder takes coupling overlaps only of its own frame length: others
/// leave it as it was, and the right ones then continue the stream.
#[test]
fn coupling_overlaps_of_another_frame_length_are_refused() {
    use coreav_aac::{Config, Decoder, Error};
    let limits = coreav_aac::Limits::default();
    let long = config(2, 1);
    let mut short = long.clone();
    short[1] |= 4; // frameLengthFlag
    let [long, short] = [long, short].map(|c| Config::parse(&c, &limits).unwrap());
    assert_eq!([long.frame_length(), short.frame_length()], [1024, 960]);
    let frames = coupled_stream(40, 1);
    let decode = |config: &Config| {
        let mut decoder = Decoder::new(config);
        let mut out = vec![0.0; config.frame_length()];
        for frame in &frames {
            decoder.decode(frame, &mut out).unwrap();
        }
        (decoder, out)
    };
    let plain = frame(&mut Rng(1), 1, false, false);
    let last = frames
        .iter()
        .rfind(|&frame| {
            let mut decoder = Decoder::new(&long);
            let mut out = vec![0.0; 1024];
            decoder.decode(&plain, &mut out).unwrap();
            decoder.pass_over();
            decoder.decode(frame, &mut out) == Err(Error::PassedOver)
        })
        .unwrap();
    let refused = Err(Error::Invalid("coupling overlaps of another frame length"));
    for (own, other) in [(&long, &short), (&short, &long)] {
        let (mut whole, mut expected) = decode(own);
        let (before, mut out) = decode(own);
        let wrong = decode(other).0;
        let mut part = Decoder::new(own);
        part.decode(&plain, &mut out).unwrap();
        part.pass_over();
        assert_eq!(part.take_over(wrong.coupling()), refused);
        assert_eq!(part.decode(last, &mut out), Err(Error::PassedOver));
        let mut merged = before.coupling().clone();
        assert_eq!(merged.take_over(wrong.coupling()), refused);

        part.reset();
        part.set_position(40);
        whole.set_position(40);
        part.decode(&plain, &mut out).unwrap();
        whole.decode(&plain, &mut expected).unwrap();
        part.pass_over();
        assert_eq!(part.take_over(&merged), Ok(()));
        part.decode(last, &mut out).unwrap();
        whole.decode(last, &mut expected).unwrap();
        assert!(out == expected);
    }
}

/// A sink that wants part of the output gets those samples of a whole
/// decode: from a frame's first sample, its last, and around a damaged
/// packet, on one thread, on several, and converted.
#[test]
fn part_of_a_stream_is_that_part_of_the_whole() {
    let frames = stream(200, 2, 9);
    let info = esds(0x40, Some(&config(2, 2)), false);
    let limits = Limits::default();
    let ranges = [
        0..1,
        0..5000,
        1023..1025,
        1024..1024,
        10_240..20_480,
        10_239..20_481,
        49 * 1024..52 * 1024,
        51 * 1024..51 * 1024 + 1,
        52 * 1024 + 7..u64::MAX,
        199 * 1024 + 1000..300 * 1024,
        200 * 1024..u64::MAX,
        1 << 40..u64::MAX,
    ];
    for file in [mp4(&info, &frames), aac_file(2, &frames)] {
        for (threads, sample_rate) in [(1, None), (3, None), (1, Some(48_000))] {
            let options = Options {
                threads,
                sample_rate,
                format: SampleFormat::F32,
                ..Options::default()
            };
            let part = |wanted: Option<Range<u64>>| {
                let mut sink = Keep {
                    wanted,
                    ..Keep::default()
                };
                let source = SliceSource::new(&file);
                let summary = decode(source, &options, &limits, &mut sink).unwrap();
                assert_eq!(summary.samples * 8, sink.bytes.len() as u64);
                sink.bytes
            };
            let whole = part(None);
            let samples = whole.len() as u64 / 8;
            for wanted in &ranges {
                let at = |n: u64| n.min(samples) as usize * 8;
                assert!(
                    part(Some(wanted.clone())) == whole[at(wanted.start)..at(wanted.end)],
                    "{wanted:?}, {threads} threads, {sample_rate:?}"
                );
            }
        }
    }
}

/// A coupling channel overlaps with the last frame that had it, which can
/// be any number of packets before the part, or with silence after a damaged
/// packet. The first such frame can come after samples were written.
#[test]
fn a_part_after_a_gap_in_a_coupling_channel_is_that_part_of_the_whole() {
    let mut frames = coupled_stream(80, 5);
    for damaged in [45, 61] {
        frames[damaged].truncate(3);
    }
    let file = mp4(&esds(0x40, Some(&config(2, 1)), false), &frames);
    let limits = Limits::default();
    let (summary, whole) = decode_with(&file, 1, &limits).unwrap();
    assert!(
        summary
            .warnings
            .iter()
            .any(|w| matches!(w, Warning::Concealed { packets: 2, .. })),
        "{:?}",
        summary.warnings
    );
    let options = Options {
        threads: 1,
        format: SampleFormat::F32,
        ..Options::default()
    };
    for (first, count) in (1..80).flat_map(|first| [(first, 1), (first, 12)]) {
        let last = (first + count).min(80);
        let mut sink = Keep {
            wanted: Some(first * 1024..last * 1024),
            ..Keep::default()
        };
        decode(SliceSource::new(&file), &options, &limits, &mut sink).unwrap();
        let (from, to) = (first as usize * 4096, last as usize * 4096);
        assert!(sink.bytes == whole[from..to], "packets {first} to {last}");
    }
}

/// Decodes `wanted` of `file` on one thread, or all of it.
fn decode_part(
    file: &[u8],
    wanted: Option<Range<u64>>,
    limits: &Limits,
) -> Result<(Summary, Vec<u8>), Error> {
    let mut sink = Keep {
        wanted,
        ..Keep::default()
    };
    let options = Options {
        threads: 1,
        format: SampleFormat::F32,
        ..Options::default()
    };
    let summary = decode(SliceSource::new(file), &options, limits, &mut sink)?;
    Ok((summary, sink.bytes))
}

/// A damaged packet lasts as long as the table states, so one before the part
/// moves it: by more than a frame, by less, or by nothing.
#[test]
fn a_part_after_damage_of_another_length_is_that_part_of_the_whole() {
    let mut frames = stream(60, 2, 13);
    let mut durations = vec![1024; 60];
    for (damaged, duration) in [(0, 3000), (12, 45_056), (25, 1), (26, 0), (40, 1024)] {
        frames[damaged].truncate(3);
        durations[damaged] = duration;
    }
    durations[33] = 500;
    let info = esds(0x40, Some(&config(2, 2)), false);
    let limits = Limits::default();
    for from in [0, 1, 13] {
        let stated = Stated {
            durations: durations[from..].to_vec(),
            ..Stated::new(&frames[from..])
        };
        let file = stated_mp4(&info, &frames[from..], &stated);
        let (summary, whole) = decode_part(&file, None, &limits).unwrap();
        for start in (1..summary.samples).step_by(701) {
            let wanted = start..(start + 1500).min(summary.samples);
            let (_, part) = decode_part(&file, Some(wanted.clone()), &limits).unwrap();
            let bytes = wanted.start as usize * 8..wanted.end as usize * 8;
            assert!(part == whole[bytes], "{wanted:?} from {from}");
        }
    }
}

/// Tables that contradict the packets, damage, and edits, at random: what
/// decodes as a whole decodes in part, to the same samples.
#[test]
fn parts_of_damaged_and_contradictory_files_are_parts_of_the_whole() {
    let info = esds(0x40, Some(&config(2, 2)), false);
    let all = stream(400, 2, 17);
    let limits = Limits {
        max_decode_errors: u64::MAX,
        ..Limits::default()
    };
    let mut rng = Rng(23);
    let mut compared = 0;
    for case in 0..600 {
        let count = 3 + rng.next() as usize % 30;
        let from = rng.next() as usize % (all.len() - count);
        let mut frames = all[from..from + count].to_vec();
        for _ in 0..rng.next() % 4 {
            let frame = &mut frames[rng.next() as usize % count];
            match rng.next() % 3 {
                0 => frame.truncate(3),
                1 => frame.fill(0xFF),
                _ => frame.clear(),
            }
        }
        let mut stated = Stated::new(&frames);
        if rng.next() % 3 == 0 {
            stated.timescale = [1, 1000, 22_050, 48_000, 90_000, u32::MAX][rng.next() as usize % 6];
        }
        for _ in 0..rng.next() % 4 {
            stated.durations[rng.next() as usize % count] =
                [0, 1, 512, 1023, 2048, 70_000, u32::MAX][rng.next() as usize % 7];
        }
        if rng.next() % 8 == 0 {
            stated.sizes[rng.next() as usize % count] =
                [1, 1 << 25, u32::MAX][rng.next() as usize % 3];
        }
        let time = |rng: &mut Rng| (rng.next() % 30_000) as i32;
        stated.edits = match rng.next() % 4 {
            0 => vec![(20_000, time(&mut rng))],
            1 => vec![(3000, -1), (9000, time(&mut rng))],
            2 => vec![(5000, 1024), (9000, 9000 + time(&mut rng))],
            _ => Vec::new(),
        };
        let file = stated_mp4(&info, &frames, &stated);
        let Ok((summary, whole)) = decode_part(&file, None, &limits) else {
            continue;
        };
        for _ in 0..4 {
            let start = u64::from(rng.next()) % (summary.samples + 2000);
            let wanted = start..start + u64::from(rng.next()) % 5000;
            let part = decode_part(&file, Some(wanted.clone()), &limits);
            let (part, bytes) = part.unwrap_or_else(|e| panic!("case {case}, {wanted:?}: {e}"));
            let at = |n: u64| n.min(summary.samples) as usize * 8;
            assert!(
                bytes == whole[at(wanted.start)..at(wanted.end)],
                "case {case}, {wanted:?}"
            );
            assert_eq!(part.samples * 8, bytes.len() as u64);
            compared += u32::from(!bytes.is_empty());
        }
    }
    assert!(compared > 1000, "{compared} parts with samples");
}

/// Where the file cannot be read is reported as in a whole decode, also when
/// that is among the packets passed over.
#[test]
fn a_part_past_the_end_of_a_cut_file_reports_where_it_ends() {
    let frames = stream(40, 2, 19);
    let mut stated = Stated::new(&frames);
    stated.sizes[25] = 1 << 24;
    let file = stated_mp4(&esds(0x40, Some(&config(2, 2)), false), &frames, &stated);
    let limits = Limits::default();
    let (whole, _) = decode_part(&file, None, &limits).unwrap();
    assert!(matches!(
        whole.warnings[..],
        [Warning::DemuxStopped {
            after_packets: 25,
            ..
        }]
    ));
    for first in [10, 24, 25, 26, 30, 60] {
        let wanted = Some(first * 1024..u64::MAX);
        let (part, bytes) = decode_part(&file, wanted, &limits).unwrap();
        assert_eq!(part.warnings, whole.warnings, "from packet {first}");
        assert_eq!(part.packets, 25, "from packet {first}");
        assert_eq!(bytes.len() as u64, 25u64.saturating_sub(first) * 8192);
    }
}

/// The packets before the damage are counted alike when threads still hold
/// some of them.
#[test]
fn threads_report_the_same_packet_where_a_cut_file_ends() {
    let frames = stream(700, 2, 23);
    for cut in [1, 255, 256, 257, 600] {
        let mut stated = Stated::new(&frames);
        stated.sizes[cut] = 1 << 24;
        let file = stated_mp4(&esds(0x40, Some(&config(2, 2)), false), &frames, &stated);
        for threads in [1, 2, 3, 8] {
            let (summary, _) = decode_with(&file, threads, &Limits::default()).unwrap();
            assert_eq!(summary.packets, cut as u64, "{threads} threads");
            assert!(
                matches!(
                    summary.warnings[..],
                    [Warning::DemuxStopped { after_packets, .. }, ..] if after_packets == cut as u64
                ),
                "{cut}, {threads} threads: {:?}",
                summary.warnings
            );
        }
    }
}

/// Packets past the last edit's end are not passed over either: nothing about
/// them is reported.
#[test]
fn a_part_past_an_edits_end_reads_no_further_than_the_whole() {
    let frames = stream(40, 2, 37);
    let mut stated = Stated::new(&frames);
    stated.sizes[25] = 1 << 24;
    stated.edits = vec![(10_000, 1024)];
    let file = stated_mp4(&esds(0x40, Some(&config(2, 2)), false), &frames, &stated);
    let limits = Limits::default();
    let (whole, _) = decode_part(&file, None, &limits).unwrap();
    assert!(whole.warnings.is_empty(), "{:?}", whole.warnings);
    let wanted = Some(30 * 1024..u64::MAX);
    let (part, bytes) = decode_part(&file, wanted, &limits).unwrap();
    assert!(bytes.is_empty());
    assert_eq!(
        (part.packets, part.warnings),
        (whole.packets, whole.warnings)
    );
}

/// A packet past the size limit ends the request when it is read: the first
/// of the part, and the one it overlaps with.
#[test]
fn a_part_that_needs_a_packet_past_the_size_limit_is_refused() {
    let mut frames = stream(40, 2, 29);
    frames[20].resize(20_000, 0);
    let file = mp4(&esds(0x40, Some(&config(2, 2)), false), &frames);
    let limits = Limits {
        max_packet_bytes: 19_999,
        ..Limits::default()
    };
    for (first, read) in [(18, false), (20, true), (21, true), (22, false)] {
        let wanted = Some(first * 1024..first * 1024 + 1);
        let refused = matches!(
            decode_part(&file, wanted, &limits),
            Err(Error::LimitExceeded(LimitKind::PacketBytes))
        );
        assert_eq!(refused, read, "from packet {first}");
    }
}

/// A sink that wants the output's first sample gets damage before an edit's
/// start reported.
#[test]
fn damage_before_an_edits_start_is_reported() {
    let mut frames = stream(40, 2, 31);
    frames[2].truncate(3);
    let stated = Stated {
        edits: vec![(20_000, 8 * 1024)],
        ..Stated::new(&frames)
    };
    let file = stated_mp4(&esds(0x40, Some(&config(2, 2)), false), &frames, &stated);
    let limits = Limits::default();
    let concealed = |wanted| {
        let (part, _) = decode_part(&file, Some(wanted), &limits).unwrap();
        part.warnings
            .iter()
            .any(|w| matches!(w, Warning::Concealed { packets: 1, .. }))
    };
    assert!(concealed(0..1024));
    assert!(!concealed(1..1024));
}

/// Packets that no wanted sample depends on are not decoded: damage in them
/// is not met.
#[test]
fn packets_outside_the_wanted_part_are_not_decoded() {
    let mut frames = stream(40, 2, 11);
    for damaged in [3, 30] {
        frames[damaged].truncate(3);
    }
    let file = mp4(&esds(0x40, Some(&config(2, 2)), false), &frames);
    let limits = Limits {
        max_decode_errors: 0,
        ..Limits::default()
    };
    let run = |wanted| {
        let mut sink = Keep {
            wanted: Some(wanted),
            ..Keep::default()
        };
        let options = Options::default();
        decode(SliceSource::new(&file), &options, &limits, &mut sink)
    };
    assert!(run(10 * 1024..20 * 1024).unwrap().warnings.is_empty());
    for wanted in [0..20 * 1024, 3 * 1024..5 * 1024, 10 * 1024..31 * 1024] {
        assert!(
            matches!(
                run(wanted.clone()),
                Err(Error::LimitExceeded(LimitKind::DecodeErrors))
            ),
            "{wanted:?}"
        );
    }
}

/// Every frame codes 1,024 samples per channel, so the output limit
/// bounds the work of any number of frames.
#[test]
fn a_flood_of_frames_stops_at_the_output_limit() {
    let mut rng = Rng(5);
    let frames: Vec<_> = (0..2000).map(|_| frame(&mut rng, 2, true, false)).collect();
    let limits = Limits {
        max_output_samples: 1_000_000,
        ..Limits::default()
    };
    for threads in [1, 4] {
        let mut sink = Keep::default();
        let options = Options {
            threads,
            format: SampleFormat::F32,
            ..Options::default()
        };
        let result = decode(
            SliceSource::new(&aac_file(2, &frames)),
            &options,
            &limits,
            &mut sink,
        );
        assert!(
            matches!(result, Err(Error::LimitExceeded(LimitKind::OutputSamples))),
            "{result:?}"
        );
        assert!(sink.bytes.len() / 4 <= 1_000_000);
    }
}

#[test]
fn a_configuration_past_max_channels_is_refused() {
    // Channel configuration 7: eight channels.
    let file = matroska("A_AAC", Some(&config(2, 7)), 8, &[vec![0xE0]]);
    let limits = Limits {
        max_channels: 6,
        ..Limits::default()
    };
    let result = decode_with(&file, 1, &limits);
    assert!(
        matches!(result, Err(Error::LimitExceeded(LimitKind::Channels))),
        "{result:?}"
    );
}

#[test]
fn he_aac_and_other_object_types_are_refused_by_name() {
    let mut rng = Rng(9);
    let frames = vec![frame(&mut rng, 2, true, false)];
    let named = |file: &[u8], want: &str| {
        let result = decode_with(file, 1, &Limits::default());
        assert!(
            matches!(&result, Err(Error::CodecNotDecoded(name)) if name == want),
            "{want}: {result:?}"
        );
    };
    // SBR signalled explicitly: object type 5.
    named(
        &matroska("A_AAC", Some(&config(5, 2)), 2, &frames),
        "HE-AAC (SBR)",
    );
    // Implicitly: an SBR payload in the first packet.
    let sbr = vec![frame(&mut rng, 2, true, true)];
    named(&aac_file(2, &sbr), "HE-AAC (SBR)");
    named(
        &matroska("A_AAC", Some(&config(1, 2)), 2, &frames),
        "AAC Main",
    );
    // Legacy codec IDs without a configuration.
    named(
        &matroska("A_AAC/MPEG4/LC/SBR", None, 2, &frames),
        "HE-AAC (SBR)",
    );
    named(&matroska("A_AAC/MPEG2/MAIN", None, 2, &frames), "AAC Main");
    // An SBR payload in a later packet ends the request.
    let mut later = stream(10, 2, 4);
    later.push(frame(&mut rng, 2, true, true));
    let result = decode_with(&aac_file(2, &later), 1, &Limits::default());
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
}

/// A legacy codec ID without `CodecPrivate`: the configuration comes from
/// the track's rate and channels.
#[test]
fn a_legacy_codec_id_decodes_from_the_tracks_rate_and_channels() {
    let frames = stream(20, 2, 6);
    let legacy = matroska("A_AAC/MPEG4/LC", None, 2, &frames);
    let (summary, bytes) = decode_with(&legacy, 1, &Limits::default()).unwrap();
    assert_eq!(summary.stream.channels, 2);
    assert_eq!(summary.stream.sample_rate, 44_100);
    let (_, configured) = decode_with(&aac_file(2, &frames), 1, &Limits::default()).unwrap();
    assert!(bytes == configured);
}

/// MP4 has no fallback configuration: a track without a usable
/// `DecoderSpecificInfo` is refused, and MPEG-2 AAC Main and SSR are
/// refused by their `objectTypeIndication` whatever the information says.
#[test]
fn an_mp4_track_needs_its_decoder_specific_info() {
    let frames = stream(20, 2, 6);
    let lc = config(2, 2);
    let (summary, bytes) = decode_with(
        &mp4(&esds(0x40, Some(&lc), false), &frames),
        1,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(summary.stream.codec, Codec::Aac);
    let (_, matroska) = decode_with(&aac_file(2, &frames), 1, &Limits::default()).unwrap();
    assert!(bytes == matroska);
    for (object_type, specific, truncated) in [
        (0x40, None, false),
        (0x40, Some(&[][..]), false),
        (0x40, Some(&lc[..]), true),
        (0x67, None, false),
    ] {
        let result = decode_with(
            &mp4(&esds(object_type, specific, truncated), &frames),
            1,
            &Limits::default(),
        );
        assert!(
            matches!(result, Err(Error::Invalid(_))),
            "{object_type:#x} {specific:?} {truncated}: {result:?}"
        );
    }
    for (object_type, specific, want) in [
        (0x66, None, "AAC Main"),
        (0x66, Some(&lc[..]), "AAC Main"),
        (0x68, None, "AAC SSR"),
        (0x68, Some(&lc[..]), "AAC SSR"),
    ] {
        let result = decode_with(
            &mp4(&esds(object_type, specific, false), &frames),
            1,
            &Limits::default(),
        );
        assert!(
            matches!(&result, Err(Error::CodecNotDecoded(name)) if name == want),
            "{want}: {result:?}"
        );
    }
}
