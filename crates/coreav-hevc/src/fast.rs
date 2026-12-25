//! The parser's hot path for x86-64 CPUs with BMI2, and the crate's only `unsafe`
//! (`docs/design/hevc-entropy.md`, "Decisions in assembly", and `docs/unsafe-sites.md`).
//!
//! It has two sites. `bmi-entry` calls a second build of the coefficient parser, compiled for
//! these CPUs from the same safe source. `decision` computes one decision in `asm!`; its safe
//! reference is [`Portable`](crate::cabac::Portable).

#![allow(unsafe_code)]

use core::arch::asm;
use core::mem::offset_of;

use crate::{
    Result,
    cabac::{Cabac, Context, Decide, Decision, RANGE_TAB_LPS, TRANS_IDX_LPS, TRANS_IDX_MPS},
    residual::{self, Block, Contexts, Decoded},
};

unsafe extern "C" {
    fn mallopt(param: i32, value: i32) -> i32;
}

pub(crate) fn keep_heap() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        mallopt(-4, 0);
        mallopt(-1, i32::MAX);
    });
}

/// Evidence that the CPU has BMI1, BMI2, LZCNT, MOVBE and POPCNT. [`Bmi::detect`] is the only
/// constructor.
#[derive(Clone, Copy)]
pub(crate) struct Bmi {
    _detected: (),
}

impl Bmi {
    pub(crate) fn detect() -> Option<Self> {
        let all = std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("lzcnt")
            && std::is_x86_feature_detected!("movbe")
            && std::is_x86_feature_detected!("popcnt");
        all.then_some(Self { _detected: () })
    }

    #[inline(always)]
    pub(crate) fn decode(
        self,
        cabac: &mut Cabac<'_, '_>,
        contexts: &mut Contexts,
        block: Block,
        output: &mut [i16],
    ) -> Result<Decoded> {
        // SAFETY (site `bmi-entry`): `self` proves that the CPU has every feature `decode` is
        // compiled for. `decode` has no other precondition.
        unsafe { decode(self, cabac, contexts, block, output) }
    }
}

#[target_feature(enable = "bmi1,bmi2,lzcnt,movbe,popcnt")]
fn decode(
    bmi: Bmi,
    cabac: &mut Cabac<'_, '_>,
    contexts: &mut Contexts,
    block: Block,
    output: &mut [i16],
) -> Result<Decoded> {
    residual::decode_with(bmi, cabac, contexts, block, output)
}

/// The tables `decision` reads, together so that one register addresses both. The alignment
/// keeps every entry of `lps` inside one cache line.
#[repr(C, align(64))]
struct Tables {
    /// Indexed by `4 * context + (range >> 6 & 3)` for every context byte. The fields are the
    /// LPS range, that range renormalized, its renormalization shift, and the next context with
    /// the bin in bit 8.
    lps: [[u16; 4]; 1024],
    /// The next context after an MPS, with the bin in bit 8, for every context byte.
    mps: [u16; 256],
}

static TABLES: Tables = tables();

#[allow(clippy::indexing_slicing)] // Constant evaluation: out of range fails the build.
const fn tables() -> Tables {
    let mut out = Tables {
        lps: [[0; 4]; 1024],
        mps: [0; 256],
    };
    let mut context = 0;
    while context < 256 {
        let (state, mps) = (context >> 1 & 63, (context & 1) as u16);
        let next = (TRANS_IDX_LPS[state] as u16) << 1 | (mps ^ (state == 0) as u16);
        let mut column = 0;
        while column < 4 {
            let range = RANGE_TAB_LPS[state][column] as u16;
            let shift = range.leading_zeros() as u16 - 7;
            out.lps[4 * context + column] = [range, range << shift, shift, next | (mps ^ 1) << 8];
            column += 1;
        }
        out.mps[context] = (TRANS_IDX_MPS[state] as u16) << 1 | mps | mps << 8;
        context += 1;
    }
    out
}

impl Decide for Bmi {
    #[inline(always)]
    fn decide(self, context: Context, value: u64, range: u32, lookahead: u32) -> Decision {
        let mut value = value;
        let mut range = range;
        let next: u64;
        let shift: u64;
        // SAFETY (site `decision`): the block reads only `TABLES`. The entry read from `lps` is
        // `4 * context + column`, at most 1023, because `context` is a zero-extended byte and
        // `column` is masked to 0 to 3; the four fields end 8 bytes after its start. The entry
        // read from `mps` is `context`, at most 255. The block writes no memory, uses no stack,
        // and its BMI2 instructions exist because `self` proves the feature. Every other operand
        // is a register, so no value of `value`, `range` or `lookahead` affects an address.
        unsafe {
            asm!(
                "rorx {entry:e}, {range:e}, 6",
                "and {entry:e}, 3",
                "lea {entry}, [{entry} + 4*{context}]",
                "movzx {next:e}, word ptr [{tables} + 2*{context} + {mps}]",
                "movzx {threshold:e}, word ptr [{tables} + 8*{entry}]",
                "sub {range:e}, {threshold:e}",
                "shlx {threshold}, {range:r}, {lookahead:r}",
                // An MPS range is at least 128, so renormalization shifts by 0 or 1.
                "rorx {shift:e}, {range:e}, 8",
                "xor {shift:e}, 1",
                "shlx {range:e}, {range:e}, {shift:e}",
                "mov {context}, {value}",
                "sub {context}, {threshold}",
                "cmovae {value}, {context}",
                "cmovae {range:x}, word ptr [{tables} + 8*{entry} + 2]",
                "cmovae {shift:x}, word ptr [{tables} + 8*{entry} + 4]",
                "cmovae {next:x}, word ptr [{tables} + 8*{entry} + 6]",
                context = inout(reg) u64::from(context.byte()) => _,
                tables = in(reg) &TABLES,
                mps = const offset_of!(Tables, mps),
                value = inout(reg) value,
                range = inout(reg) range,
                lookahead = in(reg) lookahead,
                next = out(reg) next,
                shift = out(reg) shift,
                entry = out(reg) _,
                threshold = out(reg) _,
                options(pure, readonly, nostack),
            );
        }
        Decision {
            value,
            range,
            // The bits above the low five are left over from `rorx`; `shlx` ignores them.
            shift: shift as u32 & 31,
            next: Context::from_byte(next as u8),
            bin: next & 256 != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Bmi, Cabac, Context, Decide};
    use crate::cabac::{BYPASS_WINDOW, Portable, reference};

    #[test]
    #[ignore = "fails on a CPU without BMI2; CI runs it on Linux x86-64"]
    fn this_cpu_runs_the_assembly() {
        assert!(Bmi::detect().is_some());
        assert!(Cabac::new(&[0; 8], &mut 0).unwrap().bmi.is_some());
    }

    #[test]
    fn assembly_matches_the_serial_engine_among_all_other_operations() {
        let Some(bmi) = Bmi::detect() else {
            return;
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |end: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16) % end
        };
        let (mut runs, mut errors, mut restarts) = (0, 0, 0);
        for round in 0..4000 {
            let dense = below(3) == 0;
            let mut bytes: Vec<u8> = (0..below(200))
                .map(|_| if dense { 255 } else { below(256) as u8 })
                .collect();
            if let Some(first) = bytes.first_mut() {
                *first = (*first).min(254);
            }
            let budget = if below(4) == 0 { below(60) } else { 1 << 40 };
            let (mut fast_budget, mut serial_budget) = (budget, budget);
            let (mut fast, mut serial) = match (
                Cabac::new(&bytes, &mut fast_budget),
                reference::Cabac::new(&bytes, &mut serial_budget),
            ) {
                (Ok(fast), Ok(serial)) => (fast, serial),
                (fast, serial) => {
                    assert_eq!(fast.err(), serial.err());
                    continue;
                }
            };
            let mut contexts: [Context; 24] =
                std::array::from_fn(|_| Context::from_byte(below(128) as u8));
            let mut serial_contexts = contexts;
            let alternate = round % 2 == 0;
            loop {
                let portable = alternate && below(2) == 0;
                let operation = below(28);
                let (got, expected) = match operation {
                    0..=3 => (
                        fast.terminate().map(u32::from),
                        serial.terminate().map(u32::from),
                    ),
                    4..=5 => (fast.bypass().map(u32::from), serial.bypass().map(u32::from)),
                    6..=7 => {
                        let count = 1 + below(16) as u32;
                        match fast.bypass_window() {
                            Some(window) if fast.consume_bypass(window, count) => (
                                Ok(window >> (BYPASS_WINDOW - count)),
                                (0..count).try_fold(0, |bins, _| {
                                    Ok(bins << 1 | u32::from(serial.bypass()?))
                                }),
                            ),
                            _ => continue,
                        }
                    }
                    8..=14 => {
                        runs += 1;
                        let increments: [u8; 16] = std::array::from_fn(|_| below(9) as u8);
                        let (base, positions) = (below(15) as usize, 2 + below(15) as usize);
                        let got = if portable {
                            fast.decision_run(Portable, &mut contexts, base, &increments, positions)
                        } else {
                            fast.decision_run(bmi, &mut contexts, base, &increments, positions)
                        };
                        let expected = increments[1..positions].iter().rev().try_fold(
                            0,
                            |flags, &increment| {
                                let context = &mut serial_contexts[base + usize::from(increment)];
                                Ok(flags << 1 | u32::from(serial.decision(context)?))
                            },
                        );
                        (got.map(u32::from), expected)
                    }
                    _ => {
                        let index = below(24) as usize;
                        let context = &mut contexts[index];
                        let got = if portable {
                            fast.decide(Portable, context)
                        } else {
                            fast.decide(bmi, context)
                        };
                        let expected = serial.decision(&mut serial_contexts[index]);
                        (got.map(u32::from), expected.map(u32::from))
                    }
                };
                assert_eq!(got, expected, "round {round}, operation {operation}");
                assert_eq!(contexts, serial_contexts, "round {round}");
                assert!(fast.agrees(&serial), "round {round}, operation {operation}");
                if got.is_err() {
                    errors += 1;
                    break;
                }
                if operation < 4 && got == Ok(1) {
                    let width = below(33) as u32;
                    assert_eq!(fast.raw_bits(width), serial.raw_bits(width));
                    let padding = (8 - fast.position() as u32 % 8) % 8;
                    assert_eq!(fast.raw_bits(padding), serial.raw_bits(padding));
                    let restarted = fast.restart();
                    assert_eq!(restarted, serial.restart());
                    if restarted.is_err() {
                        break;
                    }
                    assert!(fast.agrees(&serial), "round {round}");
                    restarts += 1;
                }
            }
        }
        assert!(
            runs > 10_000 && errors > 1000 && restarts > 100,
            "{runs} {errors} {restarts}"
        );
    }

    #[test]
    fn assembly_decisions_match_portable_ones_for_every_state_and_range() {
        let Some(bmi) = Bmi::detect() else {
            return;
        };
        for byte in 0..=255 {
            let context = Context::from_byte(byte);
            for range in 256..=510u32 {
                for lookahead in [0, 1, 7, 8, 31, 32, 54] {
                    let lps = u32::from(
                        super::TABLES.lps[4 * usize::from(byte) + (range as usize >> 6 & 3)][0],
                    );
                    let threshold = u64::from(range - lps) << lookahead;
                    let end = u64::from(range) << lookahead;
                    for value in [
                        0,
                        threshold / 2,
                        threshold - 1,
                        threshold,
                        (threshold + end) / 2,
                        end - 1,
                    ] {
                        assert_eq!(
                            bmi.decide(context, value, range, lookahead),
                            Portable.decide(context, value, range, lookahead),
                            "context {byte}, range {range}, lookahead {lookahead}, value {value}"
                        );
                    }
                }
            }
        }
    }
}
