# HEVC deblocking

The driver owns boundary strength, QP derivation, protection and traversal. The kernels own thresholds, the four-line decisions and sample arithmetic. The implementation follows ITU-T H.265 V11 clause 8.7.2 and the specification-written scalar equations, not another decoder.

## Segment runs

Decoding time in this stage was spent around the kernel, not in it: every four-line segment was looked up, copied out of the picture, filtered through a separate call and copied back. The driver now walks each CTU's cell metadata as row slices and records an `EdgeSegment` for each candidate: its thresholds, strength and protected sides, or `EdgeSegment::SKIP`. One kernel call filters the whole run in place:

- a vertical-axis run covers four lines and boundaries eight samples apart;
- a horizontal-axis run covers one boundary cut into four-sample segments.

CTU lookups, the disabled flag, filter offsets and permission to cross a CTU boundary are resolved once per CTU and run. Vertical boundaries are visited in raster order of lines instead of one picture-high column at a time, which touches each line of samples once.

`EdgeSegment::luma` and `EdgeSegment::chroma` validate QP and offsets when they are built. A zero threshold, strength zero or two protected sides yield `SKIP`, because those segments cannot change a sample. A run checks its complete extent before any access. It checks the sample range of each active segment before filtering it; an out-of-range sample refuses the run, and segments already filtered stay written. The run returns the number of changed samples per boundary strength.

The four-line array functions remain as thin wrappers over one-segment runs, with their previous error order: luma validates samples before QP parameters, chroma the reverse.

## Lanes and numerical bounds

The AVX2 path in `simd/deblock.rs` filters two segments at a time, one per 128-bit lane. A lane holds four P-side lines followed by the four Q-side lines at the same distance from the boundary. Vertical-axis runs transpose into that layout; horizontal-axis runs load it directly. Both axes and both depths then share the same arithmetic.

Luma's activity, strong-filter and secondary-side decisions depend on the first and last of the four lines. They are computed for those lines and broadcast across the segment, never taken per line. Strong luma arithmetic computes both sides with the same weighted equations. Normal luma and chroma compute the rounded P-side delta once, then negate that rounded result for Q. Rounding an independently negated numerator would differ at ties and is not equivalent.

Samples are at most 1,023. The largest strong weighted sum is 8,188, the normal luma delta numerator has magnitude at most 12,284, and the chroma numerator has magnitude at most 5,119. The clipping threshold is at most 96, so ten times the threshold, signed differences, absolute values and secondary corrections fit signed 16-bit lanes. Final sample clipping and protected-side selection preserve the scalar results.

Unaligned intrinsics impose no alignment requirement, no padding is read, no allocation is introduced and no pointer escapes. Unsupported CPUs and the `scalar` feature use the scalar run, which gathers each segment and applies the scalar equations.

## Verification

Compare automatic and scalar runs across axes, depths, run lengths, strides, QPs, threshold offsets, strengths, protection, skipped segments and invalid samples, on buffers that end at the exact extent. A differential fuzz target does the same through the checked interface. The decoder's previous two-pass traversal remains as a test-only reference for random pictures. Native x86 Actions must prove runtime dispatch, and forced-scalar checks must exclude the unsafe module. Complete conformance runs in both modes.
