//! MP4 edit lists in `decode`: the presentation timeline, sample-exact,
//! with empty edits as silence (`docs/design/audio-decode.md`, "Edit
//! lists"), on MP4 FLAC files built here from constant frames, frame k of
//! value 100 (k + 1).

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use core::ops::Range;
use coreav_audio::{
    Error, Gaps, LimitKind, Limits, Options, OutputFormat, SampleFormat, SilenceSpan, Sink,
    Summary, decode,
};
use coreav_isobmff::SliceSource;

const RATE: u32 = 44_100;
const BLOCK: u16 = 1000;
const PRE_SKIP: u16 = 312;

#[derive(Default)]
struct Keep(Vec<u8>, Option<Range<u64>>);

impl Sink for Keep {
    fn start(&mut self, _: &OutputFormat) -> Result<(), Error> {
        Ok(())
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.0.extend_from_slice(samples);
        Ok(())
    }
    fn wanted(&self) -> Range<u64> {
        self.1.clone().unwrap_or(0..u64::MAX)
    }
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A mono 16-bit 44.1 kHz FLAC frame of `BLOCK` samples of `value`.
fn frame(number: u8, value: i16) -> Vec<u8> {
    let mut frame = vec![0xFF, 0xF8, 0x79, 0x08, number];
    frame.extend_from_slice(&(BLOCK - 1).to_be_bytes());
    frame.push(crc8(&frame));
    // A constant subframe: header byte 0, then the value.
    frame.push(0);
    frame.extend_from_slice(&value.to_be_bytes());
    let crc = crc16(&frame);
    frame.extend_from_slice(&crc.to_be_bytes());
    frame
}

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

/// An MP4 file of `count` frames with the edit list `edits` (duration in
/// movie ticks, media time in media ticks, -1 for an empty edit) at movie
/// timescale `movie_timescale`; no edit list for `None`.
fn mp4(count: usize, edits: Option<&[(u64, i64)]>, movie_timescale: u32) -> Vec<u8> {
    mp4_at((RATE, u32::from(BLOCK)), count, edits, movie_timescale)
}

/// [`mp4`] with a media timescale and a frame's duration in it.
fn mp4_at(
    (timescale, block): (u32, u32),
    count: usize,
    edits: Option<&[(u64, i64)]>,
    movie_timescale: u32,
) -> Vec<u8> {
    let frames: Vec<Vec<u8>> = (0..count)
        .map(|k| frame(k as u8, (k as i16 + 1) * 100))
        .collect();
    let media = (count * usize::from(BLOCK)) as u32;
    // The dfLa box: the streaminfo block, last.
    let mut streaminfo = Vec::new();
    streaminfo.extend_from_slice(&BLOCK.to_be_bytes());
    streaminfo.extend_from_slice(&BLOCK.to_be_bytes());
    streaminfo.extend_from_slice(&[0; 6]);
    let packed: u64 = (u64::from(RATE) << 44) | (15 << 36) | media as u64;
    streaminfo.extend_from_slice(&packed.to_be_bytes());
    streaminfo.extend_from_slice(&[0; 16]);
    let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
    dfla.extend_from_slice(&streaminfo);
    let entry = sample_entry(b"fLaC", RATE, &bx(b"dfLa", &dfla));
    movie(&frames, &entry, timescale, block, edits, movie_timescale)
}

/// An MP4 Opus file of `count` mono 20 ms packets with a pre-skip of
/// `PRE_SKIP` samples, each packet one empty CELT frame (RFC 6716 3.2.1),
/// which decodes to silence.
fn opus_mp4(count: usize, edits: Option<&[(u64, i64)]>, pre_skip: u16) -> Vec<u8> {
    let frames = vec![vec![0xF8]; count];
    let mut dops = vec![0, 1];
    dops.extend_from_slice(&pre_skip.to_be_bytes());
    dops.extend_from_slice(&48_000u32.to_be_bytes());
    dops.extend_from_slice(&[0, 0, 0]);
    let entry = sample_entry(b"Opus", 48_000, &bx(b"dOps", &dops));
    movie(&frames, &entry, 48_000, 960, edits, 1000)
}

/// `file`, a [`movie`], with a last sample of `last` ticks. The sample table
/// follows the media data, so nothing else moves but the boxes around it.
fn with_last_duration(file: &[u8], last: u32) -> Vec<u8> {
    let mut file = file.to_vec();
    let at = |file: &[u8], kind: &[u8; 4]| file.windows(4).position(|w| w == kind).unwrap();
    let word = |file: &[u8], at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    let stts = at(&file, b"stts");
    let count = word(&file, stts + 12);
    file[stts + 8..stts + 12].copy_from_slice(&2u32.to_be_bytes());
    file[stts + 12..stts + 16].copy_from_slice(&(count - 1).to_be_bytes());
    let entry: Vec<u8> = [1, last].iter().flat_map(|v| v.to_be_bytes()).collect();
    file.splice(stts + 20..stts + 20, entry);
    for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stts"] {
        let size = at(&file, kind) - 4;
        let grown = word(&file, size) + 8;
        file[size..size + 4].copy_from_slice(&grown.to_be_bytes());
    }
    file
}

/// A mono 16-bit audio sample entry `kind` at `rate` holding `config`.
fn sample_entry(kind: &[u8; 4], rate: u32, config: &[u8]) -> Vec<u8> {
    let mut entry = vec![0u8; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 8]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0; 4]);
    entry.extend_from_slice(&(rate << 16).to_be_bytes());
    entry.extend_from_slice(config);
    bx(kind, &entry)
}

/// An MP4 file of one audio track, sample entry `entry`, of `frames` of
/// `block` samples at `rate`.
fn movie(
    frames: &[Vec<u8>],
    entry: &[u8],
    rate: u32,
    block: u32,
    edits: Option<&[(u64, i64)]>,
    movie_timescale: u32,
) -> Vec<u8> {
    let count = frames.len();
    let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
    let data: Vec<u8> = frames.concat();
    let mdat = bx(b"mdat", &data);
    let offset = (ftyp.len() + 8) as u32;
    let media = count as u32 * block;
    let matrix: Vec<u8> = [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    let mut mvhd = vec![0u8; 12];
    mvhd.extend_from_slice(&movie_timescale.to_be_bytes());
    mvhd.extend_from_slice(&0u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0; 10]);
    mvhd.extend_from_slice(&matrix);
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes());
    let mut tkhd = vec![0, 0, 0, 3];
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0, 0, 0, 0, 0x01, 0x00, 0, 0]);
    tkhd.extend_from_slice(&matrix);
    tkhd.extend_from_slice(&[0; 8]);
    let mut trak = bx(b"tkhd", &tkhd);
    if let Some(edits) = edits {
        let wide = edits.iter().any(|&(d, _)| d > u64::from(u32::MAX));
        let mut elst = vec![u8::from(wide), 0, 0, 0];
        elst.extend_from_slice(&(edits.len() as u32).to_be_bytes());
        for &(duration, media_time) in edits {
            if wide {
                elst.extend_from_slice(&duration.to_be_bytes());
                elst.extend_from_slice(&media_time.to_be_bytes());
            } else {
                elst.extend_from_slice(&(duration as u32).to_be_bytes());
                elst.extend_from_slice(&(media_time as i32).to_be_bytes());
            }
            elst.extend_from_slice(&[0, 1, 0, 0]);
        }
        trak.extend(bx(b"edts", &bx(b"elst", &elst)));
    }
    let mut mdhd = vec![0u8; 12];
    mdhd.extend_from_slice(&rate.to_be_bytes());
    mdhd.extend_from_slice(&media.to_be_bytes());
    mdhd.extend_from_slice(&[0x55, 0xC4, 0, 0]);
    let mut hdlr = vec![0u8; 8];
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0; 13]);
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd.extend_from_slice(entry);
    let mut stts = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stts.extend_from_slice(&(count as u32).to_be_bytes());
    stts.extend_from_slice(&block.to_be_bytes());
    let mut stsc = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];
    stsc.extend_from_slice(&(count as u32).to_be_bytes());
    stsc.extend_from_slice(&1u32.to_be_bytes());
    let mut stsz = vec![0u8; 8];
    stsz.extend_from_slice(&(count as u32).to_be_bytes());
    for f in frames {
        stsz.extend_from_slice(&(f.len() as u32).to_be_bytes());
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
    let dinf = bx(
        b"dinf",
        &bx(
            b"dref",
            &[&[0u8, 0, 0, 0, 0, 0, 0, 1][..], &bx(b"url ", &[0, 0, 0, 1])].concat(),
        ),
    );
    let minf = [bx(b"smhd", &[0; 8]), dinf, bx(b"stbl", &stbl)].concat();
    let mdia = [bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr), bx(b"minf", &minf)].concat();
    trak.extend(bx(b"mdia", &mdia));
    let moov = [bx(b"mvhd", &mvhd), bx(b"trak", &trak)].concat();
    [ftyp, mdat, bx(b"moov", &moov)].concat()
}

fn run(file: &[u8], threads: usize, limits: &Limits) -> Result<(Summary, Vec<i16>), Error> {
    let mut sink = Keep::default();
    let options = Options {
        threads,
        format: SampleFormat::S16,
        ..Options::default()
    };
    let summary = decode(SliceSource::new(file), &options, limits, &mut sink)?;
    let samples = sink
        .0
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    Ok((summary, samples))
}

/// The media's samples `from..to`: frame k is 100 (k + 1).
fn media(from: usize, to: usize) -> Vec<i16> {
    (from..to)
        .map(|n| (n / usize::from(BLOCK) + 1) as i16 * 100)
        .collect()
}

#[test]
fn without_an_edit_list_every_sample_is_written() {
    let (summary, samples) = run(&mp4(10, None, 1000), 1, &Limits::default()).unwrap();
    assert!(samples == media(0, 10_000));
    assert_eq!(summary.timeline.start, 0);
    assert!(summary.timeline.silence.is_empty());
}

#[test]
fn opus_edits_own_presentation_and_missing_edits_keep_legacy_preskip() {
    let length = |edits: Option<&[(u64, i64)]>| {
        let (summary, samples) =
            run(&opus_mp4(10, edits, PRE_SKIP), 1, &Limits::default()).unwrap();
        assert_eq!(summary.timeline.start, 0);
        samples.len()
    };
    let pre_skip = usize::from(PRE_SKIP);
    assert_eq!(length(None), 9600 - pre_skip);
    assert_eq!(length(Some(&[(190, 0)])), 9120);
    assert_eq!(length(Some(&[(180, 312)])), 8640);
    assert_eq!(length(Some(&[(180, 100)])), 8640);
}

/// The samples written, the jump before the first of them, and the time from
/// which samples are wanted.
struct Late(usize, i64, u64);

impl Sink for Late {
    fn start(&mut self, _: &OutputFormat) -> Result<(), Error> {
        Ok(())
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.0 += samples.len() / 2;
        Ok(())
    }
    fn jump(&mut self, samples: i64) -> Result<(), Error> {
        assert_eq!(self.0, 0);
        self.1 += samples;
        Ok(())
    }
    fn wanted(&self) -> Range<u64> {
        self.2..u64::MAX
    }
}

/// The pre-skip left out without an edit list to apply moves the time of the
/// first sample, whatever happens in gaps, and in the output's samples.
#[test]
fn opus_without_an_edit_list_starts_after_its_preskip() {
    let edit: &[(u64, i64)] = &[(180, 312)];
    let ignored: &[(u64, i64)] = &[(180, 312), (180, 312)];
    for (edits, pre_skip, late) in [
        (None, 3840, 3840),
        (None, 0, 0),
        (Some(edit), 3840, 0),
        (Some(ignored), 3840, 3840),
    ] {
        let file = opus_mp4(10, edits, pre_skip);
        let kept = if edits == Some(edit) {
            8640
        } else {
            9600 - late
        };
        for (sample_rate, scale) in [(None, 1), (Some(24_000), 2)] {
            for gaps in [Gaps::Join, Gaps::Report, Gaps::Fill] {
                // A cut can start before the first sample or after it.
                for from in [0, 1000, 4800] {
                    let options = Options {
                        sample_rate,
                        gaps,
                        ..Options::default()
                    };
                    let mut sink = Late(0, 0, from as u64);
                    let limits = Limits::default();
                    decode(SliceSource::new(&file), &options, &limits, &mut sink).unwrap();
                    let (kept, late) = (kept / scale, late / scale);
                    let left_out = (from - late).max(0);
                    assert_eq!(sink.0 as i64, (kept - left_out).max(0));
                    assert_eq!(sink.1, (late - from).max(0));
                }
            }
        }
    }
}

#[test]
fn informative_opus_preskip_cannot_shorten_a_finite_edit() {
    for format in [SampleFormat::S16, SampleFormat::F32] {
        for threads in [1, 8] {
            let mut baseline = None;
            for pre_skip in [0, PRE_SKIP, 3840] {
                let file = opus_mp4(6, Some(&[(100, 312)]), pre_skip);
                let mut sink = Keep::default();
                let options = Options {
                    threads,
                    format,
                    ..Options::default()
                };
                let summary = decode(
                    SliceSource::new(&file),
                    &options,
                    &Limits::default(),
                    &mut sink,
                )
                .unwrap();
                assert_eq!(summary.samples, 4800);
                assert_eq!(summary.timeline.start, 0);
                assert!(summary.timeline.silence.is_empty());
                assert!(summary.warnings.is_empty());
                let width = if format == SampleFormat::S16 { 2 } else { 4 };
                assert_eq!(sink.0.len(), 4800 * width);
                match &baseline {
                    Some(bytes) => assert_eq!(&sink.0, bytes),
                    None => baseline = Some(sink.0),
                }
            }
        }
    }
}

/// A wanted part counts in the output's samples, silence included, whatever
/// the edits are.
#[test]
fn part_of_an_edited_stream_is_that_part_of_the_whole() {
    let lists: [Option<&[(u64, i64)]>; 5] = [
        None,
        Some(&[(150, 1500)]),
        Some(&[(100, -1), (150, 0)]),
        Some(&[(50, 0), (50, -1), (50, 5000)]),
        Some(&[(50, 0), (100, -1)]),
    ];
    for edits in lists {
        let file = mp4(10, edits, 1000);
        for threads in [1, 4] {
            let options = Options {
                threads,
                ..Options::default()
            };
            let part = |wanted| {
                let mut sink = Keep(Vec::new(), wanted);
                let source = SliceSource::new(&file);
                let summary = decode(source, &options, &Limits::default(), &mut sink).unwrap();
                assert_eq!(summary.samples * 2, sink.0.len() as u64);
                (sink.0, summary.timeline)
            };
            let (whole, timeline) = part(None);
            let samples = whole.len() as u64 / 2;
            for wanted in [0..1, 0..3000, 999..1001, 2205..4410, 4000..u64::MAX] {
                let (bytes, partial) = part(Some(wanted.clone()));
                let at = |n: u64| n.min(samples) as usize * 2;
                assert!(
                    bytes == whole[at(wanted.start)..at(wanted.end)],
                    "{edits:?}, {wanted:?}, {threads} threads"
                );
                assert_eq!(partial, timeline, "{edits:?}, {wanted:?}");
            }
        }
    }
}

#[test]
fn a_leading_empty_edit_is_silence() {
    // 100 ms of empty edit at a movie timescale of 1000: 4410 samples.
    let (summary, samples) = run(
        &mp4(10, Some(&[(100, -1), (227, 0)]), 1000),
        1,
        &Limits::default(),
    )
    .unwrap();
    let mut want = vec![0i16; 4410];
    want.extend(media(0, 10_000));
    assert!(
        samples == want,
        "{} samples, {} wanted",
        samples.len(),
        want.len()
    );
    assert_eq!(summary.timeline.start, 4410);
    assert_eq!(
        summary.timeline.silence,
        [SilenceSpan {
            at: 0,
            samples: 4410
        }]
    );
}

/// `skip_leading_silence` leaves out the empty edits before the media and
/// nothing else.
#[test]
fn the_leading_silence_can_be_left_out() {
    for edits in [
        &[(100, -1), (227, 0)][..],
        &[(60, -1), (40, -1), (50, 0), (30, -1), (50, 4410)],
        &[(50, 0), (30, -1), (50, 4410)],
    ] {
        let file = mp4(10, Some(edits), 1000);
        let (whole, all) = run(&file, 1, &Limits::default()).unwrap();
        for threads in [1, 3] {
            let mut sink = Keep::default();
            let summary = decode(
                SliceSource::new(&file),
                &Options {
                    threads,
                    unscaled_mix: false,
                    skip_leading_silence: true,
                    ..Options::default()
                },
                &Limits::default(),
                &mut sink,
            )
            .unwrap();
            let start = usize::try_from(whole.timeline.start).unwrap();
            let kept: Vec<u8> = all[start..].iter().flat_map(|s| s.to_le_bytes()).collect();
            assert!(sink.0 == kept, "{edits:?} on {threads} threads");
            assert_eq!(summary.samples, whole.samples - whole.timeline.start);
            assert_eq!(summary.timeline.start, 0, "{edits:?}");
        }
    }
}

/// `origin_ns` leaves out the part of the leading empty edits before it, and
/// no other sample.
#[test]
fn the_output_can_begin_inside_the_leading_silence() {
    for edits in [
        &[(100, -1), (227, 0)][..],
        &[(60, -1), (40, -1), (50, 0), (30, -1), (50, 4410)],
        &[(50, 0), (30, -1), (50, 4410)],
    ] {
        let file = mp4(10, Some(edits), 1000);
        let (whole, all) = run(&file, 1, &Limits::default()).unwrap();
        for (origin_ns, left_out) in [
            (0, 0),
            (30_000_000, 1323),
            (60_000_000, 2646),
            (80_000_000, 3528),
            (100_000_000, 4410),
            (u64::MAX, 4410),
        ] {
            let mut sink = Keep::default();
            let options = Options {
                origin_ns,
                ..Options::default()
            };
            let source = SliceSource::new(&file);
            let summary = decode(source, &options, &Limits::default(), &mut sink).unwrap();
            let left_out = whole.timeline.start.min(left_out);
            let start = usize::try_from(left_out).unwrap();
            let kept: Vec<u8> = all[start..].iter().flat_map(|s| s.to_le_bytes()).collect();
            assert!(sink.0 == kept, "{edits:?} from {origin_ns}");
            assert_eq!(summary.samples, whole.samples - left_out);
            assert_eq!(summary.timeline.start, whole.timeline.start - left_out);
        }
    }
}

/// The samples per channel `file` decodes to with `trim_last_packet`.
fn trimmed(file: &[u8], threads: usize) -> u64 {
    let options = Options {
        threads,
        trim_last_packet: true,
        ..Options::default()
    };
    let (source, limits) = (SliceSource::new(file), Limits::default());
    decode(source, &options, &limits, &mut Keep::default())
        .unwrap()
        .samples
}

/// `trim_last_packet` ends the last packet where its duration does (ISO/IEC
/// 14496-12 8.6.1.2), on any number of threads and inside an edit that runs
/// past it. A duration of 0 states no end.
#[test]
fn the_last_packet_can_end_where_its_duration_does() {
    let clock = (RATE, 1152);
    for (last, whole, expected) in [
        (300, 11_520, 10_668),
        (1151, 11_520, 11_519),
        (1152, 11_520, 11_520),
        (1153, 11_520, 11_520),
        (0, 11_520, 11_520),
    ] {
        let file = with_last_duration(&mp3_mp4(clock, &[1; 10], None), last);
        assert_eq!(run(&file, 1, &Limits::default()).unwrap().0.samples, whole);
        for threads in [1, 3] {
            assert_eq!(trimmed(&file, threads), expected, "{last}, {threads}");
        }
    }
    for (edits, expected) in [
        (&[(250, 0)][..], 10_668),
        (&[(200, 100)], 8_820),
        // They start 1 and 1,300 samples before the declared end.
        (&[(1000, 10_667)], 1),
        (&[(1000, 9_368)], 1_300),
        // The second edit starts after the declared end.
        (&[(50, 0), (1000, 10_768)], 2_205),
    ] {
        let file = with_last_duration(&mp3_mp4(clock, &[1; 10], Some(edits)), 300);
        assert_eq!(trimmed(&file, 1), expected, "{edits:?}");
    }
    // 1,152 samples are 576 ticks at 22,050 a second, so 575 are two samples
    // less. They are 26.1 ticks at 1,000 a second, so 26 are a whole frame
    // rounded down, and 25 are 1,103 samples.
    for (clock, last, expected) in [
        ((22_050, 576), 576, 11_520),
        ((22_050, 576), 575, 11_518),
        ((1000, 26), 27, 11_520),
        ((1000, 26), 26, 11_520),
        ((1000, 26), 25, 11_471),
        // 1,253.9 ticks.
        ((48_000, 1254), 1253, 11_520),
        ((48_000, 1254), 1252, 11_518),
    ] {
        let file = with_last_duration(&mp3_mp4(clock, &[1; 10], None), last);
        assert_eq!(trimmed(&file, 1), expected, "{last} at {clock:?}");
    }
    let opus = with_last_duration(&opus_mp4(5, None, PRE_SKIP), 100);
    assert_eq!(trimmed(&opus, 1), 4 * 960 + 100 - u64::from(PRE_SKIP));
}

/// A FLAC frame's header gives its length, and FLAC has no padding (FLAC in
/// ISOBMFF section 3.3.4): a shorter duration does not end it.
#[test]
fn a_flac_frame_is_whole_whatever_its_duration() {
    let file = with_last_duration(&mp4(10, None, 1000), 300);
    for threads in [1, 3] {
        assert_eq!(trimmed(&file, threads), 10_000);
    }
}

/// An MP4 MP3 file of silent mono frames, `counts` of them in each sample,
/// with the edit list `edits` at movie timescale 1000. Each sample lasts
/// `block` ticks of `timescale`.
fn mp3_mp4(
    (timescale, block): (u32, u32),
    counts: &[usize],
    edits: Option<&[(u64, i64)]>,
) -> Vec<u8> {
    let mut frame = vec![0xFF, 0xFB, 0x90, 0xC0];
    frame.resize(417, 0);
    let frames: Vec<Vec<u8>> = counts.iter().map(|n| frame.repeat(*n)).collect();
    let mut esds = vec![0, 0, 0, 0, 3, 21, 0, 1, 0, 4, 13, 0x6B, 0x15];
    esds.extend_from_slice(&[0; 11]);
    esds.extend_from_slice(&[6, 1, 2]);
    let entry = sample_entry(b"mp4a", RATE, &bx(b"esds", &esds));
    movie(&frames, &entry, timescale, block, edits, 1000)
}

/// The duration of a last sample of several MP3 frames ends the last of them.
/// One that leaves out a whole frame does not describe the frames, and
/// neither does one at another time than they are: all of them stay.
#[test]
fn a_last_sample_of_several_mp3_frames_ends_where_its_duration_does() {
    let short = |counts: &[usize], last| {
        let file = with_last_duration(&mp3_mp4((RATE, 1152), counts, None), last);
        assert_eq!(trimmed(&file, 1), trimmed(&file, 3), "{counts:?} {last}");
        trimmed(&file, 1)
    };
    assert_eq!(short(&[1, 1, 1, 1], 500), 3 * 1152 + 500);
    for (last, expected) in [(500, 2304), (1152, 2304), (1153, 1153), (2304, 2304)] {
        assert_eq!(short(&[1, 1, 2], last), 2 * 1152 + expected, "{last}");
    }
    assert_eq!(short(&[1, 1, 3], 2400), 2 * 1152 + 2400);
    assert_eq!(short(&[1, 1, 3], 1152), 5 * 1152);
    assert_eq!(short(&[42], 1152), 42 * 1152);
    // The samples last one frame and hold two, so the times and the frames
    // of this file disagree from the second sample on.
    assert_eq!(short(&[2, 2, 2], 1300), 6 * 1152);
    // A tick short in every sample puts the second one a tick before its
    // frames and the third one two.
    for (counts, expected) in [(&[1, 2][..], 1152 + 1300), (&[1, 1, 2], 4 * 1152)] {
        let file = with_last_duration(&mp3_mp4((RATE, 1151), counts, None), 1300);
        assert_eq!(trimmed(&file, 1), expected, "{counts:?}");
    }
    // Two frames are 52.2 ticks at 1,000 a second, so 52 are both of them
    // rounded down, and 40 are 1,764 samples.
    for (last, expected) in [(52, 2304), (40, 1764)] {
        let file = with_last_duration(&mp3_mp4((1000, 26), &[1, 1, 2], None), last);
        assert_eq!(trimmed(&file, 1), 2 * 1152 + expected, "{last}");
    }
    // One frame after samples of two.
    let file = with_last_duration(&mp3_mp4((RATE, 2304), &[2, 2, 1], None), 500);
    assert_eq!(trimmed(&file, 1), 4 * 1152 + 500);
    assert_eq!(short(&[1, 1, 2], 0), 4 * 1152);
}

/// A last packet whose duration ends before the first presented sample would
/// leave no audio at all, so it stays whole.
#[test]
fn a_last_packet_that_would_leave_no_audio_is_whole() {
    let last = 9 * 1152;
    for (start, expected) in [(299, 1), (300, 852), (400, 752)] {
        let edits = [(1000, last + start)];
        let file = with_last_duration(&mp3_mp4((RATE, 1152), &[1; 10], Some(&edits)), 300);
        for threads in [1, 3] {
            assert_eq!(trimmed(&file, threads), expected, "{start}, {threads}");
        }
    }
    let edits = [(1000, 2 * 1152 + 1400)];
    let grouped = with_last_duration(&mp3_mp4((RATE, 1152), &[1, 1, 2], Some(&edits)), 1300);
    assert_eq!(trimmed(&grouped, 1), 904);
    let opus = with_last_duration(&opus_mp4(1, None, PRE_SKIP), 100);
    assert_eq!(trimmed(&opus, 1), 960 - u64::from(PRE_SKIP));
}

/// A damaged frame has no length to count, so its sample is not ended.
#[test]
fn a_damaged_last_sample_of_several_mp3_frames_keeps_all_of_them() {
    let sound = mp3_mp4((RATE, 1152), &[1, 1, 2], None);
    let frame = |file: &[u8], n: usize| {
        let starts = (0..file.len() - 3).filter(|&at| file[at..at + 4] == [0xFF, 0xFB, 0x90, 0xC0]);
        starts.collect::<Vec<_>>()[n]
    };
    for (damaged, last) in [(2, 500), (2, 1300), (3, 500), (3, 1300)] {
        let mut file = sound.clone();
        let at = frame(&file, damaged);
        file[at..at + 4].fill(0);
        let whole = run(&file, 1, &Limits::default()).unwrap().0.samples;
        let short = trimmed(&with_last_duration(&file, last), 1);
        assert_eq!(short, whole, "{damaged}, {last}");
    }
}

/// A delay with no sample count is an error, not an empty output.
#[test]
fn an_uncountable_leading_silence_is_refused() {
    let file = mp4(10, Some(&[(1 << 62, -1), (227, 0)]), 1000);
    let result = decode(
        SliceSource::new(&file),
        &Options {
            unscaled_mix: false,
            skip_leading_silence: true,
            ..Options::default()
        },
        &Limits::default(),
        &mut Keep::default(),
    );
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
}

/// Every write is whole sample frames, as `Sink` promises, silence
/// included: 4 KiB is not a multiple of a 3-byte frame.
#[test]
fn silence_is_written_in_whole_frames() {
    #[derive(Default)]
    struct Frames {
        frame: usize,
        bytes: usize,
    }
    impl Sink for Frames {
        fn start(&mut self, format: &OutputFormat) -> Result<(), Error> {
            self.frame = usize::from(format.channels) * format.format.bytes();
            Ok(())
        }
        fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
            assert_eq!(samples.len() % self.frame, 0, "{} bytes", samples.len());
            self.bytes += samples.len();
            Ok(())
        }
    }
    let file = mp4(10, Some(&[(100, -1), (227, 0)]), 1000);
    for (format, channels) in [(SampleFormat::S24, None), (SampleFormat::S24, Some(2))] {
        let mut sink = Frames::default();
        let options = Options {
            format,
            channels,
            ..Options::default()
        };
        let summary = decode(
            SliceSource::new(&file),
            &options,
            &Limits::default(),
            &mut sink,
        )
        .unwrap();
        assert_eq!(summary.samples, 14_410);
        assert_eq!(sink.bytes, 14_410 * sink.frame);
    }
}

#[test]
fn a_media_edit_is_cut_sample_exact_at_both_ends() {
    // Media 1500..4500 at a movie timescale equal to the sample rate.
    let (summary, samples) =
        run(&mp4(10, Some(&[(3000, 1500)]), RATE), 1, &Limits::default()).unwrap();
    assert!(samples == media(1500, 4500), "{}", samples.len());
    assert_eq!(summary.samples, 3000);
}

#[test]
fn cuts_and_inner_empty_edits_follow_the_presentation_timeline() {
    let edits = [(1000, 0), (500, -1), (1000, 5000), (700, 8150)];
    let file = mp4(10, Some(&edits), RATE);
    let mut want = media(0, 1000);
    want.extend(vec![0i16; 500]);
    want.extend(media(5000, 6000));
    want.extend(media(8150, 8850));
    for threads in [1, 3] {
        let (summary, samples) = run(&file, threads, &Limits::default()).unwrap();
        assert!(
            samples == want,
            "{threads} threads: {} samples, {} wanted",
            samples.len(),
            want.len()
        );
        assert_eq!(summary.timeline.start, 0);
        assert_eq!(
            summary.timeline.silence,
            [SilenceSpan {
                at: 1000,
                samples: 500
            }]
        );
    }
}

/// Two edits that follow each other play what one does, also where the packets
/// between them hold more samples than they last. The last packet ends with
/// the edit.
#[test]
fn edits_that_meet_in_overlapping_packets_play_every_sample_once() {
    let block = u32::from(BLOCK) - 100;
    let length = 10 * u64::from(block);
    let want = media(0, 10 * usize::from(BLOCK) - 100);
    for cut in [0, 1, 50, 100, 150].map(|n| 5 * u64::from(block) + n) {
        let edits = [(cut, 0), (length - cut, cut as i64)];
        let file = mp4_at((RATE, block), 10, Some(&edits), RATE);
        for threads in [1, 3] {
            let (_, samples) = run(&file, threads, &Limits::default()).unwrap();
            assert!(samples == want, "{cut}: {} samples", samples.len());
        }
    }
}

/// Resampled, the timeline's positions are the output's: each the first
/// output sample at or after the stream's position.
#[test]
fn a_resampled_timeline_is_in_output_samples() {
    let edits = [(100, -1), (1000, 0), (500, -1), (1000, 5000)];
    let file = mp4(10, Some(&edits), RATE);
    let (native, _) = run(&file, 1, &Limits::default()).unwrap();
    for threads in [1, 3] {
        let mut sink = Keep::default();
        let options = Options {
            threads,
            sample_rate: Some(16_000),
            ..Options::default()
        };
        let summary = decode(
            SliceSource::new(&file),
            &options,
            &Limits::default(),
            &mut sink,
        )
        .unwrap();
        let at = |n: u64| (n * 16_000).div_ceil(u64::from(RATE));
        assert_eq!(summary.output.sample_rate, 16_000);
        assert_eq!(summary.samples, at(native.samples));
        assert_eq!(summary.timeline.start, at(native.timeline.start));
        let spans: Vec<_> = native
            .timeline
            .silence
            .iter()
            .map(|s| SilenceSpan {
                at: at(s.at),
                samples: at(s.at + s.samples) - at(s.at),
            })
            .collect();
        assert_eq!(summary.timeline.silence, spans);
        assert_eq!(sink.0.len() as u64, summary.samples * 2);
    }
}

#[test]
fn boundaries_round_to_the_nearest_sample_without_drift() {
    // At a movie timescale of 1000, 10 ms is 441 samples, 1 ms 44.1: the
    // boundaries 0, 44.1, 88.2, ... round to 0, 44, 88, 132, 176, 221.
    let edits = [(1, -1), (1, 0), (1, -1), (1, 2000), (1, -1)];
    let (summary, samples) = run(&mp4(10, Some(&edits), 1000), 1, &Limits::default()).unwrap();
    let mut want = vec![0i16; 44];
    want.extend(media(0, 44));
    want.extend(vec![0i16; 44]);
    want.extend(media(2000, 2044));
    want.extend(vec![0i16; 45]);
    assert!(
        samples == want,
        "{} samples, {} wanted",
        samples.len(),
        want.len()
    );
    assert_eq!(
        summary.timeline.silence,
        [
            SilenceSpan { at: 0, samples: 44 },
            SilenceSpan {
                at: 88,
                samples: 44
            },
            SilenceSpan {
                at: 176,
                samples: 45
            }
        ]
    );
}

/// An empty edit that would be days of silence fails with the output
/// limit before anything of it is written; 2^64 - 1 ticks at a movie
/// timescale of 1 do not overflow the conversion.
#[test]
fn a_huge_empty_edit_is_the_output_limit() {
    for (edits, movie_timescale) in [
        (vec![(u64::MAX, -1), (1, 0)], 1u32),
        (vec![(1, 0), (u64::MAX - 7, -1)], 1),
        (vec![(2_392_423_000u64, -1), (1000, 0)], 1000),
    ] {
        let file = mp4(3, Some(&edits), movie_timescale);
        let limits = Limits {
            max_output_samples: 1 << 26,
            ..Limits::default()
        };
        let result = run(&file, 1, &limits);
        assert!(
            matches!(result, Err(Error::LimitExceeded(LimitKind::OutputSamples))),
            "{edits:?}: {:?}",
            result.map(|(s, _)| s.samples)
        );
    }
}

/// Where decoding stops is known before it starts (the last media edit's
/// end): the packets after it are not decoded, on any number of threads,
/// so damaged packets there change nothing.
#[test]
fn where_decoding_stops_does_not_depend_on_the_threads() {
    let mut file = mp4(200, Some(&[(1000, 0)]), RATE);
    // Frames are 13 bytes after `ftyp` and the `mdat` header: from the
    // third on, a wrong CRC-8.
    let start = bx(b"ftyp", b"isom\0\0\0\0isom").len() + 8;
    for k in 2..200 {
        file[start + 13 * k + 7] ^= 0xFF;
    }
    let limits = Limits {
        max_decode_errors: 10,
        ..Limits::default()
    };
    let (one, samples) = run(&file, 1, &limits).unwrap();
    assert!(samples == media(0, 1000));
    for threads in [2, 3, 8] {
        let (many, again) = run(&file, threads, &limits).unwrap();
        assert!(again == samples, "{threads} threads");
        assert_eq!(many.packets, one.packets, "{threads} threads");
        assert_eq!(many.warnings, one.warnings, "{threads} threads");
    }
    assert!(one.warnings.is_empty(), "{:?}", one.warnings);
}

/// A last media edit whose end saturates runs to the media's end: it does
/// not stop decoding at the end of an earlier edit.
#[test]
fn a_last_edit_past_u64_runs_to_the_end_of_the_media() {
    // At a movie timescale of 1: one second (44,100 samples) from 0, then
    // about 2^60 seconds from 50,000.
    let file = mp4(100, Some(&[(1, 0), (1 << 60, 50_000)]), 1);
    let mut want = media(0, 44_100);
    want.extend(media(50_000, 100_000));
    for threads in [1, 3] {
        let (_, samples) = run(&file, threads, &Limits::default()).unwrap();
        assert!(
            samples == want,
            "{threads} threads: {} samples, {} wanted",
            samples.len(),
            want.len()
        );
    }
}

/// A seed: its file name, its edit list, its movie timescale.
type Seed = (&'static str, Vec<(u64, i64)>, u32);

/// Writes the seeds of the `decode` fuzz target for edit lists
/// (`fuzz/regressions/decode`): huge empty edits, at a movie timescale of
/// 1 and near 2^64 ticks, cuts and inner empty edits.
#[test]
#[ignore = "writes the fuzz seeds into COREAV_SEEDS"]
fn write_fuzz_seeds() {
    let dir = std::path::PathBuf::from(std::env::var("COREAV_SEEDS").unwrap());
    let seeds: [Seed; 5] = [
        (
            "edit-empty-u64-max-timescale-1.mp4",
            vec![(u64::MAX, -1), (1, 0)],
            1,
        ),
        (
            "edit-trailing-empty-near-u64-max.mp4",
            vec![(1, 0), (u64::MAX - 7, -1)],
            1,
        ),
        (
            "edit-empty-40-minutes.mp4",
            vec![(2_392_423_000, -1), (1000, 0)],
            1000,
        ),
        (
            "edit-cut-inner-empty.mp4",
            vec![(1000, 0), (500, -1), (1000, 5000), (700, 8150)],
            RATE,
        ),
        (
            "edit-rounding.mp4",
            vec![(1, -1), (1, 0), (1, -1), (1, 2000), (1, -1)],
            1000,
        ),
    ];
    for (name, edits, movie_timescale) in seeds {
        std::fs::write(dir.join(name), mp4(10, Some(&edits), movie_timescale)).unwrap();
    }
}
