# HEVC coefficient scan lookup

Residual syntax uses the diagonal, horizontal and vertical scan orders in
H.265 clauses 6.5.3 and 7.4.9.11. The decoder currently walks diagonals for
each coefficient coordinate and searches that order again for the last
significant coefficient.

Generate forward coordinates and inverse positions at compile time for
the four admitted subblock-grid sizes: 1, 2, 4 and 8. Select the order once
per transform block. Keep ordinary checked slice access and preserve bin
order, context selection, coefficient levels and errors on malformed input.
The tables introduce neither allocation nor unsafe code.

Check every coordinate against the existing arithmetic scan and check the
inverse permutation exhaustively. Existing residual syntax tests, complete
conformance decoding and the original-file census remain correctness gates.
Compare decoder-only release builds at explicit commits on the same runner,
with alternating calls, complete output checks and a qualified binary oracle.

CABAC arithmetic and level decoding remain unchanged in the first candidate.
Consider further restructuring or assembly only after measuring this safe
candidate. Any later unsafe site must retain a safe reference, document its
memory preconditions and compare both implementations on arbitrary bytes.

## Sparse coefficient-level iteration

Level decoding visits a 16-position group once to read greater-than-one
flags. Retain that pass and collect the significant positions in a `u16`
mask. The sign and remaining-level passes then visit only the set bits,
from the highest scan position to the lowest. Context transitions, sign
hiding and Rice adaptation remain unchanged.

Keep the original three-pass implementation as a test-only reference.
Compare output, coefficient flags, contexts, carried group state and the
complete CABAC state on arbitrary masks and byte sources, including
truncation and exhausted bin budgets. Exhaust the position-mask domain in
unit tests and run the differential target on Actions before measuring.
This candidate uses checked access only and introduces no assembly.

## Word-based arithmetic decoding

The arithmetic decoder of 9.3.4.3 keeps its 9-bit offset above up to 54
lookahead bits in one `u64`, and refills whole bytes when an operation needs
more bits than remain. Renormalization then only lowers the lookahead
count. The reported position, the bit before a terminating bin, the picture
bin budget and every error stay those of the bit-serial decoder. After a
failed read the interval is unspecified, because a failed engine decodes
nothing more.

A bypass bin is one step of a long division of the offset by the range, so
one 32-bit division yields the next 16 bypass bins. Sign bits and
`coeff_abs_level_remaining` codewords take the bins they need from that
quotient. When fewer than 16 bits remain, when a codeword is longer or when
the bin budget does not cover it, the bins are decoded one at a time, which
gives the same bins, position and error as the serial order.

Significance flags are collected directly in the position mask, with context
increments tabulated by scan, neighbour pattern and scan position. A level
that is not significant is never stored.

The flags of one position group are decoded by one small function,
`decision_run`. It keeps the interval in local variables between refills and
charges the bin budget once for the whole run. A read past the end refunds the
bins that were not started, and a budget that does not cover the run falls back
to one flag at a time, so position, budget and error stay those of the serial
order. Holding the interval in local variables for a whole transform block was
also measured: it lowered the instruction count, but the state no longer fitted
in registers and time did not improve.

The bit-serial decoder and the serial block parser stay as test-only
references. Unit tests and the `levels` fuzz target compare results, output,
contexts, position, budget and phase on arbitrary bytes, including truncation,
exhausted budgets, PCM bits and restarts. All of it is safe code.

## Decisions in assembly

On x86-64 CPUs with BMI2, `coreav-hevc` computes one decision of 9.3.4.3.2 with
an `asm!` block in its private `fast` module. The block has no branch. It
computes the MPS result, then replaces it with the LPS result from a table when
the comparison says so. One table entry holds the LPS range, the renormalized
range, the shift and the next context with the bin, so the LPS case needs no
further work. Without the assembly, the second build described below took 0.973
of the time of the code before it on 24 inputs with one thread; with it, 0.944.

The same CPUs also get a second build of the coefficient parser. It is
the same safe source, inlined into one function that is compiled with BMI1,
BMI2, LZCNT, MOVBE and POPCNT. Functions that are kept out of line are the
exception, and are built for every x86-64 CPU: `decision_run`, which contains
the same assembly, `serial_remaining_level`, the rare bit-by-bit fallback for
escape codes, and the engine's `refill`. Building `decision_run` for the newer
CPUs too changed nothing (0.999 of the time), and inlining it was slower
(1.005). The `Cabac` engine looks for these features once when it is created,
and `residual::decode` chooses the build for each block.
Other syntax elements use the portable code: assembly there gained 0.2%, which
does not pay for a second path.

`Decide` is the interface between the parser and one decision. `Portable`
implements it in safe code for every CPU and is the reference. `fast::Bmi`
implements it in assembly, and a value of that type proves that the CPU has the
features. The assembly reads two constant tables and nothing else. It gets the
arithmetic state in registers and returns it, so refills, limits and errors stay
in safe code. A context is one byte, `pStateIdx << 1 | valMps`, which is also the
table index; the tables cover all 256 bytes, so no context value can read past
them.

`assembly_decisions_match_portable_ones_for_every_state_and_range` compares both
for every context byte and range, with offsets on both sides of the threshold.
`assembly_matches_the_serial_engine_among_all_other_operations` mixes assembly
decisions and runs with portable ones, bypass bins, terminating bins, PCM bits
and restarts, and compares every step with the bit-serial decoder. Both pass
without comparing anything on a CPU without BMI2, so CI also runs
`this_cpu_runs_the_assembly`, which fails there. CI runs both comparisons in a
release build as well: an unoptimized build reloads registers from the stack, so
it can hide a register that the assembly changes without declaring it.
The residual tests and the `levels` fuzz target compare each build with the
bit-serial decoder on arbitrary bytes. The `scalar` feature leaves the module
out, so the scalar conformance run checks the portable code alone.
