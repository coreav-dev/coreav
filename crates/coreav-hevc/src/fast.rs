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

#[target_feature(enable = "bmi1,bmi2,lzcnt,movbe,popcnt")]
#[inline(never)]
fn run(
    bmi: Bmi,
    cabac: &mut Cabac<'_, '_>,
    contexts: &mut [Context],
    base: usize,
    increments: &[u8; 16],
    positions: usize,
) -> Result<u16> {
    cabac.decision_run(bmi, contexts, base, increments, positions)
}

impl Decide for Bmi {
    #[inline(always)]
    fn run(
        self,
        cabac: &mut Cabac<'_, '_>,
        contexts: &mut [Context],
        base: usize,
        increments: &[u8; 16],
        positions: usize,
    ) -> Result<u16> {
        unsafe { run(self, cabac, contexts, base, increments, positions) }
    }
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
    use super::{Bmi, Context, Decide};
    use crate::cabac::Portable;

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
