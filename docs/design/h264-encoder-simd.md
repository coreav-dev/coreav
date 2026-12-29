# Bit-identical H.264 encoder SIMD

## Scope and profile

The maintainer chose SIMD after the search-efficiency recovery in coreav-dev/coreav#452. This change accelerates arithmetic, not search policy. It implements the narrow [encoder kernel policy](encoder-policy.md#0044-simd-kernels-for-the-opt-in-h264-encoder). Source isolation and the two reviewed technique notes used by the search design remain unchanged; no new implementation source is an input.

The scalar encoder at `22505edba2a909ef658071160b1c65748a8ed3de` is unchanged in the starting tree `09626af9abc319de81f7fab72dc5c529c6711a91`. Release builds retain debug information. On the existing two-core AMD EPYC reference host, `perf record -F 999 -e cycles:u --call-graph dwarf,16384` samples the unchanged 60-picture QP28 driver on inputs A and C. There are no lost samples. Decoder verification and IO are included, so these percentages describe the driver, not isolated encoding.

| Exclusive sampled family | A | C |
|---|---:|---:|
| Inter motion scoring | 8.26% | 13.54% |
| Scalar luma interpolation, including its separate closure | 9.24% | 17.74% |
| Scalar chroma interpolation | 2.35% | 1.61% |
| Quantization | 4.64% | 2.86% |
| Inverse scaling and range validation | 3.46% | 2.93% |
| Scalar inverse 4x4 transform and add | 1.09% | 1.21% |
| SATD | 0.85% | 1.59% |

The first family is prediction: reuse the existing independently tested AVX2 luma and chroma interpolation rather than write another normative filter. Next comes exact row SAD in motion scoring. Existing intra prediction, inverse-transform/add and deblocking kernels are eligible for checked reuse where separate reference measurements show a benefit. Division-heavy quantization and inverse scaling keep their current scalar arithmetic; SATD and forward transforms are not leading hotspots in this profile and are deferred rather than adding unmeasured unsafe paths.

## Dispatch and kernel shape

One immutable, process-local kernel selection is initialized with `OnceLock`. The normal opt-in encoder uses detected AVX2 support and the existing pixel dispatcher with AVX-512 disabled. The `scalar` Cargo feature overrides both selections, without reading an environment variable or changing sequence settings. Unsupported architectures retain scalar SAD; existing NEON pixel kernels can be reused where available. No new NEON arithmetic is needed for this round.

New kernel families target x86-64 first. The exception permits AVX2 on x86-64 and NEON on AArch64 only; another instruction set needs a new policy record. NEON implementations use the same private, bounded safe interface and safe scalar fallback. Their capability value comes from the compile-time target feature on AArch64 targets whose baseline includes NEON; otherwise runtime detection is required. The `scalar` feature must force the scalar twin for new and reused kernels. Each new NEON kernel requires scalar-equivalence tests over its complete admitted domain, differential fuzzing through its safe interface, byte-identical encoded NALs and reconstructions in automatic and scalar-forced builds, independent decoder conformance, and an unsafe-site inventory row in the same change. Profiles and reference comparisons on the target architecture must establish a useful benefit; x86 measurements do not establish a NEON benefit. The memory-extent, numerical and source-isolation rules remain unchanged.

The first NEON implementation must add encoder verification on an arm64 CI runner as required by policy point 6. Existing arm64 CI does not build the encoder, so this condition is enforced by review only today. No NEON encoder kernel may merge before the first implementation adds that passing coverage.

The new SAD interface takes two equal-length rows of at most sixteen samples. Safe checks establish those lengths; unsupported row shapes fall back to the scalar zip reduction. The vector function computes unsigned byte differences and sums in wide lanes. Four-, eight-, and sixteen-byte loads read exactly their admitted extents. Row boundaries and the existing strict partial-SAD cutoff remain in the caller, so candidate order, early rejection, ties, and the probe count cannot change.

Prediction continues to use checked `Block` and `BlockMut` views, including the existing edge-replicated scratch window. Inverse arithmetic, intra prediction and deblocking retain the scalar implementations. The existing single-block inverse 4x4 dispatcher itself uses scalar arithmetic. A separate trial enabling existing intra and deblocking dispatch produced no clear benefit and was removed. The scalar policy remains authoritative; dispatch cannot turn a rejected candidate into an accepted one.

Alternatives were a new public kernel crate or threading a function table through every search structure. Both introduce ownership and API surface without a current consumer. A small private capability and the existing checked pixel trait keep geometry and arithmetic in their existing owners.

## Batched Hadamard sums

Forward transformation, quantization and inverse arithmetic are covered separately by the [transform SIMD design](h264-encoder-transform-simd.md).

The next arithmetic change keeps the existing row SAD and its per-row early rejection unchanged. SATD gains a checked square-block interface for widths 4, 8 and 16. These are sums of independent 4x4 Hadamard costs, not an 8x8 transform. Mode decision submits the whole square so dispatch and extent validation happen once, including its single-block decisions. The scalar transform remains the reference and fallback.

The AVX2 implementation widens exact-width byte loads to sixteen signed 16-bit lanes, computes four horizontal transforms independently per row and then transforms four rows vertically. Narrow blocks zero the unused lanes. Residuals are in [-255, 255], horizontal coefficients in [-1020, 1020] and final coefficients in [-4080, 4080], so every butterfly and absolute value fits signed 16-bit arithmetic. Wide accumulation preserves the scalar sum and its division by two for every 4x4 block. Each block's sum is even, so dividing the accumulated sum once is exact. Runtime detection, the forced-scalar feature and the existing private unsafe boundary are unchanged.

Verification compares all admitted square sizes against the unchanged scalar transform, including extreme patterns, unaligned and final-byte extents, malformed extents and randomized strides. A differential fuzz target exercises the same safe boundary. Complete-stream identity and encode-only alternating reference runs compare explicit baseline and candidate commits in separate build directories on one x86 Actions host, including scalar-forced controls. No search, interpolation, quantization or threading policy changes.

## Verification and reference method

- Compare every new kernel against safe scalar over all extreme byte combinations, lengths including exact final-byte boundaries, random samples and unaligned subslices. Compare error results at malformed length boundaries too.
- Add a differential fuzz project for the new private kernel. Existing H.264 kernel fuzz targets continue covering reused interpolation, inverse arithmetic and deblocking. Complete encoder identity tests compare scalar-forced and dispatched streams and reconstructions, with forced prediction fixtures and admission failures unchanged.
- Run `cargo test --locked --release -p coreav-h264-encoder --features full` and again with `--features full,scalar`, encoder all-target Clippy, formatting, `scripts/unsafe_sites_check.py`, affected fuzz checks, and the existing three-decoder encoder conformance workflow. The current-main similarity guard checks the final public head.
- Retain an unchanged scalar baseline binary. For A, B and C, run five alternating QP28/GOP32 pairs over the same sixty prepared pictures, CPU 0, with no overlapping builds or tests. Record wall and CPU time, median and range, and byte identity of the stream and reconstruction. Include scalar-forced final runs to distinguish SIMD dispatch from other changes. These are local reference figures, not matched-quality or representative speed claims.

Clip C compression-efficiency diagnosis is separate and changes no policy or code in this work.

## Implementation and reference results

The implementation is `5c189df8f71c619573ea35824e2a22fc2dc3ea43`. Only interpolation dispatch and row SAD were retained. The AVX2 SAD tier uses natural-width 128-bit unsigned-byte reductions for four-, eight-, and sixteen-sample rows; it does not widen a short row by reading padding. Existing NEON interpolation is reused where the pixel dispatcher supports it; no new NEON kernel is added or claimed locally tested.

Three alternating development pairs per input first compared interpolation alone with the baseline, then added SAD. Their observed medians were A 41.874 → 51.664 and C 35.546 → 42.236 pictures/s for interpolation, then A 43.265 → 51.331 and C 39.226 → 44.308 for SAD. These are separate noisy comparisons, not factors to multiply. The additional intra and deblocking trial was A 46.354 → 46.260 and C 44.065 → 44.511, so it was removed rather than treating the small difference as a win. [The raw record](h264-encoder-simd-reference.json) retains every development call.

The final reference uses sixty unchanged prepared pictures per input, QP28, GOP32 and enabled deblocking. Each cell below is the median of five calls, with minimum and maximum in parentheses. Before/SIMD are one alternating paired comparison. Scalar control/SIMD control are a separate alternating comparison of the final implementation, compiled with and without `scalar`; do not compare cells across those two series.

| Input | Before, pictures/s | SIMD, pictures/s | Scalar control, pictures/s | SIMD control, pictures/s |
|---|---:|---:|---:|---:|
| A | 43.131 (37.939–43.772) | 50.969 (47.905–53.636) | 42.351 (41.920–45.186) | 46.987 (42.520–49.986) |
| B | 39.889 (38.144–40.864) | 45.986 (43.674–50.371) | 38.910 (37.531–39.182) | 46.022 (45.274–49.450) |
| C | 25.676 (24.677–32.232) | 32.509 (31.617–38.801) | 31.624 (27.063–34.298) | 44.047 (37.645–45.390) |

The paired median changes against the baseline are +18.17%, +15.29%, and +26.62%. Shared-host variation is visible, particularly between C's two series, and these figures establish no representative or statistically qualified speed verdict. Native decoder verification and IO are included in every timed call. The first scalar control was built before the rejected intra/deblocking dispatch calls were removed; its times are excluded and replaced with a control built from the exact final source. The original baseline/SIMD pairs remain valid.

All sixty retained final timing calls preserve the prior main stream and reconstruction hashes. The separately repeated pinned FFmpeg 9.0.2 decode matches all sixty pictures on A, B and C. Their bitrate, PSNR and SSIM are consequently unchanged from the [efficiency reference](h264-encoder-efficiency-reference.json), not new quality estimates. Both comparison series, executable hashes, compiler identities from each executable's ELF notes, input hashes, and complete wall/CPU observations are in the raw record. The compiler is Rust 1.99.1 and the release profile retains debug information; no native target-CPU override is used.

Local verification passes 51 encoder tests in each build mode, 21 existing pixel-kernel equivalence tests, 31 Python harness tests, and 48 generated complete-stream identity cases containing 192 pictures. The private SAD differential target passes 10,000 coverage-guided AddressSanitizer inputs. Encoder Clippy in both modes, formatting, unsafe-site inventory and workflow checks pass. The existing three-decoder workflow now also runs the generated scalar/dispatched identity comparison; public CI and the final-head similarity result belong to the pull request evidence.

## Deblocking dispatch

Deblocking now filters each edge through the same pixel dispatcher as interpolation, with the AVX-512 tier disabled and the `scalar` feature forcing the reference, as policy record 0044 point 2 permits for existing checked kernels. The edge strengths, thresholds and edge order are unchanged; only the filter call moves from the reference to the dispatcher. No new unsafe site is added, and the decoder's own equivalence tests and fuzz targets keep covering the vector filter.

The reference measurement compares main at `68cbc80372fb15e9876e6c062f187b1677bb398a` with the change in one GitHub Actions x86-64 job (AMD EPYC 9V74, two physical cores and four logical CPUs), on the five existing lossy inputs at QP22 and QP28, sixty pictures, GOP32 and enabled deblocking. Callgrind counts the encode calls only. Timing alternates the builds, keeps five calls per arm and cell after one warm-up, and pins one-worker calls to one CPU.

| Input and QP | Instructions removed | 1T time saved | 4T time saved |
|---|---:|---:|---:|
| A-22 | 3.29% | 2.04% | 1.53% |
| A-28 | 3.36% | 1.97% | 1.05% |
| B-22 | 1.95% | 4.33% | -0.31% |
| B-28 | 2.36% | 1.07% | 0.36% |
| C-22 | 2.42% | 1.19% | 1.63% |
| C-28 | 2.49% | 0.97% | 1.14% |
| D-22 | 2.92% | 1.83% | 2.40% |
| D-28 | 2.82% | 1.84% | 2.25% |
| E-22 | 3.54% | 2.93% | 3.29% |
| E-28 | 3.83% | 2.41% | 3.13% |
| Mean | 2.90% | 2.06% | 1.65% |

Callgrind shows the reference `filter_edge` gone and the AVX2 luma and chroma edge kernels in its place, at about 160 to 280 instructions per edge instead of about 1,470. Every stream and reconstruction of this build is byte-identical to main in all 130 checks, and the pinned FFmpeg 9.0.2 decoder reproduces the reconstruction in all 20 decodes. These are shared-runner reference figures, not a fixed-host speed verdict.

## Reconstruction, intra dispatch and settled split bound

Three changes were measured together as one bundle, because none cleared the per-change threshold alone:

- Reconstruction adds the inverse 4x4 transform to the prediction in one AVX2 kernel. It shares the inverse kernel's admission check and range validation, receives four four-byte prediction rows by value and returns the four reconstructed rows, so the caller keeps every bounds check. Validated residuals stay within ±512, so the 16-bit sums cannot overflow, and unsigned packing gives the scalar clamp to 0–255. Output is byte-identical.
- Intra 16x16 and chroma prediction go through the pixel dispatcher, like deblocking. Output is byte-identical.
- A settled macroblock, where coding the whole block at the skip motion vector costs no less than P_Skip, skips the partition search unless the whole-block SATD exceeds four times the ordinary bound, instead of twice. This changes mode decisions, so it is judged by BD-rate as well as speed.

The reference measurement compares main at `d8aa89a04f56c928f2d9798afe600fb235cf8352` with the bundle in one GitHub Actions x86-64 job (Intel Xeon Platinum 8573C), Rust 1.99.1, on the five existing lossy inputs, sixty pictures and GOP32. BD-rate uses QP22, 28, 34 and 40; Callgrind and timing use QP22 and QP28. Callgrind counts the encode calls only, with `taskset` outside Valgrind. Timing runs main and then the bundle in every pair, keeps five calls per arm and cell after one warm-up, and pins one-worker calls to one CPU. The order never changes, so the times can carry an order effect; the instruction counts are the deciding measure.

| Input | BD-rate Y | BD-rate U | BD-rate V | Instructions removed QP22 / QP28 | 1T time saved QP22 / QP28 | 4T time saved QP22 / QP28 |
|---|---:|---:|---:|---:|---:|---:|
| A | +0.00% | +0.00% | +0.00% | 1.93% / 1.92% | 0.39% / 2.04% | 1.26% / 2.35% |
| B | +0.00% | +0.00% | +0.00% | 2.65% / 1.94% | 2.22% / 1.70% | 3.77% / 2.31% |
| C | -0.10% | -0.10% | -0.14% | 5.63% / 3.82% | 5.56% / 3.26% | 5.07% / 3.64% |
| D | -0.06% | +0.15% | -0.13% | 4.35% / 5.67% | 3.55% / 5.57% | 3.59% / 4.46% |
| E | +0.13% | +0.23% | +0.37% | 2.64% / 2.39% | 2.49% / 2.88% | 2.46% / 2.83% |

The means over the ten cells are 3.29% fewer instructions, and 2.97% less one-worker and 3.17% less four-worker time in the fixed order. The mean BD-rate change is -0.007% for Y, +0.054% for U and +0.020% for V, and the largest single input-plane change is +0.37%. Every one-worker and four-worker stream and reconstruction of the bundle are identical to each other in all 300 checks, and the pinned FFmpeg 9.0.2 decoder reproduces the reconstruction in all 40 decodes. These are shared-runner reference figures, not a fixed-host speed verdict.

## Quarter-size lookahead picture

The lookahead shrinks each picture's luma to a quarter of its width and height before it searches. That took 2.3% of instructions at one thread and QP 28 on average over the reference inputs, from 0.5% on E to 4.4% on B, because the compiler left the scalar loop unvectorized in the release build. A rewrite in safe Rust that sums packed words vectorized on one compiler and target but not in the release build, where it saved no time.

`quarter_row` turns four rows of samples into one row of means in one call. For eight blocks at a time it loads 32 bytes of each row, adds neighbouring samples and then neighbouring pairs, rounds, and shifts each mean into the top byte of its word, which holds the last four means of that column. The scalar twin does the words that are left over and every word without AVX2. The means, and so every decision and stream, are the same.

One job on each of three x86-64 hosts, 60 pictures at an IDR interval of 250, QP 22 and 28, arms in shuffled order, 24 calls per arm and cell at one thread and 16 at default threads. Encoding time against main, geometric mean over the ten cells:

| Host | One thread | Default threads |
|---|---:|---:|
| EPYC 7763 | 0.992 | 0.987 |
| EPYC 9V74 | 0.987 | 0.986 |
| Xeon 8573C | 0.989 | 0.987 |

Instructions at one thread and QP 28, over the first 30 pictures, are 0.970 of main's on A, 0.959 on B, 0.977 on C, 0.990 on D and 0.996 on E. The kernel saves a fixed amount per picture, so inputs that encode quickly gain most.

Counting a macroblock's non-zero levels in one pass, measured in the same jobs, changed the time to between 0.994 and 1.002 and was left out.

## Search ring kernel

After the four-candidate SAD kernels, most of a motion search was the scalar work around them: looking up where each vector's two planes start, the rate of its difference, the weighted cost, and ranking the result. `Avx2::probes` takes what one block's search reads and checks it once. Its two kernels, one for a group of four vectors and one for a whole pattern around a point, then do all of that together with the SAD.

- **Offsets.** Columns and rows are clamped in 32-bit lanes, then multiplied by the stride. The largest offset is checked to fit when the block is admitted, and all eight block offsets are compared with the last admitted one before any sample is read.
- **Rates.** The ten tabulated rates of a component are looked up with two permutations. A longer difference adds two bypass bins for each doubling of its suffix, which is the exponent of the suffix as a float.
- **Costs.** The scalar path divides a 64-bit product by 11585. The kernel multiplies by 1/11585 as a double and rounds down, which gives the same integer for every product below 2^51. Admitted weights and rates stay below 2^50.
- **Keys.** Score, rate and vector are packed as in the scalar path, so ties break in the same way. A vector outside the range of the level gets key 0 there too.

The scalar path stays the reference and the fallback. It runs without AVX2, with the `scalar` feature, for sizes the kernels don't admit, and when a block leaves the planes or a value its field, so errors don't change either.

Four jobs at an IDR interval of 250 and four at 32, 60 pictures, QP 22 and 28, arms in shuffled order, 30 calls per arm and cell at one thread and 24 at default threads. Encoding time against main, arithmetic mean over the ten cells, with a second build of main as the control:

| Interval | Host | One thread | Control | Default threads | Control |
|---|---|---:|---:|---:|---:|
| 250 | EPYC 9V45 | 0.966 | 1.024 | 0.969 | 1.021 |
| 250 | EPYC 9V45 | 0.953 | 0.989 | 0.956 | 0.997 |
| 250 | EPYC 9V74 | 0.963 | 1.000 | 0.953 | 1.000 |
| 250 | Xeon 6973P-C | 0.968 | 1.000 | 0.962 | 0.998 |
| 32 | EPYC 7763 | 0.962 | 1.006 | 0.952 | 1.002 |
| 32 | EPYC 9V45 | 0.966 | 1.002 | 0.964 | 1.001 |
| 32 | EPYC 9V45 | 0.969 | 1.002 | 0.974 | 1.003 |
| 32 | Xeon 6973P-C | 0.970 | 1.000 | 0.962 | 0.997 |

Instructions at one thread, over the first 30 pictures at an interval of 250, are 0.932 of main's on average: 0.97 on A, 1.00 on B, 0.91 to 0.93 on C, 0.89 on D and 0.88 to 0.89 on E. The time follows them: E and D gain most, and B, where few blocks are searched, stays level. All 120 streams of the change equal main's.

## Packed levels for the rate estimate

The rate estimate of a macroblock read its levels several times: once for the coded block pattern and the number of levels that are not 0, again for the bound on its size, and then for each block to scan it, find its last level, walk the significance map forwards and walk the levels backwards. `kernels::pack_macroblock` now reads them once. It leaves each 4x4 block as sixteen bytes in scanning order, a mask of the levels that are not 0, and the bitwise or of each four blocks. The pattern, the count, the size bound and the rate all read that.

- **Saturation.** A byte holds a magnitude up to 254, and 255 stands for any larger one. The rate then reads the level itself, and the size bound falls back to the bound by blocks.
- **One pass.** The significance map and the levels are rated together, from the last level to the first. Each entry of the level rate table also says which entries the next level reads, so the walk does not work out the context state again.
- **AVX2.** `Avx2::pack` and `Avx2::pack_macroblock` take absolute values, limit them to 255, narrow them with two packs and reorder them with one shuffle.
- **Fallback.** The scalar path packs in the same way in safe code and stays the reference. It runs without AVX2 and with the `scalar` feature. On an M5 Pro it needs 0.3% to 0.7% fewer instructions than before on three clips.

Four jobs at an IDR interval of 250 and four at 32, 60 pictures, QP 22 and 28, arms in shuffled order, 30 calls per arm and cell at one thread and 24 at default threads. Encoding time against the encoder with the search ring kernel, arithmetic mean over the ten cells, with a second build of it as the control:

| Interval | Host | One thread | Control | Default threads | Control |
|---|---|---:|---:|---:|---:|
| 250 | EPYC 7763 | 0.974 | 0.999 | 0.982 | 1.000 |
| 250 | Xeon 8573C | 0.972 | 1.000 | 0.982 | 1.001 |
| 250 | Xeon 8573C | 0.973 | 1.002 | 0.982 | 1.000 |
| 250 | Xeon 8573C | 0.972 | 1.000 | 0.982 | 1.002 |
| 32 | EPYC 7763 | 0.971 | 0.999 | 0.982 | 1.000 |
| 32 | EPYC 7763 | 0.971 | 1.002 | 0.983 | 0.999 |
| 32 | EPYC 9V45 | 0.949 | 0.987 | 0.971 | 0.994 |
| 32 | EPYC 9V74 | 0.975 | 1.001 | 0.978 | 0.999 |

The whole call, with the driver's reading and writing, takes 0.952 to 0.978 of the time at one thread and 0.974 to 0.984 at default threads.

Instructions at one thread, over the first 30 pictures at an interval of 250, are 0.982 of the previous encoder's on average: 0.99 on A and B, 0.98 to 0.99 on C, 0.97 to 0.98 on D and 0.96 to 0.97 on E. All 120 streams are the same.

## Smaller records and fixed-size copies

After the rate estimate, copying was the largest cost that did not change a decision: about an eighth of the time at one thread with glibc, and about a quarter with musl's own `memcpy`, which starts slowly. Three changes remove part of it.

- **Partition records.** A candidate is copied whenever it is proposed, merged or tried. It kept room for sixteen partitions of 56 bytes and 32 vector differences of 8 bytes. Positions and sizes now take a byte each and vectors 16 bits per component, so the partitions take 256 bytes instead of 896 and the differences 128 instead of 256. Search still works on the wide `Part`, which is built when a partition is read. A vector outside 16 bits is clamped, so it stays outside the range of the level and is refused as before.
- **Transforms in place.** The forward transforms of a prediction came back by value, sixteen blocks at a time. `forward_four` writes four blocks into a buffer of the caller, which quantizes them before the next four. The test for an empty macroblock stops at the first four blocks with a level.
- **Row copies.** Areas of a prediction are 4, 8 or 16 samples wide. Their rows are copied as arrays of that size, which compiles to a load and a store instead of a call. The arithmetic coder appends its usual four bytes in the same way.

Four jobs at an IDR interval of 250 and four at 32, 60 pictures, QP 22 and 28, arms in shuffled order, 30 calls per arm and cell at one thread and 24 at default threads. The musl arms are linked statically with mimalloc, as the Linux release is. Encoding time against the encoder with packed levels, built for the same C library, arithmetic mean over the ten cells:

| Interval | Host | glibc, one thread | glibc, default | musl, one thread | musl, default |
|---|---|---:|---:|---:|---:|
| 250 | EPYC 9V45 | 0.965 | 0.968 | 0.917 | 0.926 |
| 250 | EPYC 9V74 | 0.961 | 0.968 | 0.944 | 0.942 |
| 250 | EPYC 9V74 | 0.962 | 0.965 | 0.935 | 0.938 |
| 250 | Xeon 8573C | 0.969 | 0.972 | 0.876 | 0.914 |
| 32 | EPYC 7763 | 0.971 | 0.978 | 0.927 | 0.944 |
| 32 | EPYC 9V45 | 0.971 | 0.972 | 0.931 | 0.929 |
| 32 | EPYC 9V45 | 0.962 | 0.966 | 0.927 | 0.928 |
| 32 | EPYC 9V74 | 0.966 | 0.969 | 0.934 | 0.939 |

A second build of the same base takes 0.996 to 1.004 with glibc and 0.994 to 1.012 with musl. The whole call, with the driver's reading and writing, takes 0.962 to 0.980 with glibc and 0.878 to 0.946 with musl.

Instructions at one thread, over the first 30 pictures, are 0.976 of the previous encoder's on average at an interval of 250 and 0.977 at 32, between 0.973 and 0.981 on every input. All streams are the same.
