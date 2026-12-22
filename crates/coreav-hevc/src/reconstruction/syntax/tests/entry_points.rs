use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

const ITERATIONS: u64 = 250;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

fn layouts() -> Result<Vec<(&'static str, Fixture)>> {
    let mut spaced = fixture(80, 32, 8, false, 3)?;
    spaced.pps.uniform_tiles = false;
    spaced.pps.column_width[..2].copy_from_slice(&[1, 3]);
    spaced.layout = Layout::new(&spaced.sps, &spaced.pps)?;
    let mut grid = fixture(64, 64, 8, false, 2)?;
    grid.pps.tile_rows = 2;
    grid.layout = Layout::new(&grid.sps, &grid.pps)?;
    let mut uneven = fixture(96, 48, 8, false, 3)?;
    uneven.pps.uniform_tiles = false;
    uneven.pps.tile_rows = 2;
    uneven.pps.column_width[..2].copy_from_slice(&[1, 2]);
    uneven.pps.row_height[..1].copy_from_slice(&[2]);
    uneven.layout = Layout::new(&uneven.sps, &uneven.pps)?;
    let mut ten = fixture(80, 48, 10, false, 5)?;
    ten.pps.tile_rows = 3;
    ten.layout = Layout::new(&ten.sps, &ten.pps)?;
    Ok(vec![
        ("uniform 4x1", fixture(64, 32, 8, false, 4)?),
        ("columns 1,3,1", spaced),
        ("uniform 2x2", grid),
        ("columns 1,2,3 rows 2,1", uneven),
        ("uniform 8x1", fixture(128, 32, 8, false, 8)?),
        ("uniform 5x3 10-bit", ten),
    ])
}

fn partition(rng: &mut Rng, total: u32) -> Vec<(u32, u32, bool)> {
    let mut parts = Vec::new();
    let mut at = 0;
    while at < total {
        let span = if rng.below(3) == 0 {
            u64::from(total)
        } else {
            3
        };
        let count = (1 + rng.below(span) as u32).min(total - at);
        parts.push((at, count, at != 0 && rng.below(3) == 0));
        at += count;
    }
    parts
}

fn escape_map(rbsp: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut bytes = vec![38, 1];
    let mut map = Vec::with_capacity(rbsp.len() + 1);
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros == 2 && byte <= 3 {
            bytes.push(3);
            zeros = 0;
        }
        map.push(bytes.len());
        bytes.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    if zeros == 2 {
        bytes.push(3);
    }
    map.push(bytes.len());
    (bytes, map)
}

fn escape_with_true_lengths(slice: &mut TileSlice) {
    let (original, map) = escape_map(&slice.rbsp);
    let last = map.len() - 1;
    let mut boundary = 1usize;
    for length in &mut slice.lengths {
        let next = boundary + *length as usize;
        *length = (map[next.min(last)] - map[boundary.min(last)]) as u64;
        boundary = next;
    }
    slice.original = original;
}

fn plain_sample(byte: u8) -> bool {
    byte < 0xf0 && byte != 0x80 && !(0x86..=0x8c).contains(&byte)
}

fn mutate(rng: &mut Rng, slices: &mut [TileSlice], kind: u64) {
    let index = rng.below(slices.len() as u64) as usize;
    let with_entries: Vec<usize> = (0..slices.len())
        .filter(|&i| !slices[i].lengths.is_empty())
        .collect();
    let entry_slice = |rng: &mut Rng| {
        (!with_entries.is_empty())
            .then(|| with_entries[rng.below(with_entries.len() as u64) as usize])
    };
    match kind {
        1..=9 | 16 => {
            let Some(s) = entry_slice(rng) else { return };
            let slice = &mut slices[s];
            let n = slice.lengths.len();
            let i = rng.below(n as u64) as usize;
            let total = slice.original.len() as u64;
            match kind {
                1 => slice.lengths[i] = 0,
                2 => slice.lengths[i] = slice.lengths[i].saturating_add(1 + rng.below(3)),
                3 => slice.lengths[i] = slice.lengths[i].saturating_sub(1 + rng.below(3)),
                4 => slice.lengths[i] = 1 << (32 + rng.below(31)),
                5 => slice.lengths[i] = u64::MAX - rng.below(4),
                6 => slice
                    .lengths
                    .insert(rng.below(n as u64 + 1) as usize, 1 + rng.below(800)),
                7 => {
                    slice.lengths.remove(i);
                }
                8 => slice.lengths.swap(i, rng.below(n as u64) as usize),
                9 => slice.lengths[i] = total + rng.below(4),
                _ => {
                    let value = slice.lengths[i] / 2 + 1;
                    slice.lengths.iter_mut().for_each(|length| *length = value);
                }
            }
        }
        10 => {
            let slice = &mut slices[index];
            let at = rng.below(slice.rbsp.len() as u64) as usize;
            slice.rbsp[at] ^= 1 << rng.below(8);
            slice.original = escaped(&slice.rbsp);
        }
        11 => {
            let slice = &mut slices[index];
            let at = rng.below(slice.rbsp.len() as u64) as usize;
            slice.rbsp[at] = 0;
            slice.original = escaped(&slice.rbsp);
        }
        12 => {
            let slice = &mut slices[index];
            let cut = 1 + rng.below(slice.rbsp.len() as u64 - 1) as usize;
            let keep = slice.rbsp.len() - cut.min(slice.rbsp.len() - 1);
            slice.rbsp.truncate(keep);
            slice.original = escaped(&slice.rbsp);
        }
        13 | 14 => {
            let slice = &mut slices[index];
            for _ in 0..1 + rng.below(4) {
                if slice.rbsp.len() < 400 {
                    break;
                }
                let at = 4 + rng.below(slice.rbsp.len() as u64 - 300) as usize;
                if !slice.rbsp[at..at + 8]
                    .iter()
                    .all(|&byte| plain_sample(byte))
                {
                    continue;
                }
                let run = 3 + rng.below(6) as usize;
                for byte in &mut slice.rbsp[at..at + run] {
                    if plain_sample(*byte) {
                        *byte = 0;
                    }
                }
            }
            if kind == 13 {
                escape_with_true_lengths(slice);
            } else {
                slice.original = escaped(&slice.rbsp);
            }
        }
        17 => {
            let Some(s) = entry_slice(rng) else { return };
            let slice = &mut slices[s];
            let i = rng.below(slice.lengths.len() as u64) as usize;
            let end = slice.lengths[..=i]
                .iter()
                .fold(1u64, |at, length| at.saturating_add(*length)) as usize;
            if (4..=slice.rbsp.len()).contains(&end) {
                let at = end - 1 - rng.below(3) as usize;
                slice.rbsp[at] = rng.next() as u8;
                slice.original = escaped(&slice.rbsp);
            }
        }
        18 => {
            let first = 1 + rng.below(17);
            mutate(rng, slices, first);
            let second = 1 + rng.below(17);
            mutate(rng, slices, second);
        }
        _ => {}
    }
}

fn serial(inputs: &[SliceInput<'_>], allowance: u64, limit: usize) -> (Result<()>, Frame, u64) {
    let mut frame = Frame::new(&inputs[0], 0, usize::MAX).unwrap();
    let mut budget = allowance;
    let result = super::super::super::caught(|| {
        for input in inputs {
            frame.decode(*input, &mut budget, 0, limit)?;
        }
        Ok(())
    });
    (result, frame, budget)
}

fn compare(inputs: &[SliceInput<'_>], allowance: u64, limit: usize, threads: usize) -> bool {
    let (expected, reference, reference_budget) = serial(inputs, allowance, limit);
    let mut frame = Frame::new(&inputs[0], 0, usize::MAX).unwrap();
    let mut budget = allowance;
    match frame.decode_tiles(inputs, None, &mut budget, 0, limit, threads, None) {
        Ok(Some(_)) => {
            assert_eq!(expected, Ok(()));
            assert_eq!(budget, reference_budget);
            assert_same_tiles(&frame, &reference);
            true
        }
        Ok(None) => {
            assert_eq!((budget, frame.next_ctu), (allowance, 0));
            let result = super::super::super::caught(|| {
                for input in inputs {
                    frame.decode(*input, &mut budget, 0, limit)?;
                }
                Ok(())
            });
            assert_eq!((&result, budget), (&expected, reference_budget));
            if result.is_err() {
                frame.planes.clone_from(&reference.planes);
            }
            assert_same_tiles(&frame, &reference);
            false
        }
        Err(error) => panic!("decode_tiles returned {error:?}"),
    }
}

#[test]
fn lying_entry_points_and_corrupt_substreams_match_serial_decoding() -> Result<()> {
    let mut parallel = 0;
    let mut cases = 0;
    for (name, fixture) in layouts()? {
        let total = fixture.layout.width * fixture.layout.height;
        for iteration in 0..ITERATIONS {
            let seed = 0x5eed_0578
                ^ iteration.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ (name.len() as u64) << 56;
            let mut rng = Rng(seed | 1);
            let parts = partition(&mut rng, total);
            let Ok(mut slices) = tile_slices(&fixture, &parts) else {
                continue;
            };
            let (base, _, base_budget) =
                serial(&tile_inputs(&fixture, &slices), BUDGET, usize::MAX);
            if base.is_err() {
                continue;
            }
            let kind = rng.below(19);
            mutate(&mut rng, &mut slices, kind);
            let (allowance, limit) = match rng.below(8) {
                0 => (rng.below(BUDGET - base_budget + 2), usize::MAX),
                1 => (BUDGET, 1 << (14 + rng.below(8))),
                _ => (BUDGET, usize::MAX),
            };
            let inputs = tile_inputs(&fixture, &slices);
            for threads in [2, 3, 4, 8] {
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    compare(&inputs, allowance, limit, threads)
                }));
                let Ok(tiled) = outcome else {
                    panic!("{name} seed {seed:#x} parts {parts:?} kind {kind} threads {threads}");
                };
                parallel += usize::from(tiled);
                cases += 1;
            }
        }
    }
    assert!(
        cases > 2000 && parallel > cases / 4,
        "{parallel} of {cases}"
    );
    Ok(())
}
