# HEVC inter interpolation kernels

This is the first milestone-5 family for the opt-in HEVC decoder. It changes reference sampling and separable interpolation only. Parsing, reconstruction decisions, output ordering, backend selection, default features and licences stay unchanged. Algorithms come only from ITU-T H.265 V11 (01/2026), clause 8.5.3.3.3 and Tables 8-8/8-9. Vendor ISA documentation defines intrinsic semantics.

## Scoped SIMD policy

Only the private `simd` module of `coreav-kernels-hevc` may contain unsafe SIMD arithmetic. The crate copies the workspace lint table with `unsafe_code = "deny"`; every other production module forbids unsafe code. No parser, decoder, backend or consumer gains an exception. Safe interfaces accept bounded slices, not raw pointers. Each unsafe file and lint exception has a row in `docs/unsafe-sites.md` describing every operation and its safety preconditions.

Runtime CPU detection must establish AVX2 support before a target-feature call. Detection is cached, and unsupported CPUs use safe scalar kernels. The `scalar` feature forces the scalar implementation and excludes the SIMD module. No process-wide target-CPU flag is required. HEVC remains disabled without `native-hevc`.

Each vector kernel preserves the scalar twin's full admitted domain, including arithmetic widths, signed shifts, rounding, clipping and error behaviour. Tests cover both depths, all widths and phases, independent strides, picture edges, extreme samples and malformed inputs. Each new kernel has a differential fuzz target through its safe interface. Loads and stores must stay within the borrowed active region, including the final vector and scalar tail. Padding over-reads are forbidden.

A vector path remains only when a reference comparison shows a useful benefit against the safe implementation. A path without that benefit is removed. At the maintainer's direction these are reference numbers, not judged thresholds or registered speed claims. Correctness gates remain unchanged.

## Reference sampling before SIMD

The previous two-axis implementation recomputes each horizontal dot product for every vertical output tap. It also clamps the same reference coordinates for every coefficient. Safe precomputation first resolves the clamped source columns and borrows one active reference row at a time. A bounded row cache reuses horizontally filtered rows across vertical outputs. The first-stage shift still precedes the vertical dot product. Complete filter-support sample validation precedes output writes, including samples whose coefficient is zero.

The scalar path keeps that structure and `i32` arithmetic throughout. The AVX2 path is described in the last section.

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

Both stages multiply 16-bit pairs and accumulate in `i32`, which holds the 32-term sum because scaled coefficients and the clipped intermediate are signed 16-bit and the largest basis magnitude is 90. The first stage computes eight columns at once and splits even and odd frequencies, using the mirror symmetry the scalar path already asserts, so each output pair costs half the products. The second stage broadcasts one pair of intermediate values per row and multiplies it by an interleaved basis table, producing eight residuals per vector.

`reconstruct_residual` adds each row of residuals to the picture as the second stage produces it, so there is no residual block to store and read back. The residuals of a row are packed to signed 16 bits with saturation, added to the samples with signed saturation and clipped to the sample range. Samples have at most ten bits. A residual that saturates is therefore beyond the sample range in either direction, and the clipped sum equals the clipped `i32` sum. A block whose only non-zero scaled coefficient is the DC one has the same residual at every position, so both stages reduce to two scalar roundings. Every sample is checked against the bit depth before the first write.

A disabled scaling list is passed as `None`. Its factors are a constant table of 16s, so they are not scanned for zeros in each block. The scalar path uses the same order of checks and also adds one residual row at a time, which keeps its fixed arrays within the existing `SCRATCH_BYTES`. `inverse_residual` and `add_residual` remain as separate scalar steps, and tests and fuzzing compare both paths with them. A transform unit without coded coefficients writes the intra prediction directly, and an inter one leaves its prediction untouched.

## 16-bit interpolation and vector combination

The AVX2 interpolation filters a whole block in one call. The caller hands it the `height + taps - 1` source rows of exactly `width + taps - 1` samples each: slices of the reference where the support lies inside the picture width, and otherwise copies whose columns are clamped as in the scalar path. Those copies are built for 32 output rows at a time, after the whole support has been validated, so the fixed arrays of a vector call stay within `SCRATCH_BYTES`; a compile-time assertion checks that bound. Rows above and below the picture repeat the clamped edge row. Unless the reference is marked as checked for the bit depth, the kernel first checks every one of those samples with vector maxima before it writes anything; they are exactly the clamped filter support, so the rejections match the scalar path's. A reference whose available rows end inside the support goes to the scalar path, so its error is also the scalar path's. The kernel then handles the four cases separately: a full-sample copy shifts each sample left by 14 minus the bit depth, a single horizontal or vertical filter shifts its sum right by the bit depth minus 8, and the two-dimensional case filters each source row once, keeps the last eight filtered rows and applies the vertical filter to them before shifting by 6.

Samples have at most ten bits and the coefficients fit signed 16 bits, so each pair of taps is one 16-bit multiply-add into `i32`. The first-stage value of the two-dimensional case lies between -24 * 1023 >> 2 and 88 * 1023 >> 2, which fits `i16`, so the filtered rows hold 16-bit values and the vertical stage also uses paired multiply-adds. Every result equals the scalar twin's, because both evaluate the same integer sums with the same shifts. The row-at-a-time AVX2 helpers this replaces are removed; scalar-forced builds and CPUs without AVX2 keep the safe row path.

The kernel filters a block in columns of 16, 8, 4 and 1 samples, each from the first row to the last. The width is therefore examined once per block, and the eight rows that the vertical filter needs are eight vectors in local variables. The first version filtered row by row: it called one function per row and examined the width in each call, and its time on Intel Xeon 6 more than doubled on one input when unrelated changes moved that code. In columns the filter took less time on every input measured there.

Uni-prediction without explicit weights skips the internal predictor: `predict_inter_uni` applies the rounding and clipping of equation 8-262 to each vector of filter results and stores samples straight into the picture. Its result and its rejections equal interpolation followed by `predict_uni`, which remains the path without AVX2, so the predictor range check that the separate combination step makes is implied by the validated reference samples. Bi-prediction and weighted prediction keep the two-step path.

## Reference samples checked once

Prediction reads each reference sample several times, because the filter supports of neighbouring blocks overlap, so the decoder checks samples when they become readable by other pictures instead of on every read. `ReferencePlane` owns the samples of one component of a retained picture together with the length of the part that is known to fit the bit depth. Only its `check` extends that part, and a write shortens it to the start of the write. A finished picture is checked as a whole when it is retained; with row publication, each band is checked after its filtered rows are copied and before other pictures may read them. `ReferencePlane::reference` marks a plane as checked only when every row it exposes lies in the checked part, and other references are still checked on each read. A wrong mark would give wrong samples but no access outside the plane, because the kernels bound every access by the plane's extent and not by sample values.

The per-read check also had a side effect: it loaded a block's rows into the cache in one tight loop. Without it, the filter meets those cache misses one row at a time, and some streams became slower although they executed fewer instructions. For a checked reference the kernel therefore issues one prefetch per 64 bytes of each source row, plus one for the last sample, before it filters the block.

Combination validates every predictor against the internal range first, as before, and then weights, rounds, offsets and clips eight samples per vector with the same `i32` formula as the scalar code, which now goes through one shared per-sample function. The uni-prediction form adds the rounding term before the shift and the offset after it; the bi-prediction form adds both offsets and the rounding term before the shift. Clipping to the sample range happens before packing to `u16`.

