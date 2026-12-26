# HEVC inter interpolation kernels

This is the first milestone-5 family for the opt-in HEVC decoder. It changes reference sampling and separable interpolation only. Parsing, reconstruction decisions, output ordering, backend selection, default features and licences stay unchanged. Algorithms come only from ITU-T H.265 V11 (01/2026), clause 8.5.3.3.3 and Tables 8-8/8-9. Vendor ISA documentation defines intrinsic semantics.

## Scoped SIMD policy

Only the private `simd` module of `coreav-kernels-hevc` may contain unsafe SIMD arithmetic. The crate copies the workspace lint table with `unsafe_code = "deny"`; every other production module forbids unsafe code. No parser, decoder, backend or consumer gains an exception. Safe interfaces accept bounded slices, not raw pointers. Each unsafe file and lint exception has a row in `docs/unsafe-sites.md` describing every operation and its safety preconditions.

Runtime CPU detection must establish AVX2 support before a target-feature call. Detection is cached, and unsupported CPUs use safe scalar kernels. The `scalar` feature forces the scalar implementation and excludes the SIMD module. No process-wide target-CPU flag is required. HEVC remains disabled without `native-hevc`.

Picture samples enter the decoder as PCM values of at most the bit depth or as the output of a kernel, and every kernel keeps samples that fit the depth within it, so they always fit. The checks that they do run only with debug assertions: in tests, fuzzing and the conformance decoders. A sample that did not fit could only give wrong pixels or make a later step return an error, because no address or length depends on a sample. Normal builds check once, in `coreav-backend-hevc`, when a frame is copied out: a sample above the depth fails the decode.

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

The AVX2 interpolation filters a whole block in one call. The caller hands it the `height + taps - 1` source rows of `width + taps - 1` samples each as one slice and a stride, so setting up a block costs the same whatever its height: the slice is the reference itself where the support lies inside the picture, and otherwise holds copies of the rows, clamped in both directions as in the scalar path. Those copies are built for 32 output rows at a time, after the whole support has been validated, so the fixed arrays of a vector call stay within `SCRATCH_BYTES`; a compile-time assertion checks that bound. Unless the reference is marked as checked for the bit depth, the kernel first checks every one of those samples with vector maxima before it writes anything; they are exactly the clamped filter support, so the rejections match the scalar path's. A reference whose available rows end inside the support goes to the scalar path, so its error is also the scalar path's. The kernel then handles the four cases separately: a full-sample copy shifts each sample left by 14 minus the bit depth, a single horizontal or vertical filter shifts its sum right by the bit depth minus 8, and the two-dimensional case filters each source row once and applies the vertical filter to the filtered rows before shifting by 6.

Samples have at most ten bits and the coefficients fit signed 16 bits, so each pair of taps is one 16-bit multiply-add into `i32`. The first-stage value of the two-dimensional case lies between -24 * 1023 >> 2 and 88 * 1023 >> 2, which fits `i16`, so the filtered rows hold 16-bit values and the vertical stage also uses paired multiply-adds. For samples of 8 bits a filter over samples needs no `i32` at all: its sum lies between -24 * 255 and 88 * 255, so 16-bit products and additions give the exact value even where a partial sum wraps, and that sum is the predictor, because the first shift is 0. Every result equals the scalar twin's, because both evaluate the same integer sums with the same shifts. The row-at-a-time AVX2 helpers this replaces are removed; scalar-forced builds and CPUs without AVX2 keep the safe row path.

The vertical stage of the two-dimensional case pairs each filtered row with the next one. An output row needs every second pair, so each pair serves up to four output rows. The kernel builds each pair once and keeps the pairs of up to 32 output rows in a local array, which `SCRATCH_BYTES` covers. Rounding to samples adds one offset and shifts once by the sum of the last filter shift and 14 minus the bit depth, because dropping low bits in two steps gives the same value as dropping them in one.

The kernel filters a block in columns of 16, 8, 4, 2 and 1 samples, each from the first row to the last. The width is therefore examined once per block. The first version filtered row by row: it called one function per row and examined the width in each call, and its time on Intel Xeon 6 more than doubled on one input when unrelated changes moved that code. In columns the filter took less time on every input measured there. A full-sample copy is the exception and goes row by row: in columns it was slower on Intel Xeon processors for pictures whose rows are longer than a memory page.

Uni-prediction without explicit weights skips the internal predictor: `predict_inter_uni` applies the rounding and clipping of equation 8-262 to each vector of filter results and stores samples straight into the picture. Its result and its rejections equal interpolation followed by `predict_uni`, which remains the path without AVX2, so the predictor range check that the separate combination step makes is implied by the validated reference samples. Weighted prediction keeps the two-step path.

Bi-prediction without explicit weights takes two calls. `predict_inter_first` stores the first predictor less 8192 as `i16`: predictors lie between -16880 and 33247, so the shifted values lie between -25072 and 25055. `predict_inter_second` filters the second block and, for each vector of results, loads the matching first values, averages, rounds and clips them and stores samples straight into the picture. The sum of two shifted values can exceed `i16`, but the exact average is then outside the sample range on the same side as the saturated one, so clipping gives the same sample. The two calls are separate because each borrows its reference only while it runs: with row publication a borrow is a read lock, and holding two at once could block the thread that has to complete the other picture's rows. Without AVX2 the calls interpolate two `i32` predictors and use `predict_bi`.

## Reference samples checked once

Prediction reads each reference sample several times, because the filter supports of neighbouring blocks overlap, so the decoder checks samples when they become readable by other pictures instead of on every read. `ReferencePlane` owns the samples of one component of a retained picture together with the length of the part that is known to fit the bit depth. Only its `check` extends that part, and a write shortens it to the start of the write. A finished picture is checked as a whole when it is retained; with row publication, each band is checked after its filtered rows are copied and before other pictures may read them. `ReferencePlane::reference` marks a plane as checked only when every row it exposes lies in the checked part, and other references are still checked on each read. A wrong mark would give wrong samples but no access outside the plane, because the kernels bound every access by the plane's extent and not by sample values.

The per-read check also had a side effect: it loaded a block's rows into the cache in one tight loop. Without it, the filter meets those cache misses one row at a time, and some streams became slower although they executed fewer instructions. For a checked reference the kernel therefore issues one prefetch per 64 bytes of each source row, plus one for the last sample, before it filters the block. It goes through the rows in order.

The output of a block is usually not in the cache either, because it belongs to a picture that was last written several pictures ago. A processor can only hold a limited number of stores that wait for their cache line, and then it stops until one arrives. The kernel therefore also prefetches the lines of the sample output before it filters. It is an ordinary read prefetch: the hint for writing compiles to the same instruction, because the build does not enable the CPU feature for it. On the Intel Xeon hosts measured this removed most of that waiting; on the AMD EPYC hosts it changed little.

Combination validates every predictor against the internal range first, as before, and then weights, rounds, offsets and clips eight samples per vector with the same `i32` formula as the scalar code, which now goes through one shared per-sample function. The uni-prediction form adds the rounding term before the shift and the offset after it; the bi-prediction form adds both offsets and the rounding term before the shift. Clipping to the sample range happens before packing to the sample type.

## Tried and not merged

- **Filtering 8-bit samples as bytes** (`rejected/hevc-byte-interpolation`). The kernel multiplied and added pairs of bytes instead of widening every sample to 16 bits first. On the 24 benchmark inputs with one thread, paired runs with three code layouts took 0.993, 0.989 and 0.988 of the time of the code before it, but two runs of the full comparison took 0.999 and 0.996 (0.999 and 0.996 with default threads). That did not justify about 160 more lines in the unsafe module.
- **Copying whole-sample blocks row by row without the column kernels.** It gained nothing on top of the byte filters (0.989 with it and 0.988 without it, in two pooled runs).
- **Fewer prefetches.** On top of the byte filters, leaving out the output prefetch took 1.009 of the time and leaving out both took 1.009, and input d04 became 8 to 11% slower. Prefetching the chroma references before the luma filter took about 3.5% longer.
- **Inlining the small functions of the block walk** (`rejected/hevc-inline-control`). Nineteen functions were always inlined, the same ones that a profile-guided build inlines. With one thread, three code layouts took 1.002, 1.002 and 0.998 of the time of the code before it (1.0005 pooled, 95% interval 0.997 to 1.004), and the full comparison took 0.996 (0.991 to 1.002). With default threads it took 0.991 (0.986 to 0.997). Input d12 became 2.3% slower with one thread.
- **Publishing rows sooner.** A row of tree blocks is published once the row below it is reconstructed. All but about its last eight lines could be published before that. Row timings recorded on the benchmark inputs were replayed with that change: the four slowest inputs took 1.002 of the time, and 1.001 with no waiting for reference rows at all. The number of pictures in progress sets the limit, not the waiting.
- **Two more pictures than CPUs.** On the four slowest inputs with four CPUs, six pictures took 0.935 of the time and five took 0.936, with 30% and 22% more peak memory.
- **Waiting only for the oldest picture when the window is full, with no more pictures than CPUs.** It took 0.998 of the time on the four slowest inputs and 0.991 on all 23. It also leaves more outputs owed to the caller, so that a later, larger picture size can be refused at a memory limit that works when all are waited for. Only [the spare picture](hevc-frame-threading.md#a-spare-picture) uses it, because its admission checks the limit for that.
- **Decoding rows straight into the picture's storage.** Pictures decoded in rows are built in a small work buffer, and finished rows are copied out. Each copy was timed per row with four CPUs, and the decode was replayed without it. Without the row copy, the motion copy and moving the work buffer, the four slowest inputs would take at least 0.976 of the time and all 23 at least 0.986. The cache misses on the storage are not counted as saved, because decoding in place still has them. Decoding with one thread makes none of these copies. Other pictures read finished rows while later rows are written, so safe code would need storage split into separately owned bands.
- **Writing the sample adaptive offset output straight into storage.** This removes the copy of the deblocked rows that the offset reads. The same replay gives at least 0.989 on the four slowest inputs and 0.993 on all 23, too little to build alone.

## Comparison with FFmpeg 9

Commit `a6b8aa1b3` was timed against FFmpeg 9 on the 23 benchmark inputs without picture hashes, with up to 32 pictures each. Each input ran five times on one shared x86-64 runner with four virtual processors. Figures are multiples of FFmpeg's time, so below 1 is faster. "Before" is the same decoder without [the spare picture](hevc-frame-threading.md#a-spare-picture), timed in the same jobs.

| All 23 inputs | Before | With the spare picture | Inputs faster than FFmpeg |
|---|---|---|---|
| One thread | 0.965 | 0.966 (95% interval over the runs 0.962 to 0.968) | 13 |
| Default threads | 0.840 | 0.830 (0.824 to 0.834) | 18 |

Over the choice of inputs, the interval is 0.901 to 1.018 with one thread and 0.760 to 0.900 with default threads. The lead with one thread therefore holds for these inputs, not for HEVC in general. Not measured: more than four processors, and aarch64.

These inputs are slower than FFmpeg with default threads, or were before the spare picture:

| Input | Default threads, before | Default threads | One thread | Processor time, default threads |
|---|---|---|---|---|
| d18 | 1.161 | 1.085 | 1.044 | 1.35 |
| d04 | 1.158 | 1.079 | 1.111 | 1.35 |
| d25 | 1.134 | 1.068 | 1.012 | 1.33 |
| d09 | 1.053 | 1.054 | 1.055 | 1.38 |
| d23 | 1.030 | 1.030 | 1.147 | 1.49 |
| d02 | 1.061 | 0.988 | 1.095 | 1.26 |

**What the spare picture costs.** On d02, d04, d18 and d25 it takes 0.93 to 0.94 of the time and 7 to 11% more processor time: 1.32 times FFmpeg's on average, up from 1.21. The decoder keeps 3.3 to 3.5 processors busy on them, and FFmpeg 2.6 to 2.8. The extra processor time is 13 to 17% on c00 and c01, and 2% on d05 and d09, which gain little or nothing. Its cause was not measured.

## Where the remaining time goes

The inputs d02, d04, d18 and d25 have a low bitrate but many small blocks, and they are decoded in rows rather than tiles. Fast entropy decoding saves little on them, so the cost of each block decides. The table was measured on these four inputs, 32 frames each, before the 16-byte escape search, which saves about 1%, and before the spare picture.

| Cause | Share of our processor time | Share of FFmpeg's | Most that removing it could save |
|---|---|---|---|
| Walking the coding tree and deriving motion | 29 to 35% with one thread | 12 to 13% | Not known |
| Copying finished rows for other threads | 10 to 13% with default threads, with every other copy and buffer clearing | about 0.1% | about 2.5% of the wall time with default threads |
| Locking a reference before each read | part of the 10 to 13% | not measured | about 2% of the wall time with default threads |

- **Block walk.** The extra time with one thread is spread over many small functions. Inlining them by hand gained almost nothing (see above).
- **Profile-guided builds** give the largest gain measured, but no build with native HEVC uses a profile. Each input was timed with a profile trained on the other half of the inputs, before the spare picture and on one runner per input:

  | Threads | d02, d04, d18, d25 | All 23 |
  |---|---|---|
  | One | 0.900 | 0.940 |
  | Default | 0.915 | 0.944 |

  With one thread, the 10-bit inputs c02, d20 and d23 became 2.1%, 2.6% and 3.5% slower, c02 although its profile included three other 10-bit inputs. In an earlier test with a profile from a single input, one input became 6 to 7% slower. Which part of the compiler's work gives the gain has not been measured.
- **Row copies and lock.** The figures come from builds that did the work twice, so they are estimates of what it costs once. Code layout alone moved the build with the second lock by up to 2% on some inputs. Neither change was built. A later replay with the spare picture gives the bounds listed above: at least 0.976 of the time on the four inputs without the copies into storage, 0.989 without the copy for the sample adaptive offset, and 0.965 without either (0.979 on all 23). This cost comes from the design: other threads read the finished rows of a picture while its later rows are written. Pictures decoded in tiles do not use this path.
- **d23 is an open question.** It is a 10-bit input with tiles, and the slowest against FFmpeg with one thread (1.147). It never waits for rows of a reference and makes no row copies, so neither the spare picture nor cheaper row sharing changes it, and the profile-guided build made it slower. With four threads, only one thread runs for 28% of the time. The cause of the gap with one thread is not known. Finding it needs a function profile of this input against another 10-bit input with tiles, such as d20 (1.073).
