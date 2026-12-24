# HEVC deblocking

The driver owns boundary strength, QP derivation, protection and traversal. The kernels own thresholds, the four-line decisions and sample arithmetic. The implementation follows ITU-T H.265 V11 clause 8.7.2 and the specification-written scalar equations, not another decoder.

## Segment runs

Decoding time in this stage was spent around the kernel, not in it: every four-line segment was looked up, copied out of the picture, filtered through a separate call and copied back. The driver now walks each CTU's cell metadata as row slices and records an `EdgeSegment` for each candidate: its thresholds, strength and protected sides, or `EdgeSegment::SKIP`. One kernel call filters the whole run in place:

- a vertical-axis run covers four lines and boundaries eight samples apart;
- a horizontal-axis run covers one boundary cut into four-sample segments.

CTU lookups, the disabled flag, filter offsets and permission to cross a CTU boundary are resolved once per CTU and run. Vertical boundaries are visited in raster order of lines instead of one picture-high column at a time, which touches each line of samples once.

## Decisions per segment

Most of the work before the kernel call is deciding which segments to filter and how strongly. A run does it in this order:

1. Collect the coded edges of the run into a bit mask. A run without any ends here.
2. If the run touches the edge of its CTU, check once whether filtering may cross it. Pictures, tiles and slices only change at CTU edges, so one answer holds for every segment on that edge.
3. Give each remaining segment its boundary strength. An intra side gives two. A residual on a transform or coding block edge gives one. Two sides with equal lists, references and vectors give zero without looking up any reference picture. Only the other segments need the full motion comparison of clause 8.7.2.4.

Thresholds come from Table 8-12 stored as two byte arrays, indexed by the clamped Q.

Each direction is compiled separately, because its cell pitch and neighbour offset are constants. The runs still follow whole picture lines. Finishing one CTU before the next was measured too, and was slower on most inputs.

`EdgeSegment::luma` and `EdgeSegment::chroma` validate QP and offsets when they are built. A zero threshold, strength zero or two protected sides yield `SKIP`, because those segments cannot change a sample. A run checks its complete extent before any access. It checks the sample range of each active segment before filtering it; an out-of-range sample refuses the run, and segments already filtered stay written. The run returns the number of changed samples per boundary strength.

The four-line array functions remain as thin wrappers over one-segment runs, with their previous error order: luma validates samples before QP parameters, chroma the reverse.

## Lanes and numerical bounds

The AVX2 path in `simd/deblock.rs` filters two segments at a time, one per 128-bit lane. A lane holds four P-side lines followed by the four Q-side lines at the same distance from the boundary. Vertical-axis runs transpose into that layout; horizontal-axis runs load it directly. Both axes and both depths then share the same arithmetic.

Luma's activity, strong-filter and secondary-side decisions depend on the first and last of the four lines. They are computed for those lines and broadcast across the segment, never taken per line. Strong luma arithmetic computes both sides with the same weighted equations. Normal luma and chroma compute the rounded P-side delta once, then negate that rounded result for Q. Rounding an independently negated numerator would differ at ties and is not equivalent.

Samples are at most 1,023. The largest strong weighted sum is 8,188, the normal luma delta numerator has magnitude at most 12,284, and the chroma numerator has magnitude at most 5,119. The clipping threshold is at most 96, so ten times the threshold, signed differences, absolute values and secondary corrections fit signed 16-bit lanes. Final sample clipping and protected-side selection preserve the scalar results.

Unaligned intrinsics impose no alignment requirement, no padding is read, no allocation is introduced and no pointer escapes. Unsupported CPUs and the `scalar` feature use the scalar run, which gathers each segment and applies the scalar equations.

## Verification

Compare automatic and scalar runs across axes, depths, run lengths, strides, QPs, threshold offsets, strengths, protection, skipped segments and invalid samples, on buffers that end at the exact extent. A differential fuzz target does the same through the checked interface. The decoder's previous two-pass traversal remains as a test-only reference for random pictures. It derives every strength with the full comparison, so it also checks the shortcuts above. A separate test compares both threshold tables with the ranges of Table 8-12 for every QP and offset. Native x86 Actions must prove runtime dispatch, and forced-scalar checks must exclude the unsafe module. Complete conformance runs in both modes.
