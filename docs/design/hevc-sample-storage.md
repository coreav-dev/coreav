# HEVC sample storage by bit depth

The native HEVC decoder keeps every sample in 16 bits, also for 8-bit video. Half of the memory it reads and writes for samples is then zero bytes. This change stores 8-bit video in 8-bit samples. 10-bit video stays in 16-bit samples and runs the code it runs today.

## Why

A throwaway build that stored all samples as `u8`, with the same arithmetic, took 0.926x the one-thread wall time on 20 8-bit inputs, and every one of them was faster. It executed 0.993x the instructions, so nearly all of the gain is time per instruction. The likely cause is that half as many bytes pass through the caches; no cache counters were read. That build could not decode 10-bit video, so 0.926x is an estimate of the most this change can give, not its result.

## Storage follows the active parameter set

The sequence parameter set gives one bit depth for luma and chroma, 8 or 10. A picture's storage follows from it: 8 bits for depth 8 and 16 bits for depth 10. The depth is fixed for a whole coded video sequence, so the choice is made once per picture, when it is allocated.

`Planes` holds the three components of a picture, either all as `Vec<u8>` or all as `Vec<u16>`. A picture with mixed storage cannot be built. A retained picture holds its three `ReferencePlane<S>` in the same way. These owners use one of the two:

| Owner | Samples |
|---|---|
| `Frame` | the picture being decoded, and the scratch block of explicit weighted prediction |
| `RetainedPicture` | reference and output pictures, spare buffers, and pictures published row by row |
| `raster::Window` | the lines kept between tree block rows, in one buffer set with one type |
| `parallel::Band` | the samples a wavefront row hands to the picture |

The working lines of sample adaptive offset live only inside one filtering call, so they are generic over the sample type and need no enum.

`Scratch::output` is written nowhere except when one worker's copy is refreshed from another's, and nothing reads it. It is removed first.

## One source for both sizes

`Sample` is a sealed trait of the kernel crate, implemented for `u8` and `u16`. It provides the number of bits, widening to `u16` and `i32`, and narrowing of a value that is already clipped. Code that touches samples is written once, generic over `S: Sample`. The compiler builds it for each type, so the 16-bit build of each function has the same loads, stores and arithmetic as today.

Code that does not touch samples is not generic: entropy decoding, the tree walk, motion vector prediction, block state, deblocking decisions about edges and strengths, the reference list and output order. The storage is examined where that code enters sample code:

| Entry | Examined |
|---|---|
| Intra prediction and residual of a transform block, raw PCM block | once per block |
| Inter prediction | once per prediction unit |
| Deblocking and sample adaptive offset | once per call for a picture, band or tree block row |
| Copies between rows, published rows, picture hash, copy to the output frame | once per copy |

Inside one of these calls the type is fixed. A decoder trait, `Stored`, gives generic code the planes of its own type and returns an error if the picture holds the other one. That error means a decoder bug. No stream can cause it, for the reasons in the section on depth changes.

These parts stay single-source without being generic:

- `IntraReferences` holds 16-bit references for both depths. Gathering them widens 8-bit samples. Substitution, smoothing and the projection of angular modes therefore stay as they are, and only the final prediction loops write `S`.
- Predictors between the two steps of bi-prediction or weighted prediction, residuals and coefficients keep their types.
- `BitDepth::max_sample` still returns `u16`.

Two other designs were considered:

- A decoder that is generic as a whole, `Frame<S>`. It would compile the entropy decoder and the tree walk twice and put the type parameter into the scheduler, the reference list and the public decoder, although none of them handles samples. The branch it saves is taken the same way for a whole picture.
- Separate kernels for 8 bits. Every fix would have to be made twice, and the two copies could drift apart.

## Kernels

A kernel that takes samples accepts either type. A depth of 10 with 8-bit samples is refused with `Error::BitDepth` before anything is written. A depth of 8 with 16-bit samples stays valid, although the decoder no longer uses it. It is the reference for the tests below.

The AVX2 kernels compute in 16-bit lanes, as today, except for the filters over 8-bit samples that [the interpolation note](hevc-simd.md) describes. Only the two ends change for `u8`: a load reads `W` bytes and widens them, and a store packs `W` lanes with unsigned saturation and writes `W` bytes. Results are clipped to the sample range before the store, so packing never changes a value. The selection is a constant of the type, so it leaves no branch. Prefetching steps by one cache line, which is 64 samples of 8 bits and 32 of 16 bits.

An 8-bit sample cannot exceed a depth of 8. The range checks of builds with debug assertions, and the check when a frame is copied out, are therefore constant for `u8`. They stay for `u16`.

## Changes of bit depth inside a stream

A new sequence parameter set takes effect only at a picture that starts a coded video sequence. Such a picture predicts from no earlier picture, and no later picture may refer back across it.

- **References.** `inter::predict` already refuses a reference whose size or depth differs from the current picture. This check stays, and it comes before any sample is read. Placeholder pictures for missing references are not predicted from, as today.
- **Pictures waiting for output.** `Dpb::prior_output` outputs or drops every earlier picture before the first picture of the new sequence is allocated, so the reference buffer never holds both kinds. Frames already handed to the caller are packed copies, whose layout does not change.
- **Spare picture.** A released picture lends its buffers only to a picture of the same size. Now the storage must match too. Otherwise the spare is freed before the new picture is allocated, as already happens when the size changes. A spare is never reinterpreted as the other type.
- **Worker frames.** A worker's frame takes its sample type from the picture it helps to decode, not from the bit depth, so the two cannot disagree. The worker cache compares the type with the other sizes and drops its frames when it differs.
- **Row publication.** Row admission already settles the running jobs and computes its plan again when a new parameter set becomes active. The plan uses the sample size of that parameter set. Output space reserved under the earlier plan counts packed frame bytes, which do not change.

## Memory

All accounting goes through the owner's sample size instead of `size_of::<u16>()`: `sample_bytes`, `continuation_capacity`, `qualify_capacities` in both modules, the band estimate of the loop filter, and the job estimate of the scheduler. The picture samples of 8-bit video then take half the memory. The state of each block, 16 bytes for every 4x4 block, does not change.

The scheduler decodes a picture row by row, and so lets others overlap with it, only when the extra rows fit an allowance. The rows hold block state as well as samples, and that part does not shrink. Halving the allowance for 8-bit video would therefore refuse pictures that are decoded in rows today, for example some below 480 lines with 64x64 tree blocks. `row_allowance` counts the samples of the rows in 16 bits for both types, so the choice does not depend on the bit depth.

The tag of `Planes` adds 8 bytes to `Frame` and to `RetainedPicture`. A finished picture never grows its block state, so `RetainedPicture` holds it as a boxed slice, which takes 8 bytes back. Removing `Scratch::output` takes 24 bytes from `Frame` and 2048 bytes from its heap. The fixed allowance of a decoder session falls from 633,616 to 633,600 bytes. The reported peak may not grow at either depth. Both are compared with the base commit.

Memory limits keep their meaning. An 8-bit stream that failed at a tight limit can now succeed, and a limit can now allow more overlap between pictures. Neither changes the decoded samples.

## Interface

`IntraPlane::samples` is a public `&[u16]` today. It becomes an enum of `&[u8]` and `&[u16]`, so a caller sees which storage it gets and must handle both. The native backend is the main caller. It copies 8-bit rows directly and packs 16-bit rows as before. The examples, the fuzz targets and the hash check of the tests follow. The crate is opt-in and unreleased. The frames that the backend returns do not change.

## Unsafe code

No new module, file or exception is needed. The sites that change are in the private `simd` module of `coreav-kernels-hevc`:

| File | Change |
|---|---|
| `simd/interpolate.rs` | `Source` and the sample outputs are generic. Loads, stores and prefetches of `W` samples cover `W * size_of::<S>()` bytes. |
| `simd/deblock.rs` | Line and side loads and stores move the same number of samples, as bytes for `u8`. |
| `simd/loop_filter.rs` | Groups of sixteen and eight samples, the same way. The tail still goes through a local array of eight 16-bit values. |
| `simd/inverse.rs` | Sample loads and stores of four, eight and sixteen samples. Coefficient access does not change. |
| `simd/combine.rs` | The store of eight samples. Predictor access does not change. |

The proof for each site stays the same, because it counts samples: an access covers samples that lie inside a checked rectangle, whatever their size. Every value of `u8` and `u16` is valid, and no load or store needs alignment. An 8-bit access must never read or write a full 16-bit group. This is the new way to get it wrong, so the tests with inaccessible pages run for both types. `simd/fence.rs` already admits `u8`. The rows in `docs/unsafe-sites.md` change with the code.

## Verification

- **Kernels.** Each scalar and AVX2 kernel runs on the same 8-bit block stored both ways and must give the same samples, padding and errors. The existing comparisons with the literal reference then cover both types. The existing fuzz targets make the same comparison, so no target is added. Small helpers without a type parameter are marked `#[inline]`: the generic kernels are compiled in the decoder crate, and without link-time optimization such helpers would otherwise stay calls into the kernel crate.
- **Bounds.** The exact-extent and inaccessible-page tests run for `u8` and `u16`.
- **Decoder.** A test-only switch stores 8-bit video in 16 bits. Generated streams with tiles, wavefronts, weighted prediction, PCM and lossless blocks are decoded both ways, and pictures, errors, counters and block state must match, at one and several threads.
- **Row decoding.** Pictures of many heights are decoded with both sample types, and the same ones must be decoded in rows.
- **Depth changes.** A generated stream changes from 8 to 10 bits and back, with pictures waiting for output at each change, a spare picture of the other storage, and row publication on and off. Its output must equal that of its parts decoded alone.
- **Damaged streams.** Pictures and errors must equal those of the base commit at any thread count.
- **Faults.** Planted faults in the new code must be caught: a wrong load or store width, a wrong prefetch step, a spare of the wrong storage, and a wrong sample size in the accounting.
- **Conformance.** The full run passes with AVX2 and with the scalar kernels.

## Measurement

One run measures the exact base and the change in the same job, with one thread and with default threads, next to FFmpeg 9 with one thread and with its default. 8-bit and 10-bit inputs are reported separately, because an average over both would hide a slower 10-bit path.

- The 20 8-bit inputs keep most of the 0.926x on one thread.
- The four 10-bit inputs are not slower on one thread.
- Default threads are not slower for either depth.
- Peak memory is not higher for any input.

For 10-bit video the risk is code placement and the branch at each entry, since its loops are the same. An instruction count of the 10-bit inputs is therefore read before any timing.
