# HEVC intra prediction kernels

This family implements ITU-T H.265 V11 (01/2026), clause 8.4.4.2, for the opt-in Main and Main10 decoder. Its reference substitution, smoothing and decoded samples stay unchanged. Interpolation, inter prediction combining, inverse transforms, filters and decoder scheduling are outside this change.

## Safe specialization first

The previous predictor selects a mode, derives its angle, resolves negative references and checks the output address for each sample. It also calculates the DC sum for every mode. The replacement selects planar, DC or angular prediction once per block. Planar prediction hoists its two endpoints and row terms; DC alone computes its sum. Active output rows are borrowed without touching padding.

Angular prediction prepares a bounded main-reference array once. For a side length `N`, logical indices `-N` through `2*N` fit a fixed 97-element array. Positive references follow the selected top or left edge; negative references use the same inverse-angle projection and rounding as the literal equations. Each projected row or column derives its integer offset and fractional weight once, then interpolates consecutive prepared references. Horizontal prediction writes columns without allocating a transposed block.

Reference samples lie in `0..=1023`, so every step works in 16-bit lanes. Planar weights add up to 64, and strong smoothing weights too, so the largest sum with its rounding term is `64 * 1023 + 32 = 65504`. Angular weights add up to 32. Smoothing and the DC boundary weights add up to 4. The DC sum itself is 32-bit. Planar and DC outputs and angular interpolation are rounded convex combinations, so their results stay in the sample domain without clipping. Only the luma boundary adjustment for horizontal and vertical modes can leave that domain; it uses signed 32-bit arithmetic and clipping.

The side length is a compile-time constant of each instantiation, and every row is borrowed as a fixed array. The compiler can therefore vectorize the loops with the baseline instructions of x86-64 and arm64. Horizontal modes predict into a local transposed block and copy it out by rows. The angular line reads one entry past the last reference with weight zero, so a whole-sample direction needs no separate path. All local arrays fit within the existing scratch bound; resource accounting does not change.

No unsafe code or CPU requirement beyond the baseline is introduced. After this change the kernel is a small part of decode time, so private AVX2 code would need a separately measured benefit under [the kernel policy](hevc-simd.md).

## Decoder side

Without constrained intra prediction, the neighbours of a block have few states. By 6.4.1, availability depends on decoding order, slice and tile. An aligned block of the same size lies inside one CTB, so it is available as a whole or not at all. The walker therefore checks the first cell of each side. If the left block, the block above and the corner are available, it passes both picture edges to `IntraReferences::surround`, with the number of samples available below the left block and to the right of the block above. That call copies each side with a loop of fixed length and repeats the last available sample over the missing ones. Debug builds check every cell of a side against the first.

In all other cases, such as constrained intra prediction and blocks at a slice, tile or picture edge, the walker gathers references one side of the block at a time. It looks up the cells and the samples of a side once, cuts the side at the picture and tile edges, checks each cell once and keeps the results as bits. It then appends each longest run of available or missing cells to `IntraReferences`, from the bottom left up to the corner and on to the right. An available run is copied from the picture or from the saved row above. Samples outside the picture or the tile are missing.

`IntraReferences` substitutes missing references as runs arrive, by 8.4.4.2.2: a missing run repeats the reference before it, and the first available run also fills the missing references before it. The kernel gets complete 16-bit samples, without an availability flag for each one, and copies them only to filter them.

Intra blocks are predicted into the picture, and a coded residual is then added in place, as for inter blocks. The references are copied before the prediction is written, so the block never reads its own output. A failed block fails the picture, so partly written samples are never published.

## Verification

Independent literal equations for substitution, smoothing and prediction cover every mode, size and depth. Additional randomized references cover missing samples, smoothing choices, both components, unaligned output starts and exact final-row extents, with padding left unchanged. The existing malformed-input checks retain rejection before output writes. Complete conformance and census checks continue to compare decoded bytes with the qualified oracle. Reference timings compare explicit main and candidate commits on the same runner with identical verified inputs; performance results remain separate from this design.
