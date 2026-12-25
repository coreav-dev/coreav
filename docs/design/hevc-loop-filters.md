# HEVC loop filter rows

The opt-in decoder applies vertical deblocking, horizontal deblocking, then sample adaptive offsets (SAO), as specified by ITU-T H.265 V11 clause 8.7. The scalar sample functions remain the numerical reference. No other implementation is a source. [The deblocking note](hevc-deblocking.md) covers the boundary kernels.

## Filter one CTU row at a time

Clause 8.7 describes whole-picture phases, but each phase only needs a few lines of the previous one. A single-threaded picture is therefore filtered one CTU row at a time, so its samples are still cached when the next phase reads them:

1. Filter the vertical boundaries of CTU row `n`. They read and write only that row's lines.
2. Filter the horizontal boundaries of row `n - 1`, up to and including its lower edge. That edge is the last one to change row `n - 1` and reads four lines of row `n`, which step 1 completed. Vertical boundaries of row `n + 1` never read a line that this step writes.
3. Apply SAO to row `n - 1`. It reads one line of row `n`, which step 2 completed. No later deblocking step reads row `n - 1`.

After the last row, steps 2 and 3 run for that row too. Samples, counters and the boundary decisions equal those of the whole-picture phases. A deadline is checked at least once per CTU row and phase.

Edge offsets must read deblocked samples that SAO has not changed yet. Whole-picture filtering kept a second copy of the component for that. The row order needs only a working copy of the current CTU row with one line on each side, plus the last deblocked line of the row above, which is saved before SAO changes it. Both are allocated and charged to the memory limit before the first sample changes, so a refusal leaves the picture unfiltered. A CTU row without edge offsets skips the copy, and a picture without them allocates nothing.

Tiled pictures that filter horizontal bands on several threads keep the three phases and a complete deblocked copy, because neighbouring bands change concurrently.

## Resolve block decisions once

SAO parameters are constant over a component's coding tree block. Resolve the offset range, band position or edge direction once per block. Availability of the two edge neighbours is constant over the block's corners, sides and interior, including diagonal corners and independently restricted tile and slice boundaries. Adjacent available parts are joined, so an ordinary block is three rectangles: its first line, its last line and everything between, at full width. Protected cells (lossless coding units and PCM with loop filtering disabled) are looked up once per block; only a block that contains one is cut into cell rows.

Band filtering reads and writes the same block and needs no source copy.

## Bounded block interface

`SaoBand::new(depth, offsets, position)` and `SaoEdge::new(depth, offsets)` validate block parameters. `apply_rows` filters a rectangle: bands in place, edges from a source buffer into a disjoint output with the same stride. The two edge neighbours lie one fixed distance before and after each sample. Extents are checked before any access. Sample values are checked while filtering, so an out-of-range sample refuses the block but leaves its output unspecified; the decoder then fails the picture, as it did after an earlier row had been written. The one-row `apply` still validates before writing. The scalar sample interface remains available for independent differential checks.

## Vector scope and proof

AVX2 lives only in `coreav-kernels-hevc/src/simd/loop_filter.rs`. The existing cached runtime capability gates calls, and the `scalar` feature removes the SIMD module. Both depths use signed 16-bit lanes, to which 8-bit samples are widened (see `hevc-sample-storage.md`). Samples are at most 1,023 and offsets at most 31 in magnitude, so comparison, addition and clipping never narrow a value. A byte shuffle selects the offset from the edge class or the band index, and its low byte is sign-extended.

Each row uses groups of sixteen samples, then one of eight. A shorter tail is copied sample by sample through a local array. Loads and stores therefore stay inside the checked rectangle. No padding, alignment or aliasing assumption extends beyond Rust slice borrows. Tests compare all band positions and samples, all edge comparison classes, offset extremes, clipping, malformed inputs and exact buffer extents with the scalar sample functions. A randomised picture test compares row and band filtering with whole-picture deblocking followed by sample-by-sample SAO, over mixed SAO kinds, slices, tiles and protected cells. Differential fuzzing calls the safe interface against the scalar reference. Full conformance runs in both feature modes on Actions before acceptance.
