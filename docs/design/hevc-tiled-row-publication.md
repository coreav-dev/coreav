# HEVC tiled pictures publish filtered rows

## Scope

This note covers native HEVC decoding at more than one worker when consecutive pictures use tiles. It changes how a tiled picture job publishes its samples to later pictures. Tile tasks, band-parallel filtering of the whole-picture path, raster-row jobs, wavefront pictures, build defaults and the CLI are unchanged. Native HEVC stays behind `native-hevc`. Output samples, output order, semantic counters and the first error are the same at every thread count.

## Why tiled streams leave CPUs idle

A tiled picture runs as an exclusive whole-picture job (`hevc-tile-threads.md`). It publishes its samples only when it completes, and the next seal drains it before another job starts. In the tiled reference inputs every inter picture references the picture before it, so the next picture cannot start until the previous one has finished decoding, merging and filtering.

Inside one tiled job, CPUs are idle in two places. The tile tasks use as many threads as the picture has tiles, and tiles differ in size. On four-CPU runners the tile phase averages 1.6 to 3.7 busy threads (2 tiles: 1.6 to 2.0; 3 tiles: 2.5 to 2.7; 4 or 8 tiles: 3.1 to 3.7) and takes 58 to 79 percent of wall time. The whole-picture filter then takes 9 to 28 percent of wall time, and nothing else can run until it ends.

## Ceiling

Removing the filtering of tiled pictures entirely (a diagnostic, not bit-exact) brings the ten tiled inputs to 0.73 to 0.92 of their automatic wall time, and the twenty-four reference inputs to 0.935 gmean. This bounds what hiding the filter behind the next picture's tile tasks can save. A model that runs the filter serially beside the next picture's tile tasks, with four CPUs shared between them, gives about 0.94 gmean.

## Changes

### A tiled picture in a raster-row plan publishes rows

When a tiled, non-wavefront picture is sealed in a raster-row plan with nonzero lag, and the decoder has room for it (see Memory), the job gets a row store like a raster job's. Its backing is a newly allocated full-size picture, because the job picture itself stays whole for the tile tasks. The job decodes its tiles as before: tile tasks, private pictures, merge, and the same serial fallback. It then filters and publishes the whole picture one CTU row at a time, on the job thread, in the order the raster producer uses:

1. Commit the motion cells of CTU row 0 and deblock the vertical edges of row 0.
2. For each later row `r`: deblock the vertical edges of row `r`, then filter the band of row `r - 1`, then commit the motion cells of row `r`.
3. Filter the last band.

Filtering a band deblocks the horizontal edges below its top row through its bottom row, saves the band's last deblocked row for the next band's SAO, applies SAO from a band-sized copy of the deblocked rows, and commits the band's samples to the row store. The row store's existing checks hold: a sample commit covers exactly the rows from the filtered frontier to the motion frontier, and the filtered frontier advances one CTU row per commit.

The band SAO copy now covers only the rows SAO reads, one row above and below the band, and passes its own origin to the SAO kernel. The raster producer uses the same copy. Its results are unchanged, and it copies fewer rows.

### The next tiled picture overlaps the filter

A tiled row job is still drained before any later picture that is not a tiled row job. A later tiled row job instead drains every earlier job except the tiled row job immediately before it. Its tile tasks read that picture through the row store and wait for the rows they need, exactly as raster consumers do.

Each tiled row job hands its private tile pictures to its successor. The job puts them in a hand-off slot when its tile phase ends, before it filters. The successor's job thread waits for the slot before its own tile phase, so one set of private pictures serves both jobs and is never allocated twice. Every exit path of the predecessor fills the slot, including errors and panics. A slot that no successor claimed returns its pictures to the scheduler cache when the predecessor is drained.

While a picture filters, the decoder runs at most one thread above the worker count: the filtering job thread beside the successor's job thread and its tile workers. The predecessor never waits for the successor, and the successor's waits are on rows of an earlier coded picture that is already running, so the existing deadlock argument holds.

### Memory

The lag certificate in `hevc-frame-threading.md` is unchanged. The tiled job grant of `(workers - 1)` job envelopes moves with the private pictures: when a successor claims the hand-off, the predecessor's reservation drops by its grant and the successor's reservation carries it. The private pictures are counted once, in the reservation of the job that will use them next.

The backing picture, the row window and the row-store record are optional memory. A tiled picture becomes a tiled row job only when they fit in the room left under `max_memory_bytes`, counted with the parser, the DPB, external output, the current picture and every reservation of the scheduler, at the moment of the seal. Otherwise the picture runs as an exclusive whole-picture job, as before. Because the optional memory comes only from that room, every memory limit that decodes with whole-picture tiled jobs also decodes with tiled row jobs.

### Output stays bit-exact

Reconstruction of a tiled picture is unchanged. Filtering performs the same edge and SAO operations with the same inputs as whole-picture filtering:

- Vertical edges of a row read and write only that row. Every vertical edge of a row is filtered before any horizontal edge that reads it, because row `r` is vertically deblocked before the band of row `r - 1`, whose last horizontal edge reads up to four rows into row `r` (H.265 clause 8.7.2).
- A band's horizontal edges are the edges below its top row through its bottom row. An edge writes at most three rows on each side, so after a band is filtered no later edge writes its rows.
- SAO reads deblocked samples (clause 8.7.3). The band copy holds deblocked rows; its row above the band is the saved pre-SAO row of the previous band, and its row below is already deblocked.
- Counters are summed per edge and per SAO block, as before.

Consumers read only rows below the filtered frontier, and never read a row that a later operation writes. The hash of a decoded-picture-hash SEI is checked on the filtered picture after the last band, as before.

## Verification

- Whole-picture versus row-by-row filtering of generated pictures at several CTU sizes and both depths, with partial last rows, SAO edge and band classes, and deblocking across tile and slice boundaries on and off: equal samples and counters.
- Generated tiled streams where each picture references the previous one decode at 1, 2, 4 and 8 workers with the same samples, output order and semantic counters. A test requires that a tiled picture read rows of a predecessor that was still publishing, and that the private pictures were reused across the hand-off.
- A panic in a tiled predecessor after its tile phase wakes the successor and ends the decode with the panic error. An entropy failure in a tiled predecessor gives the same error and output as one worker.
- Across a sweep of memory limits, every limit that decodes with whole-picture tiled jobs also decodes with tiled row jobs, with identical output; the sweep covers both the fallback and the row path. The existing session and memory-boundary tests stay unchanged.
- Both full conformance runs and the conformance thread comparison.
- Same-host timing of automatic and one-worker decoding against the parent commit and default FFmpeg on the twenty-four reference inputs, and peak memory of the 8K tiled inputs.
