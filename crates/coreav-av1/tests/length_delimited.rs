//! The length-delimited format (Annex B) and operating points against an
//! independent reader and on hostile input: every short input reads as a
//! model of `leb128()` lengths does, and the published test vectors
//! (`COREAV_AV1_VECTORS`, as in `tests/vectors.rs`) decode the same when
//! rewritten in the format, drop exactly the layers outside an operating
//! point, and never panic, pass the memory limit or spoil a later key frame
//! when damaged.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use coreav_av1::{LengthDelimited, Limits, Obu, Parser, Picture, Row};
#[allow(dead_code, reason = "each test uses part of it")]
mod common;
use common::{ivf_packets, manifest};

const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        if n == 0 {
            0
        } else {
            (self.0 >> 11) as usize % n
        }
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// The units `data` holds, each a `leb128()` length of at most 8 bytes and
/// 32 bits (4.10.5) and that many bytes, and whether they fill it.
fn model(data: &[u8]) -> (Vec<&[u8]>, bool) {
    let (mut at, mut units) = (0, Vec::new());
    while at < data.len() {
        let coded = data[at..].iter().take(8);
        let Some(last) = coded.clone().position(|b| b & 0x80 == 0) else {
            return (units, false);
        };
        let size = coded
            .take(last + 1)
            .enumerate()
            .fold(0u128, |v, (i, b)| v | u128::from(b & 0x7f) << (7 * i));
        let start = at + last + 1;
        if size > u128::from(u32::MAX) || start as u128 + size > data.len() as u128 {
            return (units, false);
        }
        at = start + size as usize;
        units.push(&data[start..at]);
    }
    (units, true)
}

#[test]
fn every_short_input_reads_as_the_model_does() {
    const BYTES: [u8; 9] = [0, 1, 2, 3, 5, 0x7f, 0x80, 0x81, 0xff];
    for len in 0..=5u32 {
        for n in 0..BYTES.len().pow(len) {
            let data: Vec<u8> = (0..len)
                .map(|i| BYTES[n / BYTES.len().pow(i) % BYTES.len()])
                .collect();
            let (units, whole) = model(&data);
            let read: Vec<_> = LengthDelimited::obus(&data).collect();
            let good: Vec<&[u8]> = read.iter().flatten().copied().collect();
            assert_eq!(good, units, "{data:x?}");
            assert_eq!(read.iter().all(Result::is_ok), whole, "{data:x?}");
            assert!(read.len() <= units.len() + 1, "{data:x?}");
        }
    }
}

/// The OBUs of a temporal unit, without their size fields.
type Unit = Vec<Vec<u8>>;

fn kind(obu: &[u8]) -> u8 {
    obu.first().map_or(0, |header| header >> 3 & 15)
}

fn header_bytes(obu: &[u8]) -> usize {
    (1 + usize::from(obu[0] >> 2 & 1)).min(obu.len())
}

/// The OBUs of a packet, each of which has a size field.
fn split(packet: &[u8]) -> Unit {
    let (mut at, mut obus) = (0, Vec::new());
    while at < packet.len() {
        assert_ne!(packet[at] & 2, 0, "a vector's OBU without obu_size");
        let start = at + 1 + usize::from(packet[at] >> 2 & 1);
        let len = 1 + packet[start..].iter().position(|b| b & 0x80 == 0).unwrap();
        let size = packet[start..start + len]
            .iter()
            .enumerate()
            .fold(0, |v, (i, b)| v | usize::from(b & 0x7f) << (7 * i));
        let mut obu = packet[at..start].to_vec();
        obu[0] &= !2;
        obu.extend_from_slice(&packet[start + len..start + len + size]);
        obus.push(obu);
        at = start + len + size;
    }
    obus
}

/// `value` as `leb128()`, padded with zero groups to `pad` bytes.
fn leb128(mut value: usize, pad: usize) -> Vec<u8> {
    let mut out = vec![(value & 0x7f) as u8];
    value >>= 7;
    while value != 0 || out.len() < pad.min(8) {
        *out.last_mut().unwrap() |= 0x80;
        out.push((value & 0x7f) as u8);
        value >>= 7;
    }
    out
}

fn sized(obu: &[u8], pad: usize) -> Vec<u8> {
    let n = header_bytes(obu);
    let mut out = obu[..n].to_vec();
    out[0] |= 2;
    out.extend(leb128(obu.len() - n, pad));
    out.extend_from_slice(&obu[n..]);
    out
}

/// The units in the length-delimited format, with random frame units,
/// `obu_size` in half of the OBUs, and padded lengths and empty units.
fn length_delimited(units: &[Unit], rng: &mut Rng) -> Vec<u8> {
    let mut out = Vec::new();
    for obus in units {
        let (mut unit, mut frame) = (Vec::new(), Vec::new());
        for obu in obus {
            let bytes = if !obu.is_empty() && rng.one_in(2) {
                sized(obu, rng.below(9))
            } else {
                obu.clone()
            };
            frame.extend(leb128(bytes.len(), rng.below(9)));
            frame.extend(bytes);
            if rng.one_in(3) {
                unit.extend(leb128(frame.len(), rng.below(9)));
                unit.append(&mut frame);
            }
            if rng.one_in(6) {
                unit.push(0);
            }
        }
        unit.extend(leb128(frame.len(), 0));
        unit.append(&mut frame);
        out.extend(leb128(unit.len(), rng.below(9)));
        out.extend(unit);
    }
    out
}

/// The sequence header `obu` with operating points `idcs` in place of its
/// own; `None` for a reduced still picture header or one with timing info.
fn with_operating_points(obu: &[u8], idcs: &[u32]) -> Option<Vec<u8>> {
    let n = header_bytes(obu);
    let bits: Vec<u8> = obu[n..]
        .iter()
        .flat_map(|b| (0..8).rev().map(move |i| b >> i & 1))
        .collect();
    let value = |r: std::ops::Range<usize>| bits[r].iter().fold(0, |v, b| v << 1 | usize::from(*b));
    if bits[4] == 1 || bits[5] == 1 {
        return None;
    }
    let point = |at: usize| {
        let tier = usize::from(value(at + 12..at + 17) > 7);
        let end = at + 17 + tier;
        end + if bits[6] == 0 {
            0
        } else {
            1 + 4 * usize::from(bits[end])
        }
    };
    let rest = (0..1 + value(7..12)).fold(12, |at, _| point(at));
    let mut out = bits[..7].to_vec();
    let mut put = |v: u32, n: u32| out.extend((0..n).rev().map(|i| (v >> i & 1) as u8));
    put(idcs.len() as u32 - 1, 5);
    for &idc in idcs {
        put(idc, 12);
        for &bit in &bits[24..point(12)] {
            put(u32::from(bit), 1);
        }
    }
    out.extend_from_slice(&bits[rest..=bits.iter().rposition(|b| *b == 1)?]);
    let mut bytes = obu[..n].to_vec();
    bytes.extend(
        out.chunks(8)
            .map(|c| c.iter().enumerate().fold(0, |v, (i, b)| v | b << (7 - i))),
    );
    Some(bytes)
}

fn in_layer(obu: &[u8], temporal_id: usize, spatial_id: usize) -> Vec<u8> {
    let mut out = vec![obu[0] | 4, (temporal_id << 5 | spatial_id << 3) as u8];
    out.extend_from_slice(&obu[header_bytes(obu)..]);
    out
}

/// The units with operating points `idcs`, unit `n` in temporal layer
/// `n % 3`.
fn layered(units: &[Unit], idcs: &[u32]) -> Option<Vec<Unit>> {
    let layer = |(n, obus): (usize, &Unit)| {
        obus.iter()
            .map(|obu| match kind(obu) {
                SEQUENCE_HEADER => with_operating_points(obu, idcs),
                TEMPORAL_DELIMITER => Some(obu.clone()),
                _ => Some(in_layer(obu, n % 3, 0)),
            })
            .collect()
    };
    units.iter().enumerate().map(layer).collect()
}

fn samples(picture: &Picture) -> Vec<u16> {
    let mut out = Vec::new();
    for plane in 0..picture.planes() {
        for y in 0..picture.size(plane).unwrap().1 {
            match picture.row(plane, y).unwrap() {
                Row::Eight(row) => out.extend(row.iter().map(|s| u16::from(*s))),
                Row::High(row) => out.extend_from_slice(row),
            }
        }
    }
    out
}

fn shown(parser: &Parser, obu: &Obu) -> Option<Vec<u16>> {
    match obu {
        Obu::FrameHeader { shown } | Obu::TileGroup { shown, .. } => *shown,
        _ => None,
    }?;
    Some(samples(
        parser.picture().expect("a shown frame has samples"),
    ))
}

const LIMITS: Limits = Limits {
    max_width: 8192,
    max_height: 8192,
    max_pixels: 1 << 24,
    max_frame_bytes: u64::MAX,
    max_memory_bytes: 1 << 30,
};

fn frames(units: &[Unit]) -> Vec<Vec<u16>> {
    let mut parser = Parser::new(LIMITS);
    let mut out = Vec::new();
    for obu in units.iter().flatten() {
        let event = parser.read_obu(&sized(obu, 0)).unwrap().0;
        out.extend(shown(&parser, &event));
    }
    out
}

fn length_delimited_frames(data: &[u8], operating_point: usize) -> Vec<Vec<u16>> {
    let mut parser = Parser::new(LIMITS);
    parser.set_operating_point(operating_point);
    let mut out = Vec::new();
    for unit in LengthDelimited::temporal_units(data) {
        for obu in LengthDelimited::temporal_unit_obus(unit.unwrap()) {
            let event = parser.read_whole_obu(obu.unwrap()).unwrap();
            out.extend(shown(&parser, &event));
        }
    }
    out
}

#[expect(
    clippy::disallowed_methods,
    reason = "the reader reads no environment; the harness finds its vectors there"
)]
fn vectors_dir() -> PathBuf {
    std::env::var_os("COREAV_AV1_VECTORS")
        .expect("COREAV_AV1_VECTORS")
        .into()
}

/// The first units of every fourth IVF vector.
fn vectors() -> Vec<(String, Vec<Unit>)> {
    let dir = vectors_dir();
    manifest()
        .into_iter()
        .filter(|(name, _)| name.ends_with(".ivf"))
        .step_by(4)
        .map(|(name, _)| {
            let data = std::fs::read(dir.join(&name)).unwrap();
            let units = ivf_packets(&data).into_iter().take(4).map(split).collect();
            (name, units)
        })
        .collect()
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn rewritten_and_layered_vectors_decode_the_same() {
    let mut rng = Rng(0x9E37_79B9);
    let (mut rewritten, mut layers) = (0, 0);
    for (name, units) in vectors() {
        let want = frames(&units);
        assert!(!want.is_empty(), "{name}: no frames");
        let data = length_delimited(&units, &mut rng);
        assert!(length_delimited_frames(&data, 0) == want, "{name}");
        rewritten += 1;
        let Some(layered) = layered(&units, &[0x107, 0x103, 0x101]) else {
            continue;
        };
        let data = length_delimited(&layered, &mut rng);
        for op in [0, 3] {
            assert!(length_delimited_frames(&data, op) == want, "{name}: {op}");
        }
        for op in 1..3 {
            let mut parser = Parser::new(LIMITS);
            parser.set_operating_point(op);
            for (n, obu) in layered
                .iter()
                .enumerate()
                .flat_map(|(n, u)| u.iter().map(move |o| (n, o)))
            {
                let outside =
                    n % 3 > 2 - op && !matches!(kind(obu), SEQUENCE_HEADER | TEMPORAL_DELIMITER);
                let dropped = matches!(parser.read_whole_obu(obu), Ok(Obu::Dropped));
                assert_eq!(dropped, outside, "{name}: unit {n} at {op}");
            }
        }
        layers += 1;
    }
    println!("{rewritten} vectors rewritten, {layers} layered");
    assert!(rewritten >= 20 && layers >= 20);
}

/// A temporal delimiter, a 64x48 sequence header and a shown key frame.
const KEY_FRAME_UNIT: [&[u8]; 3] = [
    &[0x12, 0x00],
    &[0x0a, 0x06, 0x18, 0x15, 0x7f, 0xbc, 0x00, 0x08],
    &[0x32, 0x06, 0x12, 0x00, 0x00, 0x00, 0x00, 0x32],
];

/// A stream of spliced, layered, reordered and damaged units.
fn damaged(streams: &[Vec<Unit>], rng: &mut Rng) -> Vec<u8> {
    let mut units = streams[rng.below(streams.len())].clone();
    if rng.one_in(2) {
        units = layered(&units, &[0x307, 0x103, 0x202, 0]).unwrap_or(units);
    }
    for _ in 0..rng.below(4) {
        let other = &streams[rng.below(streams.len())];
        let unit = other[rng.below(other.len())].clone();
        let at = rng.below(units.len());
        if rng.one_in(2) {
            units.insert(at, unit);
        } else {
            let within = rng.below(units[at].len() + 1);
            units[at].splice(within..within, unit);
        }
    }
    for _ in 0..rng.below(5) {
        let at = rng.below(units.len());
        let obus = &mut units[at];
        if obus.is_empty() {
            continue;
        }
        let (i, j) = (rng.below(obus.len()), rng.below(obus.len()));
        match rng.below(6) {
            0 => drop(obus.remove(i)),
            1 => obus.insert(j, obus[i].clone()),
            2 => obus.swap(i, j),
            3 if !obus[i].is_empty() => obus[i] = in_layer(&obus[i], rng.below(8), rng.below(4)),
            4 => {
                let len = rng.below(obus[i].len() + 1);
                obus[i].truncate(len);
            }
            _ => {
                let near = obus[i]
                    .len()
                    .min(if rng.one_in(2) { 24 } else { usize::MAX });
                if near > 0 {
                    obus[i][rng.below(near)] ^= 1 << rng.below(8);
                }
            }
        }
    }
    let mut data = length_delimited(&units, rng);
    for _ in 0..rng.below(4) {
        let at = rng.below(data.len());
        match rng.below(4) {
            _ if data.is_empty() => {}
            0 => data[at] = [0, 0x7f, 0x80, 0xff][rng.below(4)],
            1 => data.insert(at, rng.below(256) as u8),
            2 => drop(data.remove(at)),
            _ => data.truncate(at),
        }
    }
    data
}

fn decode_damaged(data: &[u8], rng: &mut Rng) -> usize {
    let budget = 1u64 << (17 + rng.below(10));
    let mut parser = Parser::new(Limits {
        max_width: 1024,
        max_height: 1024,
        max_memory_bytes: budget,
        ..LIMITS
    });
    let (goes_on, mut frames) = (rng.one_in(2), 0);
    'stream: for unit in LengthDelimited::temporal_units(data) {
        let Ok(unit) = unit else { break };
        for obu in LengthDelimited::temporal_unit_obus(unit) {
            if rng.one_in(20) {
                parser.set_operating_point(rng.below(33));
            }
            if rng.one_in(20) {
                parser.set_film_grain(rng.one_in(2));
            }
            let read = obu.and_then(|obu| parser.read_whole_obu(obu));
            assert!(parser.held_bytes() <= budget, "over the memory limit");
            match read {
                Ok(event) => frames += usize::from(shown(&parser, &event).is_some()),
                Err(_) if goes_on => {}
                Err(_) => break 'stream,
            }
        }
    }
    parser.set_max_memory_bytes(LIMITS.max_memory_bytes);
    let last = KEY_FRAME_UNIT.map(|obu| parser.read_whole_obu(obu).unwrap());
    assert!(shown(&parser, &last[2]).is_some(), "a key frame decodes");
    frames
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn damaged_vectors_never_panic_and_a_key_frame_recovers() {
    let streams: Vec<Vec<Unit>> = vectors().into_iter().map(|(_, units)| units).collect();
    let (mut frames, mut failures) = (0, Vec::new());
    for seed in 1..=1500u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let data = damaged(&streams, &mut rng);
        match catch_unwind(AssertUnwindSafe(|| decode_damaged(&data, &mut rng))) {
            Ok(n) => frames += n,
            Err(_) => failures.push(seed),
        }
    }
    println!("1500 damaged streams, {frames} frames");
    assert!(failures.is_empty(), "seeds {failures:?}");
    assert!(frames > 500);
}
