# HEVC tile-parallel picture decoding

## Scope

This note covers native HEVC pictures that signal more than one tile, decoded through the raster-row scheduler that the native backend uses at more than one worker. It adds two levels of parallelism inside one picture job: independent tile tasks during slice decoding, and horizontal bands during deblocking and SAO. Picture scheduling is described in `hevc-frame-threading.md`, the default-thread changes in `hevc-default-threads.md`, and wavefront decoding in `hevc-threading.md`. Build defaults and the CLI are unchanged; native HEVC stays behind `native-hevc`. Output samples, output order, semantic counters and the first error are the same at every thread count.

## Why tiled pictures are serial today

In raster-row mode a picture with tiles, wavefronts or a zero-lag plan settles earlier work, disables picture jobs and decodes on the caller one slice NAL at a time. The tiled reference inputs send one slice per tile (one input sends four slices per tile), so parallelism inside one slice gains nothing: the slices of a picture have to be held and decoded together. A raster producer cannot convert a tiled picture, so a tiled picture can only run as a whole-picture job. On four-CPU runners the ten tiled inputs (two to eight tiles) decode at 0.99 to 1.00 of their one-worker time.

## Ceiling

The one-worker time of the tiled inputs splits into slice decoding (about 0.49 to 0.67) and filtering (about 0.17 to 0.34). With slice decoding split across tiles and filtering split across bands at four workers, the tiled inputs can reach a median of about 0.29 of one-worker time (0.28 for four tiles, 0.30 for eight, 0.35 for three, 0.43 for two). Tiles alone give about 0.43 to 0.70, because filtering stays serial. The median of the twenty-four reference inputs against default FFmpeg moves from about 4.80 to about 3.15 times FFmpeg's wall time with both parts.

## Changes

### Tiled pictures become exclusive picture jobs

A tiled, non-wavefront picture in a raster-row plan with nonzero lag now queues its slices like any other picture instead of settling and disabling the scheduler. Wavefront pictures and zero-lag plans keep their synchronous path. At its seal the tiled job first drains every earlier job, and the next seal drains the tiled job before it starts another one, so a tiled job never runs beside another picture job. The caller still parses and queues the next picture while the tiled job runs on a worker.

A tiled job's reservation grows by the budgets of the picture jobs it displaces: `(workers - 1)` times the plan's per-job envelope (one retained picture owner plus one continuation job). The plan already reserves `workers + 1` such envelopes, one of which belongs to the picture being queued, so the grant stays inside the admitted plan and changes no admission, refusal or output reservation. Outside raster-row plans no grant exists, and tiled picture jobs keep their serial decode.

### Tile tasks

Inside the job, the picture's slice operations are split into tasks. A new task starts at an independent slice segment whose first CTU is the first CTU of a tile, and at every substream after the first of a slice segment; dependent segments and later slices inside the tile stay with their task. With tiles and without wavefronts, a slice segment carries one substream per tile it covers, and every substream after the first starts at the first CTU of the next tile in tile scan (H.265 clauses 7.3.8.1 and 7.4.7.1), so a slice that spans several tiles is split at its entry points. A task therefore owns whole tiles. A substream task's first CTU is computed from the tile grid; a stream whose entry points do not match its tiles fails a task and decodes serially. Before any task starts, the job locates the substreams of every slice segment once, charged against its reservation, and the tasks share those ranges; splitting a slice into one task per tile therefore reads its data once, not once per task. The job runs only when every operation except the last carries no decoded-picture hash.

Each task's entropy work is bounded by the smaller of the per-slice bound that picture-job admission uses, `Cabac::max_bins(rbsp) + 128 * entry_points`, summed over its slices, and the part of the job's remaining allowance that finished tasks have not used when it starts. A task that would need more fails and sends the picture to serial decoding; when serial decoding fits the allowance, every task's bound covers its own work, because finished tasks used less than the rest of the picture needs. The job thread decodes tasks on the job's own picture; up to `threads - 1` scoped workers decode tasks on private full-size pictures, charged with their stacks against the job's reservation. Tasks are taken in increasing order from a shared counter, so a missing worker only lowers concurrency. A task starts from the state that serial decoding has at that point: the next CTU is the task's first CTU, the previous segment is closed when the task starts a segment and open when it continues one at a substream, and the counters are zero. Entropy contexts, QP prediction and the wavefront checkpoint are reinitialized by the independent segment itself or by the first CTU of the tile (clauses 9.3.1 and 8.6.1). A task that continues a segment skips the segment-start work (context initialization and the dependent-segment count) that the segment's first task already did; a task that ends before its segment's last substream stops after the end_of_subset_one_bit and leaves the segment open.

Decoding inside one tile reads no data written by another tile of the same picture:

- Neighbour availability treats a location in another tile as unavailable (H.265 clause 6.4.1), so intra prediction, most-probable modes, merge and motion-vector candidates and split and skip contexts never read another tile's cells or samples.
- Entropy contexts and the QP predictor restart at the first CTU of every tile (clauses 9.3.1 and 8.6.1), and SAO merge candidates are limited to the same tile (clause 7.3.8.3).
- Temporal motion reads reference pictures only, and deblocking and SAO run after all tiles are merged.

After every worker has joined, tasks are reconciled in order. A task is accepted when it succeeded and the previous accepted task ended at exactly this task's first CTU, closed when this task starts a segment and open when it continues one. Accepted tasks on private pictures are copied into the job picture CTU by CTU (samples, prediction cells and filter parameters); counters and entropy work are summed in task order, and the continuation state comes from the last task. If any task fails, panics, exceeds its bound or does not start where its predecessor ended, the job discards all task results, resets the job picture's cells and filter parameters, and decodes every operation serially from the job's initial state with the full allowance. The reported error, bins and counters are therefore those of serial decoding. The tile attempt does at most `threads` times the allowance of entropy work spread across its workers, about one allowance of wall time, before the serial pass. Sample planes are not cleared: every reconstruction writes a sample before any later read, as worker reuse already relies on.

### Private pictures are kept between tiled jobs

Allocating the private pictures for every tiled job writes every sample, cell and filter parameter of each one and touches every page for the first time, on the job thread before any worker starts. On the 5K and 8K tiled reference inputs this is about an eighth to a fifth of the automatic wall time.

The scheduler therefore keeps the private pictures of the last tiled job and hands them to the next tiled job, the same way wavefront workers keep theirs between pictures. They are reused only when the next job wants the same number of them and every buffer has the same length, the same dimensions, bit depth, CTB size and inter state; otherwise they are dropped and the job allocates new ones. A reused picture takes the job picture's state and scratch values and clears its cells and filter parameters, so it starts in the state a new allocation has except for its sample planes, which are written before any read. Reuse admits at exactly the memory limits a new allocation does: the reused pictures and their stacks are charged as before, and the scratch that a new allocation charges while it runs is checked on top.

While a tiled job runs, its private pictures are charged against its reservation exactly as new ones were. Between jobs they are counted in the scheduler's retained bytes. They are dropped when a picture that is not tiled is sealed, so they occupy the grant only while no other picture job can run: a tiled job drains every earlier job and is drained by the next seal. They are also dropped, together with any already joined in a finished job's result, whenever the decoder synchronizes its picture jobs or changes its thread count. Memory barriers synchronize and then retry without the scheduler's optional bytes, so no retained picture survives into a retry that does not count it.

### Band-parallel filtering

The filter code takes shared picture metadata (cells, filter parameters, the reference catalog) and mutable row slices instead of the whole picture, and returns its counters. Whole-picture finalization of a tiled job then runs in three phases over the job's threads:

1. Vertical-edge deblocking of luma and chroma in CTU-row bands. A vertical edge reads and writes only the rows of its own segment.
2. Horizontal-edge deblocking in bands cut 4 luma rows below each CTU-row boundary. An edge at row 8k reads rows 8k-4 to 8k+3 and writes inside them, and a chroma edge at chroma row 8j reads chroma rows 8j-2 to 8j+1, so each band's reads and writes stay inside its band.
3. SAO per component in CTU-row bands, reading the same read-only deblocked copy the serial path makes.

H.265 clause 8.7.2 filters all vertical edges of the picture before any horizontal edge, and clause 8.7.3 applies SAO to the deblocked picture; the phase barriers keep that order. Counters are summed over bands. A band error fails the picture with the error of the lowest failing band of the earliest phase; on a completely reconstructed picture the deadline is the only reachable filter error. Extra filter threads and their stacks are charged before starting, with serial filtering when they do not fit.

## Verification

- Generated multi-tile streams decode to identical samples, output order and semantic counters at one, two, four and eight workers: one slice per tile, several slices per tile, one slice across several tiles (split at its substreams, with two tasks running at once), a slice split across tiles followed by a dependent segment that starts inside a tile, dependent segments, loop filtering across tiles on and off, and non-uniform tile spacing. A barrier hook requires that two tasks were running at the same time.
- An entropy failure in a middle tile with valid tiles after it, including a broken end of substream inside one slice that spans every tile, a panic in one task, deadline expiry and a private-picture allocation that does not fit return the same error and output prefix as one worker.
- A tiled job locates each slice segment's substreams exactly once, however many tasks the segment is split into.
- Seeded mutations of generated tiled pictures (entry points that are zero, too short, too long, overflowing, inserted, removed or swapped; flipped, zeroed and truncated bytes; emulation prevention bytes with true and stale entry points; corrupted subset ends) decode at two, three, four and eight workers with the same result, entropy work and picture state as serial decoding, including with small allowances and memory limits.
- Band filtering matches whole-picture samples and counters for several CTU sizes, both depths and partial final rows.
- Both full conformance runs (automatic and forced-scalar kernels), and the conformance thread comparison, which decodes every stream at several thread counts and requires identical output.
- A same-host timing run of the automatic and one-worker arms against the parent commit and default FFmpeg on the twenty-four reference inputs.
- Two consecutive tiled pictures decode the second on reused private pictures with the same samples and counters as serial decoding, including after a failed tile attempt and after a geometry change, with poisoned samples, cells and filter parameters left in the reused pictures; reuse succeeds and fails at the same memory limits as a new allocation; the reused pictures are counted in the scheduler's retained bytes and dropped at the next picture that is not tiled.

## Not in this change

- Wavefront pictures and zero-lag plans keep the synchronous path; its whole-picture filtering stays serial.
- More picture jobs in flight than CPUs.
- Overlap of a tiled picture's filtering with the next tiled picture, described in `hevc-tiled-row-publication.md`.
- CABAC `asm!`, the `fast/` module and wider SIMD.
