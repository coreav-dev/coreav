# HEVC decoding at the default thread count

## Scope

This note covers native HEVC decoding when the caller leaves the thread count at its default (one worker per available CPU, at most sixteen). Picture scheduling with raster-row reference publication is described in `hevc-frame-threading.md`; wavefront decoding in `hevc-threading.md`. This change keeps both designs, their admission rules, output contract and memory accounting. It moves work off the caller thread so that the existing picture overlap can use every admitted worker. Build defaults and the CLI are unchanged; native HEVC stays behind `native-hevc`.

## Where default-thread time goes

A diagnostic build (`--cfg hevc_thread_diagnostics`, timing spans only, absent from ordinary builds) decoded the twenty-four non-WPP reference inputs at one worker and at the automatic count on four-CPU Linux runners, up to thirty-two pictures each. Shares below are fractions of each input's wall time.

| Group | Inputs | Automatic/one-worker wall | CPU/wall at automatic |
|---|---:|---:|---:|
| Raster-row overlap | 12 | 0.46–0.67 | 1.87–2.96 |
| Tiled pictures | 10 | 0.98–1.00 | 1.00 |
| Complete-reference only | 2 | 0.75–1.02 | 1.03–1.49 |

One-worker time splits into slice decoding (entropy decoding, prediction and residual reconstruction; 34–81%), whole-picture or band filtering (7–35%), output packing (3–31%), and parsing, framing and process startup (2–9%, except on one input that decodes in a tenth of a second). Entropy decoding is interleaved with reconstruction in one CTU traversal, so its share is not separable without changing that traversal; it does not serialize picture overlap because each picture owns its CABAC state.

At the automatic count, the raster-row inputs are limited by the caller thread rather than by reference waits:

- The caller runs one picture job in every window of four itself (28–76% of its wall time). While it reconstructs, it cannot parse or seal the next picture, and finished workers idle.
- The caller packs every output frame (17–55% of wall time). Packing checks and copies one sample at a time.
- Worker reference-row waits cost 10–41% of wall time, summed over workers.

Tiled pictures never enter the scheduler in raster-row mode: each one settles earlier work, disables picture jobs and decodes serially on the caller.

## Ceiling

With a dependency-limited picture overlap of 3.3–3.9 pictures per step at four workers (the actual-read row model in `hevc-frame-threading.md`), the raster-row inputs can reach about 0.28–0.30 of one-worker time once the caller does only serial parsing and sealing and packing is no longer a serial stage. They measure 0.46–0.67 today. Tiled inputs need intra-picture tile decoding to move at all; that is outside this change.

## Changes

### All picture jobs run on workers

`Scheduler::seal` starts a worker thread for every admitted picture job whenever more than one worker is configured. The caller no longer executes the last job of a window itself. The window size, lag, admission certificate, worker-stack charges and reconciliation order are unchanged: the number of reconstruction threads still equals the admitted worker count, and the caller only parses, seals, reconciles and packs. If a worker cannot start, the existing fallback runs the job on the caller after starting or completing every earlier producer, as before. One configured worker keeps the synchronous path.

The deadlock argument is unchanged. Jobs start in coded order, every reference edge points to an earlier coded picture, and the earliest unfinished producer is always running on a worker or on the caller.

### Bulk output packing

`fill_planes` validates each cropped source row with a reduction over the row (the maximum sample against `1 << bit_depth`) and then converts the whole row: eight-bit output narrows each sample to one byte, ten-bit output writes each sample as two little-endian bytes. Both loops are plain safe Rust over equal-length slices, which the compiler vectorizes. A row containing a sample at or above the depth limit still fails with the same error before the frame can be returned; frames are never returned after a packing error, so no partial-row contents are observable.

## Verification

- Existing thread-count-independence tests compare samples, output order and semantic counters at 1/2/4/8 workers; generated overlap tests require real concurrent raster jobs.
- `dependent_raster_job_reads_a_building_predecessor_before_its_first_publication` also requires that no picture job ran on the caller thread.
- `packed_rows_match_per_sample_little_endian_samples_and_refuse_excess_depth` compares bulk output against per-sample little-endian bytes for both depths, cropped and uncropped, and requires the depth-limit error.
- Both full conformance runs (automatic and forced-scalar kernels) at the change's head.
- A same-host reference run of the automatic and one-worker arms against the parent commit on the same twenty-four inputs.

## Further levers, not in this change

| Lever | What it removes | Counted ceiling (automatic/one-worker) |
|---|---|---|
| Tile-parallel decoding of tiled pictures, then band-parallel filtering | Serial slice decoding of 2–8 independent tiles and serial filtering | Tiled inputs from 1.00 to about 0.50 (tiles only) or 0.36 (tiles and filtering) |
| More picture jobs in flight than CPUs while workers wait on reference rows | Reference-row waits (16–18% of each worker's time on most raster-row inputs once the caller no longer reconstructs) and window idle time | Raster-row inputs from about 0.43 to about 0.33; needs a window and memory certificate beyond the CPU count |
| Packing on workers after a picture's coded fence | The remaining caller packing | Small once packing is bulk; measured after this change |
| CABAC `asm!` site, `fast/` hot-path module, wider SIMD | One-worker instruction count | Bounded by their one-worker shares; each needs its own ceiling count |
