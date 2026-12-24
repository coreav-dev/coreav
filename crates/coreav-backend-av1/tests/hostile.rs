//! Hostile and rearranged input through the decode boundary, on the
//! published test vectors (`COREAV_AV1_VECTORS`, as in `tests/vectors.rs`):
//! a stream without temporal delimiters, or whose sequence header comes
//! only from its `av1C` record, gives the same frames; and mutated streams
//! (flipped, truncated, dropped, repeated, swapped and inserted bytes, OBUs
//! and packets) never panic, never run past their deadline by much, and
//! after a failed call every call fails.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use coreav_backend_av1::{NativeAv1, NativeOptions};
use coreav_decode::{
    Backend, Codec, CodecConfig, ConfigKind, Error, ErrorKind, Limits, Packet, Policy, StreamConfig,
};

#[allow(dead_code, unused_imports, reason = "each test uses part of it")]
mod support;
use support::{decode, manifest, md5_hex, units};

const TEMPORAL_DELIMITER: u8 = 2;
const SEQUENCE_HEADER: u8 = 1;

fn vectors_dir() -> PathBuf {
    std::env::var_os("COREAV_AV1_VECTORS")
        .expect("COREAV_AV1_VECTORS")
        .into()
}

/// The OBUs of a temporal unit whose OBUs all have size fields; the rest
/// of the unit when one does not parse.
fn obus(unit: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < unit.len() {
        let header = unit[at];
        let mut next = at + 1 + usize::from((header >> 2) & 1);
        let mut size = 0usize;
        let mut shift = 0;
        loop {
            let Some(&byte) = unit.get(next) else {
                out.push(&unit[at..]);
                return out;
            };
            next += 1;
            if shift < 56 {
                size |= usize::from(byte & 0x7f) << shift;
            }
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
        }
        let end = next.saturating_add(size).min(unit.len());
        out.push(&unit[at..end]);
        at = end;
    }
    out
}

fn obu_type(obu: &[u8]) -> u8 {
    (obu[0] >> 3) & 0xf
}

fn without(unit: &[u8], kind: u8) -> Vec<u8> {
    obus(unit)
        .into_iter()
        .filter(|o| obu_type(o) != kind)
        .flatten()
        .copied()
        .collect()
}

/// The published vectors read in low-overhead format with size fields.
fn streams() -> Vec<(String, Vec<Vec<u8>>)> {
    let dir = vectors_dir();
    manifest()
        .into_iter()
        .map(|(name, _)| {
            let data = std::fs::read(dir.join(&name)).unwrap();
            let packets = units(&name, &data)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect();
            (name, packets)
        })
        .collect()
}

fn md5s(units: &[Vec<u8>], stream: &StreamConfig) -> Result<Vec<String>, String> {
    let refs: Vec<&[u8]> = units.iter().map(Vec::as_slice).collect();
    decode(&refs, false, stream).map(|frames| frames.iter().map(|(_, f)| md5_hex(f)).collect())
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn rearranged_streams_give_the_same_frames() {
    let plain = StreamConfig::new(Codec::Av1);
    let mut failures = Vec::new();
    let mut checked = 0;
    for (name, packets) in streams() {
        let Ok(want) = md5s(&packets, &plain) else {
            failures.push(format!("{name}: does not decode"));
            continue;
        };
        let no_td: Vec<Vec<u8>> = packets
            .iter()
            .map(|u| without(u, TEMPORAL_DELIMITER))
            .collect();
        if md5s(&no_td, &plain).as_ref() != Ok(&want) {
            failures.push(format!("{name}: without temporal delimiters"));
        }
        let first_sequence = packets
            .iter()
            .flat_map(|u| obus(u))
            .find(|o| obu_type(o) == SEQUENCE_HEADER)
            .map(<[u8]>::to_vec);
        let Some(sequence) = first_sequence else {
            failures.push(format!("{name}: no sequence header"));
            continue;
        };
        let record = StreamConfig {
            config: Some(CodecConfig {
                kind: ConfigKind::Av1c,
                data: [&[0x81, 0x00, 0x0c, 0x00], sequence.as_slice()].concat(),
            }),
            ..StreamConfig::new(Codec::Av1)
        };
        let all_same = packets
            .iter()
            .flat_map(|u| obus(u))
            .filter(|o| obu_type(o) == SEQUENCE_HEADER)
            .all(|o| o == sequence.as_slice());
        if all_same {
            let no_sequence: Vec<Vec<u8>> = packets
                .iter()
                .map(|u| without(u, SEQUENCE_HEADER))
                .collect();
            if md5s(&no_sequence, &record).as_ref() != Ok(&want) {
                failures.push(format!("{name}: sequence header from av1C only"));
            }
        }
        checked += 1;
    }
    println!("{checked} vectors rearranged give the same frames");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(checked > 0);
}

/// xorshift64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(rng: &mut Rng, packets: &[Vec<u8>], pool: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out = packets.to_vec();
    for _ in 0..1 + rng.below(3) {
        let i = rng.below(out.len());
        let unit = out[i].clone();
        let parts: Vec<Vec<u8>> = obus(&unit).into_iter().map(<[u8]>::to_vec).collect();
        match rng.below(10) {
            0 if !unit.is_empty() => {
                let j = rng.below(unit.len());
                out[i][j] ^= 1 << rng.below(8);
            }
            1 => out[i].truncate(rng.below(unit.len() + 1)),
            2 if parts.len() > 1 => {
                let k = rng.below(parts.len());
                out[i] = parts
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != k)
                    .flat_map(|(_, p)| p.clone())
                    .collect();
            }
            3 if !parts.is_empty() => {
                let k = rng.below(parts.len());
                out[i].extend_from_slice(&parts[k]);
            }
            4 if out.len() > 1 => {
                out.remove(i);
            }
            5 => {
                let j = rng.below(out.len());
                out.swap(i, j);
            }
            6 => out.insert(i, pool[rng.below(pool.len())].clone()),
            7 => {
                let j = rng.below(unit.len() + 1);
                out[i].insert(j, rng.next() as u8);
            }
            8 if unit.len() > 4 => {
                let j = rng.below(unit.len() - 4);
                for byte in &mut out[i][j..j + 4] {
                    *byte = rng.next() as u8;
                }
            }
            _ => {
                let j = rng.below(out.len());
                let extra = out[j].clone();
                out[i].extend_from_slice(&extra);
            }
        }
    }
    out
}

/// Sends every packet, receiving after each when `receive`: the frames and
/// the error of the call that failed. After a failure every call must fail.
fn hostile_run(
    packets: &[Vec<u8>],
    options: NativeOptions,
    receive: bool,
    limits: &Limits,
) -> (Vec<String>, Option<Error>) {
    let mut frames = Vec::new();
    let backend = NativeAv1::with_options(options);
    let Ok(opened) = coreav_decode::open(
        &StreamConfig::new(Codec::Av1),
        &Policy::default(),
        limits,
        &[&backend],
    ) else {
        panic!("the backend opens every AV1 stream");
    };
    let mut decoder = opened.decoder;
    fn packet(data: &[u8], pts: i64) -> Packet<'_> {
        Packet {
            data,
            pts: Some(pts),
            dts: None,
            keyframe: false,
            discard: false,
        }
    }
    let mut failed = None;
    for (pts, data) in packets.iter().enumerate() {
        failed = decoder.send_packet(&packet(data, pts as i64)).err();
        while failed.is_none() && receive {
            match decoder.receive_frame() {
                Ok(Some(frame)) => frames.push(md5_hex(&frame)),
                Ok(None) => break,
                Err(e) => failed = Some(e),
            }
        }
        if failed.is_some() {
            break;
        }
    }
    if failed.is_none() {
        failed = decoder.send_eof().err();
        while failed.is_none() {
            match decoder.receive_frame() {
                Ok(Some(frame)) => frames.push(md5_hex(&frame)),
                Ok(None) => break,
                Err(e) => failed = Some(e),
            }
        }
    }
    if failed.is_some() {
        for data in packets.iter().take(2) {
            assert!(decoder.send_packet(&packet(data, 0)).is_err());
            assert!(decoder.receive_frame().is_err());
        }
        assert!(decoder.send_eof().is_err());
    }
    (frames, failed)
}

/// Runs `decode` with a deadline a quarter of `time`, the time its frame
/// takes, until the deadline passes in it: the first error must be the
/// timeout, before any frame. How fast a host is varies, so a run that ends
/// in time tries half the deadline next. A run that ends after its deadline
/// without the timeout tries again, because its last check of the time may
/// have been just before.
fn times_out(time: Duration, decode: impl Fn(&Limits) -> (usize, Option<Error>)) {
    let mut timeout = time / 4;
    for _ in 0..20 {
        let limits = Limits {
            timeout,
            ..Limits::default()
        };
        let start = Instant::now();
        let (frames, error) = decode(&limits);
        let late = start.elapsed() >= timeout;
        if let Some(error) = error {
            assert_eq!(error.kind, ErrorKind::Timeout);
            if frames == 0 {
                return;
            }
        }
        if !late {
            timeout /= 2;
        }
    }
    panic!("no run that passes its deadline times out");
}

/// The deadline passes while a call waits for the slowest frame:
/// `receive_frame`, or `send_packet` with a packet that ends the stream after
/// it.
#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn a_wait_past_the_deadline_is_a_timeout() {
    let name = "av1-1-b8-16-intra_only-intrabc-extreme-dv.ivf";
    let data = std::fs::read(vectors_dir().join(name)).unwrap();
    let first = units(name, &data)[0].to_vec();
    let options = |threads| NativeOptions {
        threads: Some(threads),
        ..NativeOptions::default()
    };
    let alone = std::slice::from_ref(&first);
    let time = || {
        let start = Instant::now();
        let (frames, error) = hostile_run(alone, options(1), true, &Limits::default());
        assert!(frames.len() == 1 && error.is_none());
        start.elapsed()
    };
    let time = (0..5).map(|_| time()).min().unwrap();
    for threads in [1, 2] {
        times_out(time, |limits| {
            let (frames, error) = hostile_run(alone, options(threads), true, limits);
            (frames.len(), error)
        });
    }
    times_out(time, |limits| {
        let mut decoder = NativeAv1::with_options(options(2))
            .open(&StreamConfig::new(Codec::Av1), limits)
            .unwrap();
        let cut = &first[..first.len() / 2];
        let error = [&first, cut].into_iter().find_map(|data| {
            let sent = decoder.send_packet(&Packet {
                data,
                pts: None,
                dts: None,
                keyframe: false,
                discard: false,
            });
            sent.err()
        });
        (0, error)
    });
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn mutated_streams_fail_cleanly() {
    let small: Vec<Vec<Vec<u8>>> = streams()
        .into_iter()
        .map(|(_, packets)| packets)
        .filter(|p| p.iter().map(Vec::len).sum::<usize>() < 64 << 10)
        .collect();
    let pool: Vec<Vec<u8>> = small.iter().flatten().cloned().collect();
    let timeout = Duration::from_secs(5);
    let limits = Limits {
        max_memory_bytes: 256 << 20,
        max_pending_bytes: 1 << 20,
        max_decoded_bytes: 64 << 20,
        timeout,
        ..Limits::default()
    };
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut failed, mut worst) = (0, Duration::ZERO);
    let runs = 400;
    for run in 0..runs {
        let source = rng.below(small.len());
        let packets = mutate(&mut rng, &small[source], &pool);
        let keyframes_only = rng.below(2) == 1;
        let receive = rng.below(4) != 0;
        let start = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| {
            [1, 2 + rng.below(7)].map(|threads| {
                let options = NativeOptions {
                    keyframes_only,
                    threads: Some(threads),
                };
                hostile_run(&packets, options, receive, &limits)
            })
        }));
        worst = worst.max(start.elapsed());
        let [one, many] = result.unwrap_or_else(|_| panic!("run {run} panicked"));
        let kind = |outcome: &Option<Error>| outcome.as_ref().map(|e| e.kind);
        let late = [&one.1, &many.1].map(|e| kind(e) == Some(ErrorKind::Timeout));
        if receive && late == [false, false] {
            assert!(one.0 == many.0, "run {run}");
            let reason = |e: &Option<Error>| e.as_ref().map(|e| e.message.to_string());
            assert_eq!(kind(&one.1), kind(&many.1), "run {run}");
            assert_eq!(reason(&one.1), reason(&many.1), "run {run}");
        }
        failed += usize::from(one.1.is_some());
    }
    println!(
        "{runs} mutated streams of {} vectors: {failed} failed cleanly, the slowest in {worst:?}",
        small.len()
    );
    // The deadline is checked between OBUs: one OBU may run past it.
    assert!(worst < 3 * timeout, "a run took {worst:?}");
    assert!(failed > 0 && failed < runs);
}
