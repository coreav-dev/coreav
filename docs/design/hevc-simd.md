# HEVC inter interpolation kernels

This is the first milestone-5 family for the opt-in HEVC decoder. It changes reference sampling and separable interpolation only. Parsing, reconstruction decisions, output ordering, backend selection, default features and licences stay unchanged. Algorithms come only from ITU-T H.265 V11 (01/2026), clause 8.5.3.3.3 and Tables 8-8/8-9. Vendor ISA documentation defines intrinsic semantics.

## Scoped SIMD policy

Only the private `simd` module of `coreav-kernels-hevc` may contain unsafe SIMD arithmetic. The crate copies the workspace lint table with `unsafe_code = "deny"`; every other production module forbids unsafe code. No parser, decoder, backend or consumer gains an exception. Safe interfaces accept bounded slices, not raw pointers. Each unsafe file and lint exception has a row in `docs/unsafe-sites.md` describing every operation and its safety preconditions.

Runtime CPU detection must establish AVX2 support before a target-feature call. Detection is cached, and unsupported CPUs use safe scalar kernels. The `scalar` feature forces the scalar implementation and excludes the SIMD module. No process-wide target-CPU flag is required. HEVC remains disabled without `native-hevc`.

Each vector kernel preserves the scalar twin's full admitted domain, including arithmetic widths, signed shifts, rounding, clipping and error behaviour. Tests cover both depths, all widths and phases, independent strides, picture edges, extreme samples and malformed inputs. Each new kernel has a differential fuzz target through its safe interface. Loads and stores must stay within the borrowed active region, including the final vector and scalar tail. Padding over-reads are forbidden.

A vector path remains only when a reference comparison shows a useful benefit against the safe implementation. A path without that benefit is removed. At the maintainer's direction these are reference numbers, not judged thresholds or registered speed claims. Correctness gates remain unchanged.

## Reference sampling before SIMD

The previous two-axis implementation recomputes each horizontal dot product for every vertical output tap. It also clamps the same reference coordinates for every coefficient. Safe precomputation first resolves the clamped source columns and borrows one active reference row at a time. A bounded row cache reuses horizontally filtered rows across vertical outputs. The first-stage shift still precedes the vertical dot product. Complete filter-support sample validation precedes output writes, including samples whose coefficient is zero.

Horizontal SIMD computes eight independent output positions from bounded `u16` source rows with signed `i32` products and sums. Vertical SIMD combines eight independent signed internal predictors per lane. Scalar tails handle all remaining widths. Both bit depths fit `i32`: the maximum absolute filter coefficient sum is 112, and the conservative two-axis bound `112*112*1023/256` is below `i32::MAX`. No intermediate is narrowed to `i16`.

Scratch storage is fixed, allocation-free and included in `SCRATCH_BYTES`, which the decoder already charges before reconstruction. The public interpolation signature and rejection contract do not change.

## Verification and reference comparison

C3 requires scalar-versus-automatic property tests and differential fuzzing for at least ten minutes per family on each target architecture. Earlier C1 and C2 gates run with scalar-forced and automatic dispatch at the final head. Exact output hashes, counts, geometry and depth remain required; a speed result cannot excuse a mismatch.

Reference comparisons use the existing development identities, pinned FFmpeg 9.0.2, identical compressed prefixes and a single Actions job for scalar-baseline, safe-precomputed and automatic builds. Instruction counts and rotated repeated wall and CPU times distinguish safe reuse from the incremental vector benefit. Pixel verification precedes timing. Host and raw per-call values accompany any reported reference numbers. NEON, inverse transforms, threading and backend wiring are outside this family.

## Inverse transform before SIMD

The second family is the inverse transform of clauses 8.6.2 to 8.6.4, and it starts as a safe rewrite with no vector code. The previous implementation multiplied every coefficient in `i64`, looked up and bounds-checked each basis weight per product, and zeroed 16 KiB of scratch per call, including for 4x4 blocks.

Scaled coefficients and the clipped intermediate both fit the signed 16-bit range, and the largest basis magnitude is 90. A 32-term sum is therefore below `32*90*32768`, which fits `i32`. Only the dequantisation product stays `i64`. Each block size gets its own const-sized scratch and a basis matrix built at compile time, so the loops have fixed bounds and the compiler can vectorise them without `unsafe`. The first stage skips coefficient rows after the last non-zero scaled row and columns after the last non-zero scaled column. Their products are zero, so the result is unchanged. The second stage likewise reads only the intermediate columns that can be non-zero. Clipping, rounding, transform skip, bypass and rejection behaviour are unchanged, and a randomised test compares sparse and dense blocks against the literal matrix products for every size, transform and depth.

`SCRATCH_BYTES` shrinks with the scratch, which lowers the per-call reconstruction memory charge reported in decoder statistics. Decoded samples and every other statistic stay identical. A one-thread profile against FFmpeg 9 on the same inputs showed this family, with residual addition, at about 11% of native decode time and seven times FFmpeg's time for the same stage, so the AVX2 path below was added.

## Vector inverse transform and residual addition

The AVX2 path covers the 4x4 DST and the 4, 8, 16 and 32-point DCTs; transform skip and bypass stay scalar. Dequantization runs eight coefficients at a time in `i32`: the product of level, factor and level scale is at most 32768*255*72 in magnitude, the clip to signed 16 bits commutes with the left shift when the QP shift is at least the scale shift, and otherwise the rounding offset is added before an arithmetic right shift. Saturating packing performs the clip. Rows whose levels are all zero are skipped, and the last non-zero row and column bound both stages, as in the scalar code.

Both stages multiply 16-bit pairs and accumulate in `i32`, which holds the 32-term sum because scaled coefficients and the clipped intermediate are signed 16-bit and the largest basis magnitude is 90. The first stage computes eight columns at once and splits even and odd frequencies, using the mirror symmetry the scalar path already asserts, so each output pair costs half the products. The second stage broadcasts one pair of intermediate values per row and multiplies it by an interleaved basis table, producing eight residuals per vector. Results are identical to the scalar path for every input, because both evaluate the same integer sums with the same rounding and clipping.

Residual addition clamps residuals to plus or minus 65536, adds the prediction in `i32`, clips to the sample range and packs to `u16`, which equals the scalar saturating addition for the whole `i32` domain. An in-place form adds the residual to the samples already in the picture, so inter blocks no longer copy their prediction out and back. A transform unit without coded coefficients now writes the intra prediction directly, and an inter one leaves its prediction untouched, instead of adding a zero residual.
