#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use super::*;

const SPS: &[u8] = &[0x67, 0x64, 0, 0x0a];
const PPS: &[u8] = &[0x68, 0xee];

fn record() -> Vec<u8> {
    let sets = [
        &[1, 0x64, 0, 0x0a, 0xff, 0xe1, 0, 4][..],
        SPS,
        &[1, 0, 2],
        PPS,
    ];
    sets.concat()
}

fn sample(units: &[&[u8]]) -> Vec<u8> {
    let unit = |unit: &&[u8]| [&(unit.len() as u32).to_be_bytes()[..], unit].concat();
    units.iter().flat_map(unit).collect()
}

fn converted(units: &[&[u8]]) -> Result<Vec<u8>, ExtractError> {
    let record = record();
    let mut out = Vec::new();
    avc::Converter::read(&record, false, false)?.convert(&sample(units), false, &mut out)?;
    Ok(out)
}

/// Every NAL unit with its start code, a long one where `true`.
fn stream(units: &[(bool, &[u8])]) -> Vec<u8> {
    let code = |long: bool| if long { &[0, 0, 0, 1][..] } else { &[0, 0, 1] };
    let unit = |(long, unit): &(bool, &[u8])| [code(*long), unit].concat();
    units.iter().flat_map(unit).collect()
}

#[test]
fn samples_get_a_delimiter_and_parameter_sets_where_ffmpeg_puts_them() {
    let (delimiter, slice, idr) = (&[9, 0xf0][..], &[0x41, 1][..], &[0x65, 2][..]);
    let (buffering, user) = (&[6, 0, 1, 0x80, 0x80][..], &[6, 5, 1, 7, 0x80][..]);
    type Case<'a> = (&'a [&'a [u8]], &'a [(bool, &'a [u8])]);
    let cases: [Case<'_>; 6] = [
        (&[slice], &[(true, delimiter), (true, slice)]),
        (&[delimiter, slice], &[(true, delimiter), (false, slice)]),
        (
            &[user, idr, idr],
            &[
                (true, delimiter),
                (true, user),
                (true, SPS),
                (true, PPS),
                (false, idr),
                (false, idr),
            ],
        ),
        (
            &[buffering, slice],
            &[
                (true, delimiter),
                (true, SPS),
                (true, PPS),
                (false, buffering),
                (false, slice),
            ],
        ),
        (
            &[SPS, PPS, idr],
            &[(true, delimiter), (true, SPS), (true, PPS), (false, idr)],
        ),
        (
            &[idr],
            &[(true, delimiter), (true, SPS), (true, PPS), (false, idr)],
        ),
    ];
    for (units, expected) in cases {
        assert_eq!(converted(units).unwrap(), stream(expected), "{units:?}");
    }
}

/// A buffering period right after an IDR picture gets parameter sets only where
/// the filter is asked for.
#[test]
fn parameter_sets_repeat_as_ffmpeg_repeats_them() {
    let (buffering, idr, slice) = (&[6, 0, 1, 0x80, 0x80][..], &[0x65, 2][..], &[0x41, 1][..]);
    let samples: [&[&[u8]]; 6] = [
        &[buffering, idr],
        &[buffering, idr],
        &[idr],
        &[slice],
        &[buffering, idr],
        &[buffering, slice],
    ];
    for (repeats, expected) in [
        (false, [true, false, true, false, true, false]),
        (true, [true, true, true, false, true, false]),
    ] {
        let record = record();
        let mut converter = avc::Converter::read(&record, repeats, false).unwrap();
        let written = samples.map(|units| {
            let mut out = Vec::new();
            converter.convert(&sample(units), false, &mut out).unwrap();
            out.windows(SPS.len()).any(|bytes| bytes == SPS)
        });
        assert_eq!(written, expected, "{repeats}");
        converter
            .convert(&sample(&[idr]), false, &mut Vec::new())
            .unwrap();
        let mut out = Vec::new();
        let units = [&[9, 0xf0][..], buffering, idr];
        converter.convert(&sample(&units), false, &mut out).unwrap();
        let sets = [(true, SPS), (true, PPS)];
        let expected = [
            &[(true, units[0])][..],
            if repeats { &sets } else { &[] },
            &[(repeats, buffering), (false, idr)],
        ];
        assert_eq!(out, stream(&expected.concat()), "{repeats}");
        // A sample that starts a segment has them whatever came before.
        converter.convert(&sample(&units), true, &mut out).unwrap();
        let expected = [
            &[(true, units[0])][..],
            &sets,
            &[(true, buffering), (false, idr)],
        ];
        assert_eq!(out, stream(&expected.concat()), "{repeats}");
        let recovery = &[6, 6, 1, 0x84, 0x80][..];
        let intra = &[0x41, 0x88][..];
        converter
            .convert(&sample(&[recovery, intra]), true, &mut out)
            .unwrap();
        let expected = [
            &[(true, units[0])][..],
            &sets,
            &[(true, recovery), (false, intra)],
        ];
        assert_eq!(out, stream(&expected.concat()), "{repeats}");
    }
}

#[test]
fn samples_that_ffmpeg_may_write_in_another_way_are_refused() {
    let slice = &[0x41, 1][..];
    let refused: [&[&[u8]]; 9] = [
        &[],
        &[&[9, 0xf0]],
        // Other parameter sets, and one of the two.
        &[&[0x67, 0x64, 0, 0x0b], PPS, slice],
        &[SPS, slice],
        &[SPS, SPS, slice],
        &[PPS, PPS, slice],
        // Filler, and data partitions.
        &[&[0x0c, 0xff, 0x80], slice],
        &[&[0x42, 1]],
        // A buffering period after another message.
        &[&[6, 5, 1, 7, 0, 1, 0x80, 0x80], slice],
    ];
    for units in refused {
        assert!(converted(units).is_err(), "{units:?}");
    }
    let record = record();
    let mut converter = avc::Converter::read(&record, false, false).unwrap();
    for damaged in [&[0, 0, 0, 3, 0x41, 1][..], &[0, 0, 0, 0], &[0, 0, 0]] {
        assert!(converter.convert(damaged, false, &mut Vec::new()).is_err());
    }
    assert!(avc::Converter::read(&record[..8], false, false).is_err());
}

#[test]
fn only_plain_aac_lc_gets_an_adts_header() {
    // AAC-LC, 44.1 kHz, stereo; a frame of 505 bytes with its header.
    let header = adts(&[0x12, 0x10]).unwrap().of(498).unwrap();
    assert_eq!(header, [0xff, 0xf1, 0x50, 0x80, 0x3f, 0x3f, 0xfc]);
    assert!(adts(&[0x12, 0x10, 0x56, 0xe5, 0]).is_ok());
    let refused: [&[u8]; 8] = [
        &[],
        &[0x12],
        // Main profile, HE-AAC, SBR stated after the configuration.
        &[0x0a, 0x10],
        &[0x2b, 0x11],
        &[0x12, 0x10, 0x56, 0xe5, 0x9d],
        // Six channels, channels in the frame, frames of 960 samples.
        &[0x12, 0x30],
        &[0x12, 0x00],
        &[0x12, 0x14],
    ];
    for config in refused {
        assert!(adts(config).is_err(), "{config:?}");
    }
    let most = adts(&[0x12, 0x10]).unwrap();
    assert!(most.of(8_184).is_ok());
    assert!(most.of(8_185).is_err());
}

#[test]
fn times_round_to_the_nearest_tick_and_stay_in_33_bits() {
    let of = |ticks, scale| rounded(ticks, scale).unwrap();
    assert_eq!([of(1_024, 44_100), of(-1_024, 44_100)], [2_090, -2_090]);
    assert_eq!([of(1, 180_000), of(-1, 180_000)], [1, -1]);
    assert!(rounded(1, 0).is_err());
    assert_eq!(ticks(-126_000, START).unwrap(), 0);
    assert!(ticks(-126_001, START).is_err());
    assert_eq!(ticks((1 << 33) - 1, 0).unwrap(), (1 << 33) - 1);
    assert!(ticks(1 << 33, 0).is_err());
}

/// Packets that carry only a clock keep it at least every 100 ms, and a
/// packet with a payload has at least one byte of it whatever its size.
#[test]
fn transport_packets_are_whole_and_state_the_clock() {
    let clock = |packet: &[u8]| {
        let field = packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0;
        let base = |b: &[u8]| b.iter().fold(0, |v, b| v << 8 | u64::from(*b));
        field.then(|| base(&packet[6..10]) << 1 | u64::from(packet[10] >> 7))
    };
    for size in 1..400 {
        let mut out = Vec::new();
        let mut writer = wire::Writer::new(
            &mut out,
            Vec::new(),
            Some(Some((*b"und", 0))),
            Service::new(None, None).unwrap(),
            true,
        );
        writer.audio(126_000, 157_000, &vec![7; size]).unwrap();
        writer
            .video(400_000, 390_000, true, &vec![7; size])
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(out.len() % 188, 0);
        let mut clocks = Vec::new();
        let mut payload = 0;
        for packet in out.chunks_exact(188) {
            clocks.extend(clock(packet));
            let filled = packet[3] & 0x10 != 0;
            let field = if packet[3] & 0x20 != 0 { packet[4] } else { 0 };
            assert!(field <= if filled { 182 } else { 183 }, "{size}");
            let head = if packet[3] & 0x20 != 0 { 5 } else { 4 };
            let sent = &packet[head + usize::from(field)..];
            payload += sent.iter().filter(|byte| **byte == 7).count();
        }
        assert!(payload >= 2 * size, "{size}");
        assert_eq!(clocks.first(), Some(&94_000));
        assert_eq!(clocks.last(), Some(&327_000));
        assert!(
            clocks
                .windows(2)
                .all(|w| w[1] > w[0] && w[1] - w[0] <= 9_000)
        );
    }
    // Audio that would come after its own time.
    let mut writer = wire::Writer::new(
        Vec::new(),
        Vec::new(),
        Some(None),
        Service::new(None, None).unwrap(),
        true,
    );
    assert!(writer.audio(126_000, 189_000, &[7]).is_err());
}

#[test]
fn a_service_has_names_that_fit_its_descriptor() {
    let service = |name: &str| Service::new(None, Some(name));
    assert_eq!(service("Service01"), Service::new(Some("FFmpeg"), None));
    for (longest, more) in [("x".repeat(246), "x"), ("é".repeat(122) + "x", "x")] {
        assert!(service(&longest).is_some());
        assert!(service(&(longest + more)).is_none());
    }
    assert!(Service::new(Some(&"x".repeat(253)), Some("")).is_none());
    // A first byte below 0x20 names a character table (EN 300 468, Annex A).
    assert!(service("\u{1}name").is_none());
    assert!(service("na\tme").is_some());
}
