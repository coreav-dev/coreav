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
