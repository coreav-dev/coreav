# H.264 encoder redesign

## Goal

The opt-in native H.264 encoder should reach the speed of x264's medium preset at the same thread count and x264 medium's PSNR BD-rate, with one default configuration and output that does not depend on the thread count. Speed is judged against x264 medium with its defaults, both encoders at a CRF, which is what a command without a rate option uses (x264's defaults include CABAC, B pictures, several reference pictures, the 8x8 transform, weighted prediction, lookahead-driven quantization) and BD-rate against x264 medium with PSNR tuning, the objective the native encoder optimises. Settings matched to the native encoder (Main profile with CABAC and the 4x4 transform only, one reference picture, no B pictures, fixed QP, PSNR tuning) are measured at every step as well, but phase 2 does not wait for parity there. Output may change on the way.

This note measures where the encoder stands, explains why further tuning of the current design will not reach either target, and plans a staged rebuild of the encoder core. It replaces the roadmap section of [h264-encoder-pipeline.md](h264-encoder-pipeline.md). Inputs are the specification, published literature, black-box runs of the x264 program and analysis of its output; no other encoder's source is used.

## Where the encoder stands

### Method

Two GitHub Actions x86-64 jobs (Ubuntu 24.04, four logical CPUs on two SMT cores) ran main at `d8aa89a04f`: host 1 an AMD EPYC 9V74, host 2 an Intel Xeon 6973P-C. Inputs are the existing lossy A to E sequences, sixty pictures each at 30 pictures per second, prepared with their recorded digests (A 640x480, B 368x800, C 480x416, D and E 640x368; D and E are real camera motion). The native encoder ran from the `dist` profile with fixed QP, GOP 32 and deblocking. x264 is the program built at the oracle's `X264_COMMIT` (core 165), given the same raw samples with explicit limited-range BT.709 signalling:

- **Matched:** `--preset medium --tune psnr --profile baseline --level 3.0 --qp Q --keyint 32 --min-keyint 32 --no-scenecut --bframes 0 --weightp 0 --ref 1 --rc-lookahead 0 --sync-lookahead 0 --ipratio 1 --pbratio 1 --chroma-qp-offset 0`.
- **Medium:** `--preset medium --crf Q`, everything else at its defaults (High profile, CABAC, three B pictures, three references, the 8x8 transform, weighted prediction, adaptive quantization and its psychovisual options).
- **Medium, PSNR tuning:** `--preset medium --tune psnr --crf Q`, a diagnostic anchor with the same objective as the native encoder.

One thread means `--threads 1` and `Encoder::with_threads(.., 1)`, both pinned to CPU 0; default threads means x264's automatic count and `Encoder::new` (four workers here), unpinned. Quality uses Q = 22, 28, 34 and 40. Every stream is decoded by the pinned FFmpeg 9.0.2; native reconstructions equal those decodes in all 40 cases, and native streams are identical at one and four workers. PSNR comes from summed squared error per plane against the prepared input. BD-rate is PCHIP on log rate over each pair's common PSNR interval, without extrapolation; positive means the native encoder needs more bits. Timing uses Q = 22 and 28: one warm-up and five retained calls per arm and cell in shuffled order, process wall time, median per cell, and the arithmetic mean of the ten per-cell ratios. Instruction counts come from Callgrind, with x264 on its AVX2 code path (Valgrind does not expose AVX-512).

### Speed

Native time divided by x264 time; higher means the native encoder is slower. The native encoder and x264 matched run at a fixed QP, x264 medium at a CRF. With a CRF on both sides the native encoder takes longer: see [the CRF activity pass](#the-crf-activity-pass).

| Anchor | Threads | Host 1 wall | Host 2 wall | Host 1 encode-only | Host 2 encode-only |
|---|---|---:|---:|---:|---:|
| Matched | 1 | 3.52 | 2.93 | 3.19 | 2.74 |
| Matched | default | 4.01 | 3.31 | 3.63 | 3.19 |
| Medium | 1 | 2.28 | 2.02 | 2.08 | 1.89 |
| Medium | default | 2.21 | 1.89 | 1.99 | 1.80 |
| Medium, PSNR tuning | 1 | 2.54 | 2.22 | 2.32 | 2.08 |
| Matched, x264 limited to AVX2 | 1 | | 3.25 | | 3.05 |
| Medium, x264 limited to AVX2 | 1 | | 2.10 | | 1.97 |

Per-cell ratios range from 2.5 to 4.1 for matched and 1.5 to 2.6 for medium at one thread. Encode-only divides the native driver's own encode interval by x264's reported encoding time; both exclude process start, and the native wall time also includes writing its reconstruction. On the four logical CPUs, the default thread count speeds the native encoder up 1.88 to 1.90 times over one thread, x264 matched 2.12 to 2.14 times and x264 medium 1.76 to 1.82 times.

Instructions executed, one thread, host 2:

| Cell | Native (G) | x264 matched (G) | Ratio | x264 medium (G) | Ratio |
|---|---:|---:|---:|---:|---:|
| A-22 | 3.54 | 1.02 | 3.48 | 1.60 | 2.21 |
| A-28 | 3.45 | 1.02 | 3.40 | 1.54 | 2.24 |
| B-22 | 3.15 | 0.81 | 3.90 | 1.50 | 2.11 |
| B-28 | 2.73 | 0.78 | 3.51 | 1.43 | 1.90 |
| C-22 | 5.74 | 1.46 | 3.94 | 1.98 | 2.91 |
| C-28 | 4.00 | 0.97 | 4.10 | 1.55 | 2.57 |
| D-22 | 15.30 | 3.87 | 3.95 | 5.37 | 2.85 |
| D-28 | 11.28 | 2.68 | 4.22 | 4.33 | 2.61 |
| E-22 | 20.17 | 5.84 | 3.46 | 7.37 | 2.74 |
| E-28 | 15.74 | 4.07 | 3.87 | 5.88 | 2.68 |
| Mean ratio | | | 3.78 | | 2.48 |

What limits these numbers: the native encoder is bound by its instruction count, not by memory or I/O; it retires more instructions per cycle than x264, which is why the instruction ratio exceeds the time ratio. The hosts are shared cloud machines whose CPU model changes from run to run, so wall ratios move by about 20% between hosts. Instruction counts barely move with load, but they compare directly only between runs that execute the same instruction-set and library path, which is why x264 is always counted capped at AVX2. x264 uses AVX-512 where the CPU has it, which is worth 4 to 10% of its time on host 2; the native encoder's vector kernels are AVX2. The median spread within a timing cell was 3% on host 1 and 7% on host 2. x264 medium limited to AVX2 produced different bytes from its AVX-512 run in 30 of 780 timed calls; its timing is reported, its streams are not used.

### Compression

BD-rate of the native encoder against each anchor at one thread, Y / U / V, percent. Against default-thread x264, luma values differ from these by at most 1.5 points and chroma by up to 7.5 points (A against medium).

| Input | Matched | Medium | Medium, PSNR tuning |
|---|---|---|---|
| A | +4.9 / −1.9 / +0.8 | +84.1 / +266.2 / +238.3 | +85.0 / +87.4 / +66.4 |
| B | +3.4 / +4.9 / +5.1 | +88.2 / +115.8 / +109.6 | +106.4 / +103.8 / +111.8 |
| C | +9.4 / −2.2 / −9.9 | +96.4 / +115.1 / +83.7 | +152.7 / +103.3 / +79.9 |
| D | +22.2 / +10.2 / +3.8 | +61.5 / +112.6 / +93.9 | +82.4 / +70.2 / +60.3 |
| E | +22.9 / −0.9 / +5.8 | +34.8 / +54.0 / +62.4 | +52.5 / +21.3 / +27.8 |
| Mean | +12.6 / +2.0 / +1.1 | +73.0 / +132.7 / +117.6 | +95.8 / +77.2 / +69.2 |

At the matched settings the remaining gap is on real motion. x264's own statistics at QP 28 show it coding 15% (D) and 31% (E) of P macroblocks with 16x8 or 8x16 partitions, which the native encoder reaches only by merging 8x8 results. Against medium's defaults the gap comes mostly from coding tools the matched settings exclude: x264 codes 40 to 44 of the 60 pictures as B pictures on A to D, and skips 88 to 99% of B macroblocks on A to C.

### Where the time goes

Inclusive share of encoder instructions, one thread, host 2, mean of QP 22 and 28; stages overlap.

| Stage | A | B | C | D | E |
|---|---:|---:|---:|---:|---:|
| P inter decision | 38.8 | 36.5 | 52.5 | 54.9 | 55.1 |
| of which motion search | 10.2 | 5.7 | 27.9 | 33.4 | 32.7 |
| of which exact inter candidates | 19.3 | 20.0 | 20.8 | 20.1 | 21.5 |
| Intra decision (IDR and P) | 22.5 | 25.5 | 20.4 | 19.2 | 15.7 |
| Coefficient-level refinement | 9.8 | 6.4 | 11.1 | 15.7 | 19.4 |
| Exact syntax counting and writing | 10.0 | 11.2 | 12.1 | 12.7 | 14.1 |
| of which the final write | 3.7 | 3.4 | 2.7 | 2.9 | 3.5 |
| Deblocking | 9.1 | 10.2 | 4.7 | 2.5 | 2.1 |
| `memcpy` and `memset` | 15.8 | 17.3 | 12.0 | 9.5 | 9.0 |

By source file, about 30% of instructions are inlined standard-library code: `Option` and `Result` handling, slice index checks, checked integer arithmetic and iterator adapters. The largest single functions are `memcpy` (10.0% of all instructions), the CAVLC residual coder `cavlc::block` (8.6%, almost all of it counting rather than writing), the SAD row loop (7.2%) and the deblocking row filter (5.2%). Sampled profiles on host 2 rank the same functions first.

## Why the current design cannot reach the target

The encoder decides each macroblock by building candidates as complete values: each candidate owns its prediction tile, quantized coefficients and reconstruction, and its rate is measured by running the macroblock writer in counting mode. Ranking by SATD already trims the candidate lists, but every candidate that survives pays a full transform, quantization, reconstruction, squared error and CAVLC traversal, and is copied as it moves through the decision. Reference pictures are unpadded, so motion compensation clamps its reads and every fractional probe interpolates its window again. Each kernel call returns a `Result` and checks its slices.

These choices are spread across every stage, so no single stage dominates the profile. Recent tuning rounds (pruning gates, vector kernels, row threading, dispatched deblocking) each removed about 2 to 6% of instructions, and the instruction gap to matched x264 is still 3.8 times. Closing it needs the cost of each candidate to fall by a large factor, which a change of data flow can do and further gates cannot. The defaults basis adds CABAC, B pictures and several references. In the current design each of those multiplies the number of complete candidates and the cost of counting them, and a CABAC rate cannot be taken by running a writer per candidate at all, because it depends on adaptive context state.

## Target design

```mermaid
flowchart LR
  L[Lookahead: reduced-size pictures, picture types, QP propagation] --> A
  F[Frame store: padded and half-sample planes in a pool] --> A
  A[Analysis per macroblock: SATD-domain costs, table rates] --> R[Exact scoring of at most two finalists]
  R --> E[Final encode: transform, quantization, reconstruction, entropy coding]
  E --> D[Deblocking per row] --> F
```

- **Frame store.** Each reference picture is stored once with a padded border wide enough for the motion range, in a pool reused across pictures. Its three half-sample planes are computed once with the normative six-tap filter, and quarter samples come from the normative averages, so a probe or a prediction reads samples without clamping or interpolating.
- **Macroblock workspace.** Each worker owns fixed-size buffers for the source macroblock, predictions and reconstruction. A candidate is a small record (modes, partitions, vectors, rank, rate), not an owner of samples or coefficients. Dimensions, ranges and admission are checked once at the picture and macroblock boundary; the hot loops work on fixed-size arrays and do not return errors.
- **Rates from tables.** The rate of a candidate comes from tables derived from the specification: motion-vector difference lengths per QP, header lengths, and CAVLC token lengths for coefficient blocks. For CABAC, the rate of a bin comes from a fractional-bit table indexed by its context state, with context states copied per finalist.
- **Two-level decision.** All modes are ranked by SATD plus λ times the table rate, with λ fixed per QP. Skip is tested first. Only candidates within a QP-scaled margin of the best rank, at most two, are reconstructed and scored by squared error plus exact rate. Coefficient-level refinement runs on the winner only.
- **Motion search.** Predictors are the median, the neighbours, the co-located vector, zero and the best vector of the enclosing partition. Integer search is a hexagon pattern scored by a kernel that compares one source block with four candidates per call. Fractional refinement reads the half-sample planes and is scored by SATD. 16x8 and 8x16 are searched directly, and 8x8 only when 16x16 leaves residual energy above a bound.
- **Entropy coding.** CAVLC and, in the second phase, CABAC (clause 9.3) write the final macroblock once.
- **Lookahead and rate control** (second phase). Reduced-size pictures give inter and intra cost estimates that choose picture types (B pictures, scene cuts) and propagate QP offsets to referenced areas, following published descriptions of macroblock-tree rate control.
- **Threads.** Rows run as a wavefront, as now. In the second phase, pictures also overlap: a row of a picture may start once its references are reconstructed and filtered a fixed number of rows below it. The vertical motion range is limited by that fixed lag, not by the thread count, so output does not depend on the thread count.

### What is kept

- Public API: `Settings`, `Encoder`, `Limits` and the admission rules (Annex A limits, the 3,200-bit macroblock limit, the motion-vector limit for consecutive macroblocks).
- The bit writer (`bits.rs`), CAVLC tables and residual writer (`cavlc.rs`, `vlc.rs`), and the parameter-set and slice syntax, extended for new profiles.
- Quantizer tables, the dead-zone offsets and the coefficient-level refinement (`transform.rs`, `levels.rs`), moved onto the workspace.
- The AVX2 kernels of the encoder's private `simd` module (SAD, SATD, forward and inverse transforms, quantization, and the fused inverse transform and add), and the shared kernels it dispatches to: deblocking, intra prediction, luma and chroma motion compensation.
- The row scheduler (`wavefront.rs`) and its failure and rollback semantics.
- Verification: the identity scripts, oracle decoding, the scalar build and the differential tests of each kernel.

The candidate values (`Tile`, `Candidate` and the `Decision` methods built on them), per-probe interpolation, the unpadded `FramePlane` and per-picture allocation are replaced.

## Steps

Each step is one pull request. A step's ceiling is counted before it is built (delete the work it removes and count instructions), and a step whose ceiling is below about 2% is not built. A step whose output is identical must reproduce main's stream and reconstruction in both identity sets, in scalar and dispatched builds and at one and four workers. A step that changes output must keep every input and plane within +0.5% BD-rate of main, and every step from step 2 on reports the step 1 harness beside main. Every step decodes all outputs with the pinned FFmpeg and matches the reconstruction; steps that add syntax also decode with the JM reference decoder and the CoreAV decoder. Estimates below are shares of current encoder instructions on A to E; they overlap and do not add.

### Phase 1: new core

| Step | Change | Output | Expected speed | Expected BD-rate |
|---|---|---|---|---|
| 1 | Reference harness in the repository ([Running the reference](#running-the-reference)): native, x264 matched, medium and medium with PSNR tuning, one and default threads, BD-rate, instruction counts and function reports for any commit, beside an optional baseline | None | None | None |
| 2 | Frame store: padded integer planes in a pool; probes and predictions clamp only the origin of each window, then read its samples without per-sample clamping or copying | Identical | Measured: 2.9 to 5.0% on every cell | None |
| 3 | Macroblock workspace: per-worker candidate slots coded in place, refinement in place | Identical | Measured: 6.4 to 14.2% on every cell (mean 9.8%) | None |
| 4 | Rates from tables: CAVLC token, header and vector lengths without running the writer; test builds assert that the table rate equals the writer's count for every candidate | Identical | Measured: 6.8 to 10.0% on every cell (mean 8.2%) | None |
| 5 | Two-level decision: SATD and table-rate ranking for every mode, at most two exact finalists, refinement on the winner | Changes | Measured ceiling: 8.5% (one exact finalist); not built, see below | Every measured variant exceeds +0.5% on some plane |
| 6 | Motion search: wider predictor set, direct 16x8 and 8x16 search, four-candidate SAD kernel, SATD refinement on the padded integer planes (half-sample planes come in step 7) | Changes | Measured: +3.4% on average (−2.5 to −1.6% on B, +4.8 to +8.8% on D and E); see below | Measured: D −3.6 / −4.0 / −3.3%, E −5.0 / −4.6 / −4.5%, A −0.5 / −0.4 / −0.2%, C −1.1 / −1.2 / −1.1%, B unchanged |
| 7 | Remaining vector kernels: four-candidate SAD, 8x8 Hadamard, half-sample planes with a fused average and SAD, deblocking rows; NEON twins under the encoder kernel policy | Identical | Measured for the half-sample planes and both SAD kernels: −2.4% on average (−7.0 to −8.2% on D and E, +2.6 to +5.5% on A and B); for deblocking rows: 0.987 of main's wall time at one thread and 0.975 at default threads; see below | None |
| 8 | Half-sample planes, deblocking and final entropy coding of finished rows on workers instead of the caller | Identical | Measured for the half-sample planes: 0.969 of main's default-thread wall time (0.955 to 0.984), one thread unchanged; see below | None |

Step 2 was first built with the three half-sample planes as well. It produced the same bytes, but reading the planes through the current checked code (a plane lookup, then an average and a SAD per row) cost nearly as much as the vector interpolation it replaced, and filtering the planes for every reference picture cost 4% of instructions on A. Instructions fell 4 to 5% on D and E and rose 1.4 to 2.4% on A and B, and wall time rose 2% on average. The half-sample planes therefore move to step 7, where a fused average-and-SAD kernel makes a plane read cheaper than an interpolation.

Step 3 keeps two candidate slots per worker and swaps their roles when a trial wins, so candidates are coded in place instead of being moved. On A to E, `memcpy` fell from 6.7 to 14.5% of instructions to 2.4 to 8.7%. A later change removed both. The chosen macroblock now lives in heap storage that the worker hands to the picture's table, and its slot takes a spare kept from the previous picture, so publishing moves a pointer. Motion plans are refined in place and evaluated by reference. `memcpy` fell to 1.5 to 4.4%, instructions by 1.6 to 5.2% and wall time to 0.967 of main at one thread and 0.968 at default threads. The copy chain had cost more wall time than its instruction share suggested: publishing each decision two extra times added 1.1 to 11.4% instructions and 1.055 of main's wall time at one thread. The checked plumbing was left as it is: rewriting the squared-error sum, the probe-row loop or the probed-vector lookup changed instructions by +3.4%, +0.4% and −0.4% on a synthetic sequence, which is no gain.

Step 4 walks the macroblock syntax once for two sinks: the bit writer, and a rate that adds code lengths. The rate takes the CAVLC token, total-zeros and run lengths from the specification's tables, level lengths and Exp-Golomb lengths in closed form, and the costs of all 27 coefficient blocks once per candidate, so the coded block pattern comes from those costs instead of a second scan of the levels. Refinement reuses the same block costs. On A to E, the functions that count and write residual and header bits fell from 8.3 to 19.1% of instructions to 4.8 to 12.3%. What remains is the per-coefficient walk of nonzero blocks and the final write of each row (3.4 to 5.0% including its own syntax walk). A 16-lane zero test and a masked zero test were measured on a synthetic sequence and changed instructions by +1.8% and +0.1%, so the 15-lane test stays.

Step 5 was measured against main after step 4 and is not built. Its estimate was counted before steps 3 and 4 made exact scoring cheap; on the later main, scoring one exact finalist per macroblock removes 8.5% of instructions on average (18.0% on E-22, while C-22 rises 0.7%). Each variant below was run once through the reference workflow beside main. Instructions are the mean change over the ten cells; BD-rate is the worst input for each plane, against main.

| Variant | Instructions | Wall time, one thread | Worst Y | Worst U | Worst V |
|---|---:|---:|---|---|---|
| All modes ranked by SATD and table rate, one exact finalist | −8.5% | 0.904 | +5.08% (E) | +2.95% (E) | +3.64% (A) |
| All modes ranked, two finalists within 64 times the QP's rate weight of the best | −5.5% | 0.939 | +2.83% (E) | +2.35% (E) | +3.19% (A) |
| All modes ranked, always two finalists | +0.1% | 0.996 | +0.51% (D) | +1.27% (A) | +2.33% (C) |
| Main, with the exact P intra candidate dropped when its SATD rank exceeds the best inter rank | −3.9% | 0.957 | +0.58% (E) | +0.90% (E) | +2.41% (A) |
| As above, with four exact IDR luma and chroma pairs instead of six | −4.5% | 0.946 | +0.70% (E) | +1.42% (A) | +3.74% (A) |

The ranking itself costs instructions: scoring every ranked proposal exactly took 5.4% more than main, because each inter proposal adds a chroma prediction and SATD, and every intra proposal is coded and scored. Replacing the exact coded trial at the skip vector by a count of nonzero blocks added 4.8% more, because the split search then runs on macroblocks the exact trial had marked settled. SATD ranking misjudges intra against inter, and chroma is the first plane to show it. The chroma BD-rate of C moves by 2 to 4 points in either direction with any change in chroma mode choice, even when every proposal is scored exactly. Dropping uncompetitive P intra candidates (the fourth row) is the cheapest saving measured and may be combined with a later step whose compression gain covers its cost.

Step 6 searches 16x8 and 8x16 directly when the 16x16 rank exceeds the split bound. Each of their partitions starts from the usual predictors and the 16x16 vector and is refined by the integer square and the half and quarter steps, without the hexagon. The 8x8 search that follows runs the hexagon and also starts from the vectors of the 16x16, 16x8 and 8x16 partitions that cover each 8x8 block. Plans are ordered by their luma SATD plus the QP's rate weight times their table bits, and the two best, besides the coded trial at the skip vector, are scored exactly. Each list of probes is filtered once, its sums of absolute differences are taken four candidates per kernel call (integer candidates read the padded plane, fractional ones four predicted tiles), and the probes are then admitted in list order against the same cut-off as before. With the probed vectors looked up through a hashed index instead of a scan, that part alone leaves the output unchanged and removes 3.0% of instructions (4.2 to 4.6% on D and E).

| Variant | Instructions | Wall time, one thread | Worst Y | Worst U | Worst V |
|---|---:|---:|---|---|---|
| Built: 16x8 and 8x16 refined, 8x8 searched, two exact finalists | +3.4% | 1.036 | 0.00% (B) | 0.00% (B) | 0.00% (B) |
| 16x8 and 8x16 searched with the hexagon, every plan exact, main's SAD loop | +21.1% | 1.216 | 0.00% (B) | +0.10% (A) | +0.88% (A) |
| 16x8 and 8x16 searched for every macroblock, every plan exact, main's SAD loop | +48.7% | 1.471 | +0.00% (B) | +0.00% (B) | +0.04% (A) |
| As built, with 8x8 refined instead of searched, before the probe loop was tightened (built step then +4.4%) | +2.9% | 1.034 | 0.00% (B) | 0.00% (B) | +1.62% (A) |
| As built, with 16x8 and 8x16 refined to half samples only | +1.6% | 1.025 | 0.00% (B) | 0.00% (B) | 0.00% (B) |
| As built, with the P intra candidate dropped when its SATD rank exceeds the best inter rank | −0.5% | 0.988 | 0.00% (B) | 0.00% (B) | +1.15% (A) |

The two variants that score every plan exactly gain D −3.9 and −5.9% and E −5.3 and −6.7% (Y), against −3.6 and −5.0% as built; without the four-candidate kernel and index they cost +21.1 and +48.7%. Refining 16x8 and 8x16 to half samples only halves the built step's gain on D and E (−1.9 and −2.4% Y). Fractional refinement now limits the step: each fractional probe still interpolates its window, and interpolation is 13.7% of instructions on E-28, which step 7's half-sample planes address.

Step 7 stores the three half-sample planes b, h and j with each reference picture, computed once per picture with the six-tap filter on 16 by 16 tiles over the picture and an 8-sample margin, the rest of the border replicated. Every luma sample a vector reaches is then one plane sample or the rounded average of two (Equations 8-250 to 8-261), so probes, the SATD rescoring and exact candidate prediction read planes instead of interpolating windows. Integer and half-sample probes take the four-candidate SAD directly on the planes; quarter-sample probes take a second kernel that averages two plane rows and sums absolute differences in one pass. Both kernels are compiled once per width, which removed a width test from every row. No reference picture is built when the next picture is an IDR picture or the frame limit is reached. Output is unchanged: streams and reconstructions equal main in all 40 reference cells, at one and default threads.

Counted on main before building, interpolation was 6.4% (A-28), 13.6% (D-28) and 15.4% (E-28) of instructions inclusive, of which probes and rescoring made 3.2, 10.3 and 12.1%; building the planes alone cost +0.9 to +6.7% (+5 to +7% on A and B). As built, against main:

| Cell | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Instructions | +2.6% | +2.8% | +4.0% | +5.5% | −4.6% | −3.2% | −7.5% | −7.0% | −7.7% | −8.2% |
| Wall time, one thread | 1.044 | 1.025 | 1.049 | 1.063 | 0.982 | 0.989 | 0.955 | 0.956 | 0.947 | 0.941 |
| Wall time, default threads | 1.053 | 1.051 | 1.078 | 1.076 | 0.998 | 1.023 | 0.958 | 0.972 | 0.950 | 0.949 |

The mean wall ratio is 0.995 at one thread and 1.011 at default threads. Building the planes costs about 3.5% of instructions on A and 4.5% on B, where few probes are fractional, and it runs between pictures, which costs more at default threads. A first build that looked each candidate up through a general plane accessor and summed averaged rows with a width test per row measured +3.6%; with the planes filtered row by row in portable code instead of on tiles with the dispatched interpolation kernel, the same build measured +8.6%. Filtering the planes on workers as rows finish belongs to step 8.

Step 8 writes each reference picture while its picture is coded. The next picture's reference store is taken before coding starts, and the worker that deblocks a row copies the rows that are now final into the padded integer plane, then filters every 16-row band of b, h and j whose source rows are all copied. Filtering a horizontal edge changes at most three rows above it, so after `n` macroblock rows are deblocked the first `16n - 3` luma rows (`8n - 3` chroma rows) are final; the band whose 16 rows start at picture row `16k - 8` reads rows up to `16k + 10` and is filtered once `16k + 11` rows are copied, and the last band once all are. Each plane is written by the worker that holds that plane's row lock, so no plane is shared, and the picture-level filter and its per-picture threads are gone. At one thread the same work runs after the last row. A failed picture never becomes the reference: the store is installed only when the access unit is accepted.

Counted on main before building, filtering the planes twice (identical output) added +4.4 to +5.8% instructions on A and B and +0.6 to +1.1% on D and E, and cost 1.019 of main's wall time at one thread and 1.034 at default threads, so the filter cost more wall time at default threads than at one. Skipping the filter cannot be measured, because the reconstruction then no longer matches the decoded stream. As built, against main:

| Cell | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Instructions | −0.20% | −0.20% | −0.25% | −0.28% | −0.08% | −0.12% | −0.04% | −0.05% | −0.03% | −0.04% |
| Wall time, one thread | 1.001 | 1.002 | 0.993 | 0.992 | 1.002 | 0.998 | 1.004 | 0.993 | 0.996 | 0.999 |
| Wall time, default threads | 0.970 | 0.960 | 0.967 | 0.960 | 0.962 | 0.955 | 0.977 | 0.984 | 0.982 | 0.975 |

The mean wall ratio is 0.998 at one thread and 0.969 at default threads, close to the whole default-thread cost the doubled filter measured. Streams and reconstructions equal main in all 40 reference cells, at one and default threads. A fused vector kernel for the three planes was estimated at about 30% of the filter's instructions, about 1% on A and B and 0.3% on D and E at one thread, and is not part of this step.

For the deblocking rows of step 7, the edge filters were already the shared vector kernels, and about 90% of the deblocking instructions went to deriving boundary strengths around them: per segment and separately for each plane, 64 derivations and nine neighbour records per macroblock. Each macroblock's luma strengths are now derived once, when its decision is published, from 16-bit block masks of coefficients and of vector differences across each internal and neighbour boundary, with intra overriding both. The masks are packed into the four segment bytes of each edge, and the row filters of all three planes read them; 4:2:0 chroma edges 0 and 4 take luma edges 0 and 2. The derivation covers one list and one reference picture, as phase 1 codes; steps 12 and 13 add reference identity and bi-prediction.

Counted on main before building, filtering every band a second time on a scratch copy (identical output) added +12.1 to +15.0% instructions on A and B and +2.4 to +3.8% on D and E. It cost 1.054 of main's wall time at one thread and 1.035 at default threads. The shared decoder derivation (`Kernels::strengths`), fed converted motion, removed about as many instructions (0.961 of main, against 0.958 as built) but saved no wall time at one thread (1.004 and 0.998 in two runs), while the first mask build measured 0.993: the decoder derivation's branches on the motion cost more there than the instructions it removed. As built, against main:

| Cell | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Instructions | −6.9% | −7.1% | −7.9% | −8.9% | −2.8% | −4.1% | −1.1% | −1.6% | −0.7% | −1.0% |
| Wall time, one thread | 0.983 | 0.975 | 0.977 | 0.971 | 0.991 | 0.988 | 0.994 | 0.995 | 0.997 | 0.996 |
| Wall time, default threads | 0.978 | 0.971 | 0.959 | 0.970 | 0.978 | 0.985 | 0.979 | 0.973 | 0.979 | 0.976 |

The mean wall ratio is 0.987 at one thread and 0.975 at default threads. Streams and reconstructions equal main in all 40 reference cells, at one and default threads. Deblocking is now about 4.4% of instructions on A-28: the row filters 2.5%, about half of it the vector edge kernels, and the strength derivation 1.9%.

If the estimates hold, phase 1 removes 55 to 65% of the encoder's instructions, bringing the instruction ratio to matched x264 from 3.8 to about 1.3 to 1.7 and the time ratio to about 1.0 to 1.6. The matched BD-rate gap of +12.6% (Y) is expected to fall mainly on D and E. These figures include 20 to 30% from step 5, which the measurement above does not support.

### Phase 2: x264 medium's coding tools

| Step | Change | Output | Expected speed | Expected BD-rate |
|---|---|---|---|---|
| 9 | Normative tables (CABAC context initialisation, state transitions and range table; CAVLC tables) move into a crate the decoder and encoder share | None | None | None; built as the first commit of [CABAC final coding](#cabac-final-coding) |
| 10 | CABAC: arithmetic coder, binarisations, fractional-bit rate tables; High profile | Changes | Slower final coding; decisions cost the same through tables | −9 to −14% (published CABAC against CAVLC). Measured for final coding alone: −7.9% Y on average (−5.9 to −12.3%), at 1.028 of main's one-thread wall time. Decision rates then add −0.89% Y, −5.10% U and −3.34% V on average, at 1.087 of main's instructions; see below |
| 11 | 8x8 transform and Intra 8x8, with adaptive transform size | Changes | Slower analysis per macroblock | −2 to −6% |
| 12 | Up to three reference pictures, sliding-window reference list, per-reference search with pruning | Changes | Slower motion search | −2 to −8% on real motion |
| 13 | Lookahead with B pictures: adaptive placement of up to three, spatial direct and bi-prediction, picture reordering | Changes | Faster on low motion, where B macroblocks are mostly skip or direct | −10 to −25% |
| 14 | Lookahead QP propagation, CRF on top of it, weighted P prediction | Changes | Small | −3 to −10% |
| 15 | Rate-distortion quantization for CABAC on the final macroblock | Changes | Slower final coding | −2 to −5% |
| 16 | Overlapping pictures with a fixed row lag | Identical across thread counts | Default threads: needed above four threads | None |

The ranges are typical published gains for each tool on its own; they overlap and are measured, not assumed. Compounded on the current +96% (Y) against x264 medium with PSNR tuning, they would leave about −7% to +46% before any phase 1 gain; because the gains overlap, the result is likely nearer the upper end. Phase 1 comes first because each phase 2 tool multiplies the analysis that phase 1 makes cheap; phase 2 then starts without waiting for parity at the matched settings.

### CABAC final coding

Step 9 changes neither output nor speed, so it is built as the first commit of the first part of step 10: CABAC as the final entropy coder, with decisions unchanged.

- `crates/coreav-tables-h264` holds the generated tables of clauses 9.2 and 9.3: the CAVLC codes, the CABAC context initialisation values, rangeTabLPS, the state transitions and the block-category offsets. The decoder uses it as its `tables` module; the encoder derives its packed CAVLC tables from it at compile time. `crates/coreav-tables-h264/tools/gen_tables.py` writes it from the specification.
- The SPS signals the Main profile (`profile_idc = 77`, `constraint_set1_flag = 1`) at level 5.1. Picture parameter set 0 selects CABAC and set 1 CAVLC; nothing else differs. The 8x8 transform later raised the profile to High and added two sets (see "8x8 transform of inter macroblocks"). An IDR access unit carries the SPS, both picture parameter sets and the slice; another access unit carries the SPS, the set its slice uses and the slice, so a writer that keeps only the parameter sets of IDR access units, as the transcode path does, still has both.
- This part leaves mode decisions on their CAVLC table rates; [CABAC decision rates](#cabac-decision-rates) replaces them. The chosen macroblocks are coded with the arithmetic coder of clause 9.3.4, row by row as rows finish, with `cabac_init_idc = 0` in P slices. The High profile comes with the [8x8 transform](#8x8-transform-of-inter-macroblocks).
- Clause A.3.1 limits a `macroblock_layer` to 3,200 bits. A CABAC macroblock can exceed it where its CAVLC coding does not; the encoder then codes that whole picture with CAVLC through set 1. A picture whose CAVLC coding exceeds it is refused, as before.
- Clause 7.4.2.10 bounds the bins of a slice by its bytes; `cabac_zero_word` completes a slice that would exceed it.
- `AccessUnit::nals` is a `Vec<Vec<u8>>`, because the number of NALs depends on the picture.
- `scripts/h264_cabac_syntax.py` parses CABAC slice data from the specification for the conformance checks, beside the three decoders they already run.

One reference run beside main ([d5d58bc3](https://github.com/coreav-dev/coreav/commit/d5d58bc39c6e677974f6643539770b0b1edce018)), BD-rate against main per input and plane, percent:

| Input | Y | U | V | Weighted |
|---|---:|---:|---:|---:|
| A | −12.29 | −12.17 | −12.62 | −12.26 |
| B | −5.89 | −5.37 | −5.34 | −5.79 |
| C | −8.26 | −8.15 | −8.18 | −8.24 |
| D | −6.63 | −6.67 | −6.65 | −6.63 |
| E | −6.36 | −6.28 | −6.29 | −6.34 |
| Mean | −7.88 | −7.73 | −7.81 | −7.85 |

Against x264 medium with PSNR tuning, the mean Y BD-rate is now +77.1% at one thread. Instructions rose 0.3% on average (−0.9 to +1.5%, most on D-22 and E-22, which code the most bins). Wall time is 1.028 of main's at one thread (0.995 to 1.063) and 1.039 at default threads (1.006 to 1.096). Wall time rises more than instructions, most on the inputs with the most bins. Streams are identical at one and default threads. In this run the matched x264 arm still coded CAVLC in the Constrained Baseline profile; it now codes CABAC in the Main profile.

### CABAC decision rates

The rest of step 10 ranks every decision by CABAC rates instead of CAVLC table rates: motion search, intra 4x4 and chroma mode ranking, the exact score of each candidate, the intra floor of P macroblocks and level refinement.

- A rate is in 1/256 bit. `RATE` holds the information of the most and least probable symbol for each probability state, and `Contexts` keeps the pair for each context variable beside its state. The macroblock walk that the arithmetic coder runs is generic over a bin sink, so a rate estimate walks the same syntax as the final coding. `adapted_rates_predict_the_bits_the_engine_writes` checks estimates against the coder's output within 1%.
- Each row starts from the slice's initial states. After a macroblock is chosen, only the residual context variables (coded_block_flag onward) adapt to its bins. Adapted macroblock-type, prediction-mode and coded-block-pattern states make the choice that adapted them cheaper again: on A they moved intra pictures from 16x16 to 4x4 prediction in flat areas (its two IDR pictures fell from 1,613 to 245 Intra 16x16 macroblocks at QP 22) and raised Y BD-rate by 0.7 to 5.6%, more the further the states adapted. A row's states depend only on its own decisions, so output is the same at every thread count.
- Candidates are scored with states that do not adapt within the macroblock, so block rates add up and refinement updates the rate of one changed block (`changed_rate`).
- mvd context variables keep their initial states, so `Contexts` tabulates mvd rates once per row and motion search reads them per probe. Significance-map and coeff_abs_level_minus1 rates are tables too, rebuilt after a chosen macroblock only for the residual contexts it adapted.
- A candidate gets no rate when its distortion and one sign bin per nonzero level already cost more than the best candidate less the least rate of its other syntax.
- Scoring counts no CAVLC rates. Clause A.3.1's limit for the CAVLC picture that a CABAC overflow falls back to is checked only for a candidate whose full cost wins: bounded first by groups of blocks, then block by block, and counted exactly only when both bounds pass 3,200 bits or a level may not be coded in CAVLC. The CAVLC counts that coding contexts and deblocking read are taken once for the chosen macroblock.
- `Trials::Every`, the last resort when no shortlisted intra 4x4 pair is admitted, still ranks by CAVLC rate, so its choice fits clause A.3.1's limit in the CAVLC picture that a CABAC overflow falls back to.

One reference run beside main ([df278b79](https://github.com/coreav-dev/coreav/commit/df278b797af3c18645708d26936c91d7a026c48f)), BD-rate against main per input and plane, percent:

| Input | Y | U | V |
|---|---:|---:|---:|
| A | −0.65 | −1.04 | −1.88 |
| B | −0.77 | −5.63 | −7.42 |
| C | −1.31 | −11.45 | −6.52 |
| D | −1.22 | −3.10 | −0.32 |
| E | −0.50 | −4.27 | −0.55 |
| Mean | −0.89 | −5.10 | −3.34 |

The five-input mean on the weighted-PSNR curve is −1.55%. Against x264 medium with PSNR tuning, the mean BD-rate falls from +77.07% to +75.44% (Y) and from +73.39% to +70.52% (weighted). Instructions rise to 1.087 of main's (1.064 to 1.102 per cell), and wall time to 1.083 at one thread (range 1.06 to 1.12) and 1.069 at default threads (1.03 to 1.10). Estimating the coefficient rates of the candidates that are not pruned is the largest added cost.

### B pictures

The first part of step 13 codes one B picture between reference pictures, placed by a quarter-resolution lookahead.

- A B picture is not a reference picture (`nal_ref_idc = 0`). An IDR picture, the picture before an IDR picture and the last picture of a sequence are reference pictures, so no B picture is predicted across an IDR picture. With an IDR interval below three no picture waits, and the sequence keeps `pic_order_cnt_type = 2`.
- Otherwise the SPS signals `pic_order_cnt_type = 0` with a `pic_order_cnt_lsb` of twice the picture's position since its IDR picture (4 bits; 5 since [adaptive B pictures](#adaptive-b-pictures)), `max_num_ref_frames = 2`, and a VUI `bitstream_restriction` with `max_num_reorder_frames = 1` and `max_dec_frame_buffering = 2` (3, 2 and 3 since [reference B pictures](#reference-b-pictures)). A picture is at most 2 × (B pictures + 1) in picture order count from the reference picture before it in decoding order, which a compile-time check keeps below half of `MaxPicOrderCntLsb`.
- Only an IDR access unit carries the SPS and the picture parameter sets. The SPS grew with reordering, and repeating it before every picture cost four bytes a picture once B pictures were on.
- Each picture's luma is averaged over 4x4 blocks, so each macroblock is a 4x4 block of samples. The search starts from the best of the zero vector and the left, above and above-right vectors, searches the square of radius 2 around it, then takes single steps while one is better. A picture waiting as a B picture became a P picture instead when the next picture cost more than 5/4 as much to predict from the last reference picture as from the waiting picture, after adding 4 per macroblock to the second cost; [adaptive B pictures](#adaptive-b-pictures) removed this rule.
- The lookahead's vectors seed motion search, scaled to quarter samples. A P picture uses them in place of the last reference picture's motion. A B picture's list 0 and list 1 searches use them beside the neighbours' and direct vectors.
- A B slice has one reference picture in each list: the reference picture before it and the one after it in output order. It uses spatial direct prediction with `direct_8x8_inference_flag = 1`. Its macroblocks are B_Skip, B_Direct_16x16, one 16x16 partition or two 16x8 or 8x16 partitions, each from list 0, list 1 or both (averaged), or intra. The 16x16 and two-partition candidates are ranked by SATD and header rate, and the finalists, with skip and direct, are scored exactly as P candidates are. [Later](#fewer-candidates-scored-exactly) direct is scored only when its SATD can win.
- A B picture's QP is four above that of the reference pictures around it, at a fixed QP and with CRF.
- Clause A.3.1's MaxMvsPer2Mb counts a skipped or direct macroblock as eight vectors, the most its four quadrants can have.
- `Encoder::encode` returns the access units a picture completes, in decoding order: none while the picture waits, otherwise the reference picture and the B picture before it. `AccessUnit::presentation` is a picture's position in output order, and `Encoder::finish` codes the picture still waiting as a reference picture. A failed call keeps its pictures waiting and changes no sequence state.
- The transcode path already gave reordered H.264 composition offsets in MP4. The sample after a B picture needs an offset of up to twice the widest gap between a B picture and the next picture, and FFmpeg reads offsets above 2^31 − 1 as negative. So when the next picture comes more than 2^30 − 1 ticks after a waiting picture, the waiting picture is coded as a reference picture (a quarter of 2^31 − 1 since [adaptive B pictures](#adaptive-b-pictures)). Matroska output at a constant cadence now requires distinct presentation times instead of times that increase in decoding order.
- `scripts/h264_p_conformance.py` reads each stream's placement and checks it against these rules, and it and `scripts/h264_cabac_syntax.py` parse B slices in CAVLC and CABAC.

Settings were chosen on A to E with the reference inputs, against the encoder with B pictures off. Two B pictures gain more on C and D, but E's luma loses 5.2%. A B QP offset of 2 loses on A and E. Without the lookahead's seeds, B pictures lose on E. B pictures coded at the reference pictures' QP cost about as much as a P picture on E, so their gain there comes from coarser quantization rather than from prediction.

Against main, weighted BD-rate falls on every input: A −7.10%, B −9.38%, C −27.89%, D −7.96% and E −1.30%, a mean of −10.73%. E's luma is the one plane that loses, by 0.44%. Against x264 medium with PSNR tuning, the mean BD-rate falls from +75.44% to +55.10% (Y) and from +70.52% to +50.42% (weighted). Instructions rise to 1.112 of main's, and wall time to 1.050 at one thread (range 0.88 to 1.25) and 1.076 at default threads (0.96 to 1.21). Each picture's lookahead search runs once and is kept for the decisions that follow it.

Step 13 still lacks B pictures used as references, B_8x8, and weighted bi-prediction; [adaptive B pictures](#adaptive-b-pictures) adds runs of up to three.

### B partitions

A B macroblock may code two 16x8 or 8x16 partitions (mb_type 4 to 21), each predicted from list 0, list 1 or both.

- They are searched only when the best 16x16 plan's SATD and rate exceed the bound that opens the P split search (64 × 2^(QP/6)).
- Each partition is searched in both lists from its own predictor, seeded by its neighbours, the 16x16 plans, the direct vector of its quadrant and the lookahead. It then takes list 0, list 1 or both by SATD and vector rate. The partitions are decided in order, so the second partition's predictors see the first's choice.
- A plan whose two partitions repeat one prediction is dropped, because the 16x16 plan codes it more cheaply.
- In motion vector prediction, a partition that does not use the list being predicted is available, with reference index −1 (clause 8.4.1.3.2). It is not treated as an uncoded partition.
- `scripts/h264_cabac_syntax.py` and `scripts/h264_p_conformance.py` read the two-partition types in CABAC and CAVLC.

The partition search is paid for by predicting less while scoring, with output unchanged:

- A direct macroblock whose four quadrants share one motion is predicted as one 16x16 part.
- B_Skip and B_Direct_16x16 share one prediction, as do P_Skip and the P_L0_16x16 with the skip vector.
- The motion search keeps the luma prediction of the vector it returns. The 16x16 and two-partition plans take their list 0 and list 1 SATD and samples from it, so a bi-predicted plan only averages the two.
- The finalists take their plan's luma prediction and vector differences, and only chroma is predicted again.

Against main, weighted BD-rate falls or stays the same on every input: A −0.52%, B 0.00%, C −0.04%, D −0.34% and E −1.24%, a mean of −0.43%. The one plane that loses is C's V, by 0.003%. Against x264 medium with PSNR tuning, the weighted mean is +49.88%. Instructions are 0.957 of main's, and wall time is 0.982 at one thread (range 0.90 to 1.07) and 1.009 at default threads (0.97 to 1.06). E stays about 1.07 of main's wall time: its added cost is the partition search itself. The partitions alone, without the prediction reuse, took 1.040 of main's instructions and 1.034 and 1.037 of its wall time.

Variants measured with the same harness, against main before the level refinement and lookahead speed changes:

| Variant | Weighted BD-rate mean vs main | Wall time, one thread |
|---|---:|---:|
| This design | −0.43% | 1.029 |
| Two-partition search for every coded B macroblock | −0.51% | 1.049 |
| Hexagon search for each partition | −0.45% | 1.036 |
| The best two-partition plan also scored exactly | −0.43% | 1.033 |
| B_8x8 as well, each sub-macroblock direct, list 0, list 1 or both | −0.47% | 1.076 |
| Two B pictures | −1.06% (A +1.93%, E +2.51%) | 1.050 |

B_8x8 adds 0.04% for 4% more wall time and is not built. x264's `b8x8` switch, which [the later count of tools](#subpel-refinement) turns on and off, promises more than that because it also turns on 16x8 and 8x16 in B macroblocks, which this encoder already codes. At an interval of 250, x264 medium codes 16x8 or 8x16 in 0.4%, 0%, 0.3%, 5.5% and 13.5% of B macroblocks on A to E, and 8x8 in 0.3%, 0%, 0.1%, 1.0% and 2.7%. Two B pictures still lose on A and E with partitions, so adaptive placement remains the next lever for them.

### Adaptive B pictures

A run holds up to three B pictures, and how many follows from what the last coded B pictures cost.

- After a group of a reference picture and the B pictures before it, the next run holds up to three B pictures when the group's B pictures averaged less than a tenth of the reference picture's bytes, and one otherwise. A group without B pictures leaves the choice as it was. The encoder's first run holds one. [Little change](#b-runs-while-little-changes) can make a run longer than this.
- Bytes do not depend on the thread count, so neither does the choice. A failed call changes no choice.
- The run no longer ends early from quarter-resolution costs: the comparison of a picture's cost from the last reference picture with its cost from the picture before it is removed, with the search that fed it.
- `pic_order_cnt_lsb` has 5 bits, which keeps consecutive reference pictures, at most 8 apart in picture order count, below half of `MaxPicOrderCntLsb`. `max_num_reorder_frames` stays 1: B pictures are not reference pictures, so only the reference picture after them is decoded early.
- The transcode path's widest gap between a waiting B picture and the next picture becomes a quarter of `i32::MAX`, because the reference picture after three B pictures needs a composition offset of up to four such gaps.

Variants measured on A to E with the reference inputs, weighted BD-rate against main per input, percent:

| Variant | A | B | C | D | E | Mean | Worst plane |
|---|---:|---:|---:|---:|---:|---:|---:|
| Two B pictures, current run end | +2.47 | −0.02 | −5.75 | −3.64 | +3.76 | −0.64 | E Y +4.11 |
| Three B pictures, current run end | −0.22 | +0.08 | −6.44 | −4.45 | +4.48 | −1.31 | E Y +5.05 |
| Two B pictures, run end at 3/2 | −0.70 | −0.02 | −6.83 | −4.38 | +5.00 | −1.39 | E Y +5.35 |
| Up to three, below a tenth, run end at 5/4 | −1.47 | +0.07 | −5.51 | −2.18 | +0.01 | −1.82 | B Y +0.07 |
| Up to three, below a tenth, run end at 2/1 | −2.00 | +0.07 | −7.92 | −3.10 | +0.01 | −2.59 | B Y +0.07 |
| This design: up to three, below a tenth, no run end | −2.17 | +0.07 | −7.73 | −4.10 | +0.01 | −2.78 | B Y +0.07 |
| Up to two, below a tenth, run end at 2/1 | +0.13 | 0.00 | −7.30 | −3.11 | 0.00 | −2.06 | A U +0.28 |
| Up to three, below 0.15, run end at 2/1 | −2.03 | +0.07 | −10.01 | −4.04 | +2.14 | −2.77 | E Y +2.25 |

E's B pictures cost 17 to 30% of a P picture's bytes, and every fixed count above one loses on it; C's and D's cost 4 to 20%, and they gain most from three. Thresholds of 0.08 to 0.12 give −2.44 to −2.84%; 0.15 loses on E. B's +0.07% is the fifth bit of `pic_order_cnt_lsb`.

One reference run beside main ([eca811da](https://github.com/coreav-dev/coreav/commit/eca811da729cec076f39f161c8ebf14d9a3d380e)), BD-rate against main per input and plane, percent:

| Input | Y | U | V | Weighted |
|---|---:|---:|---:|---:|
| A | −2.13 | −2.62 | −3.94 | −2.17 |
| B | +0.07 | +0.05 | +0.06 | +0.07 |
| C | −6.79 | −11.75 | −11.11 | −7.73 |
| D | −3.52 | −7.14 | −6.23 | −4.10 |
| E | +0.01 | +0.01 | +0.01 | +0.01 |
| Mean | −2.47 | −4.29 | −4.24 | −2.78 |

Against x264 medium with PSNR tuning, the weighted mean falls from +49.88% to +45.49% (Y +50.31%). Instructions are 0.984 of main's (0.948 to 1.002 per cell; D and C-28 fall most, from the removed search and cheaper B pictures). Wall time is 0.993 at one thread (0.96 to 1.02) and 1.007 at default threads (0.97 to 1.08); a second run gave 0.989 and 1.009. A's default-thread cells are 1.05 to 1.10 in both runs while its instructions and one-thread time are unchanged, so its loss is in how its pictures, now 34 of 60 coded as B pictures, spread across workers. The B pictures of a run depend only on the two reference pictures around it, so coding them at the same time is the next lever for default threads ([Concurrent B pictures](#concurrent-b-pictures)).

### Concurrent B pictures

The B pictures of a run are coded at the same time, because each depends only on the two reference pictures around it.

- One set of workers takes rows from the run's pictures in turn: the first row of each picture, then the second row of each, and so on. A row still waits only for the rows above it in its own picture, so a row of one picture runs while another picture's row waits on its dependency, and the end of one picture overlaps the start of the next.
- The caller codes the rows of every picture in that order, and each picture keeps its own entropy coder, reconstruction planes and decisions. Streams and reconstructions do not depend on the worker count. The decision tables of all the run's pictures are reserved before any picture is coded, and a refused reservation fails the run with an allocation error and no output. After that, the earliest picture in output order that fails decides the error, through every stage from the search seeds to the byte limits, as when the pictures were coded one after another.
- With one worker the pictures are coded one after another, as before, so that each picture's decisions are recycled before the next starts.
- The number of motion vectors of the last macroblock of one picture no longer carries into the first macroblock of the next. A macroblock at either end of a row already counts its neighbour as eight vectors, so the selected last macroblock of a picture has at most eight and the carried count never changed a decision.
- A run of three B pictures keeps three pictures' decisions and reconstruction planes at once, about 38 MB of decisions per picture at 1920x1080, and the encoder keeps up to four sets of spare planes between runs instead of one. At 1920x1080 with runs of three B pictures, peak resident memory rises from about 120 MB to about 225 MB with several workers and from 117 MB to 133 MB with one; with one B picture per run it is unchanged.

Counted on main before building, with a timer around each stage, on one GitHub Actions host (AMD EPYC 9V74, four logical CPUs): at default threads B pictures took 26 to 44% of the wall time and sped up less than P pictures over one thread (A 1.57 against 1.77, C 1.44 to 1.70 against 1.96 to 2.14, E 2.27 to 2.38 against 2.43 to 2.46). B and E hold one B picture per run, so only A, C and D can gain.

Two A/B runs against main, interleaved calls, medians of nine per arm, ratio of the driver's own encode interval (process start and file writes excluded):

| Run | Threads | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 | Geometric mean |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | default | 0.921 | 0.931 | 1.001 | 0.983 | 0.945 | 0.893 | 0.968 | 0.960 | 1.007 | 1.010 | 0.961 |
| 2 | default | 0.916 | 0.925 | 0.999 | 1.000 | 0.923 | 0.861 | 0.957 | 0.938 | 0.993 | 0.999 | 0.950 |
| 2 | one | 0.953 | 0.953 | 1.009 | 1.014 | 0.997 | 0.972 | 0.990 | 0.970 | 0.999 | 0.996 | 0.985 |

The first run coded a run's B pictures together at one worker too, which cost C 1.04 to 1.05 at one thread; the second run is the shipped design. Streams and reconstructions equal main in every call, at one and default threads.

### Reference B pictures

The middle B picture of a run of three is a reference picture, coded right after the reference picture that ends the run, and each outer B picture is predicted from it and from the reference picture on its other side.

- Decoding order in a run of three is the reference picture after the run, the middle B picture, then the B pictures before and after it. The middle B picture has `nal_ref_idc` 2 and sliding-window marking, and predicts from the reference pictures around the run. The first outer B picture predicts from the reference picture before the run in list 0 and the middle B picture in list 1, the second from the middle B picture and the reference picture after the run. Each list keeps one entry, and the default B list order (clause 8.2.4.2.3) already puts these pictures first, so B slices carry no list modification.
- Runs of one or two B pictures are unchanged: none of their B pictures is a reference picture.
- The SPS signals `max_num_ref_frames = 3` and a VUI `max_num_reorder_frames = 2` and `max_dec_frame_buffering = 3`: the outer B pictures follow both the middle B picture and the reference picture after the run in decoding order.
- The P picture after such a run would find the middle B picture first in list 0, because it has the highest `frame_num`. Its slice header modifies list 0 to start with the reference picture before it (`abs_diff_pic_num_minus1 = 1`, clause 8.2.4.3.1) and marks the middle B picture unused for reference with memory management operation 1 (clause 8.2.5.4.1), so the buffer again holds the last reference pictures and the next run's middle B picture does not slide the reference picture before that run out. The middle B picture takes the next `frame_num` after the reference picture after the run, and the outer B pictures the one after it.
- A picture is now at most 3 × (B pictures + 1) from the reference picture before it in decoding order, the reference picture after a run from the middle B picture of the run before, so 5 bits of `pic_order_cnt_lsb` still suffice; the compile-time check states the new bound.
- In spatial direct prediction, a co-located block of the middle B picture that predicts only from list 1 is still or moving by its list 1 vector (clause 8.4.1.2.1).
- The quarter-resolution seeds of each outer B picture are searched against the middle B picture in the list that uses it.
- QP offsets from the reference pictures around the run are 5 for the middle B picture and 6 for the outer ones; a B picture outside a run of three keeps 4.
- The run-length choice reads the bytes of the non-reference B pictures of a group only: the middle B picture is coded finer and would otherwise turn runs of three into runs of one.
- The middle B picture is coded alone; the outer two are then coded together, as in [Concurrent B pictures](#concurrent-b-pictures). An error in the middle B picture ends the group before the outer ones are coded; errors among the outer ones follow output order. One more reference store, the padded planes and half-sample planes of one picture, is kept.
- The transcode path's widest gap between a waiting B picture and the next picture becomes a fifth of `i32::MAX`: decode times shift back by two pictures, so the reference picture after three B pictures needs a composition offset of up to five such gaps.
- `scripts/h264_p_conformance.py` reads the reference B pictures, their decoding order, the release in the next P picture and the new SPS fields, and checks each picture's QP offset. A generated 32x32 cell of 19 pictures selects runs of three, and the run fails unless some generated cell has a reference B picture, so JM and FFmpeg decode them on every run.

Variants measured with the lab harness on A to E, weighted BD-rate against main per input, percent (the worst plane is the plane that loses most over all inputs):

| Middle QP offset | Outer QP offset | Run length reads | A | B | C | D | E | Mean | Worst plane |
|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| 2 | 4 | every B picture | +0.26 | 0.00 | −3.09 | +0.52 | 0.00 | −0.46 | D U +1.81 |
| 2 | 5 | non-reference B pictures | +0.07 | 0.00 | −5.92 | −0.34 | 0.00 | −1.24 | A U +0.13 |
| 3 | 5 | non-reference B pictures | −0.17 | 0.00 | −6.75 | −1.35 | 0.00 | −1.65 | none |
| 4 | 6 | every B picture | −0.63 | 0.00 | −6.14 | −1.27 | 0.00 | −1.61 | none |
| 4 | 6 | non-reference B pictures | −0.63 | 0.00 | −7.35 | −2.16 | 0.00 | −2.03 | none |
| 4 | 7 | non-reference B pictures | −0.82 | 0.00 | −7.46 | −2.08 | 0.00 | −2.07 | none |
| 4 | 8 | non-reference B pictures | −0.82 | 0.00 | −7.29 | +0.43 | 0.00 | −1.54 | D Y +2.28 |
| 5 | 6 | non-reference B pictures | −0.79 | 0.00 | −7.41 | −2.41 | 0.00 | −2.12 | none |
| 5 | 7 | non-reference B pictures | −0.98 | 0.00 | −7.56 | −2.13 | 0.00 | −2.13 | none |
| 6 | 8 | non-reference B pictures | −1.17 | 0.00 | −7.41 | +0.62 | 0.00 | −1.59 | D Y +2.89 |

Offsets 5 and 6 sit in the flat part, one step from where D loses. B and E keep runs of one, so they do not change. A lower run-length threshold (B pictures below a sixth to an eighth of the reference picture's bytes) gains more on C and D but loses 1.7 to 3.2% on E. Forcing runs of three everywhere loses on E with or without reference B pictures (+9.74% without, +4.98% with).

One reference run beside main, BD-rate against main per input and plane, percent:

| Input | Y | U | V | Weighted |
|---|---:|---:|---:|---:|
| A | −0.76 | −1.13 | −1.22 | −0.79 |
| B | 0.00 | 0.00 | 0.00 | 0.00 |
| C | −7.28 | −7.89 | −7.89 | −7.41 |
| D | −1.60 | −6.12 | −5.81 | −2.41 |
| E | 0.00 | 0.00 | 0.00 | 0.00 |
| Mean | −1.93 | −3.03 | −2.98 | −2.12 |

Against x264 medium with PSNR tuning, the weighted mean is +42.37% (Y +47.20%), from +45.49% in the run for [adaptive B pictures](#adaptive-b-pictures). Instructions are 0.969 of main's, and wall time is 0.977 at one thread (0.89 to 1.02) and 0.991 at default threads (0.94 to 1.01): the outer B pictures, coded coarser, carry fewer coefficients, which outweighs coding the middle B picture alone.

### Subpel refinement

The subpel stage of each motion search now scores the eight positions around its centre, diagonals included, at the half-sample step and then at the quarter-sample step, and repeats a step once from a better position before the next step. Before, it scored only the four positions in line with the centre, once per step, and skipped the quarter-sample step when the integer match was already close. A motion that is half a sample off in both directions was therefore reachable only through an intermediate position that had to score better first.

- The search scores at most 32 subpel positions instead of 8. A search keeps up to 144 scored positions, sized from its starts, the hexagon rounds and the subpel rounds.
- The vectors rescored with SATD and the finalists are unchanged.
- Only decisions change; the syntax and every bound are as before.

Ceiling counted first. The remaining tools of x264 medium were ranked by black-box x264 runs on A to E: each tool was changed in x264 medium with PSNR tuning (taken out when medium uses it, added when it does not), or switched on in an x264 configuration limited to the native encoder's tools (one reference, no 8x8 transform, no weighted prediction, no B_8x8, spatial direct, no macroblock tree, no trellis). Both arms used an IDR picture every 32 pictures, like the native encoder in the reference. The share of bits each tool saves at equal weighted PSNR, in percent: the BD-rate of the arm without the tool against the arm with it where the tool is taken out, and the sign-flipped BD-rate of the arm with it against the arm without it where the tool is added:

| Tool | Changed in x264 medium | Added to the limited configuration |
|---|---:|---:|
| Macroblock-tree QP propagation | 12.38 | 10.49 |
| Trellis quantization | 3.44 | 4.01 |
| RD refinement (subme 9 against 7), added to medium | 1.21 | 2.44 |
| Three reference pictures | 1.74 | 1.99 |
| 8x8 transform and Intra 8x8 | 0.59 | 1.70 |
| B_8x8 | 0.89 | 0.81 |
| Weighted P prediction | 0.30 | 0.85 |
| Uneven multi-hexagon search instead of hexagon, added to medium | 0.89 | 0.68 |

Measured against the native encoder, the comparison with x264's limited configuration points at the native search and decisions on real motion, though it does not establish how much of the remaining gap they explain. With constant QP and native-like tools, x264 needs 8.7% (A), 2.6% (C), 14.9% (D) and 11.3% (E) fewer bits than the native encoder, and 3.9% more on B, while x264's own search settings move it little (diamond against hexagon +0.26%, a search range of 8 against 16 −0.03%). The native level refinement already covers most of trellis quantization: switching it off costs 2.88%, and refining every coefficient instead of the last two gains only 0.84%. A macroblock-tree prototype with per-macroblock QP from quarter-resolution and full-resolution costs reached at most −1.1% weighted, with A's V plane losing 9 to 48%.

Variants measured with the lab harness, weighted BD-rate against main per input, percent:

| Subpel positions | Rounds per step | Quarter-sample step | Rescored vectors | A | B | C | D | E | Mean | Worst plane |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---|
| 4 | 1 | always | 2 | −0.15 | −0.02 | −0.05 | −0.19 | −0.25 | −0.13 | E U +0.06 |
| 8 | 1 | when not close | 2 | −0.11 | 0.00 | −2.47 | −2.38 | −3.80 | −1.75 | A U +0.11 |
| 4 | 2 | when not close | 2 | −0.17 | 0.00 | −2.29 | −2.67 | −3.15 | −1.65 | A U +0.05 |
| 8 | 2 | when not close | 2 | −0.40 | 0.00 | −2.45 | −2.88 | −4.65 | −2.08 | none |
| 8 | 2 | always | 2 | −0.47 | −0.02 | −2.41 | −3.50 | −4.91 | −2.26 | B V +0.04 |
| 8 | 3 | always | 2 | −0.50 | −0.02 | −2.51 | −3.52 | −5.23 | −2.35 | B V +0.04 |
| 8 | 2 | always | 4 | −0.67 | −0.02 | −2.76 | −3.68 | −5.51 | −2.53 | B V +0.04 |

The shipped variant is the fifth row; a third round and two more rescored vectors add 0.1 to 0.3 points for more scoring. Searching 16x8, 8x16 and 8x8 partitions for every macroblock adds another 0.44 points at about 15% more encoding time.

One reference run beside main, BD-rate against main per input and plane, percent:

| Input | Y | U | V | Weighted |
|---|---:|---:|---:|---:|
| A | −0.53 | −0.16 | −1.56 | −0.47 |
| B | −0.02 | +0.02 | +0.04 | −0.02 |
| C | −2.53 | −1.66 | −2.23 | −2.41 |
| D | −3.55 | −3.07 | −3.55 | −3.50 |
| E | −5.11 | −3.76 | −3.98 | −4.91 |
| Mean | −2.35 | −1.73 | −2.26 | −2.26 |

Against x264 medium with PSNR tuning, the weighted mean is +39.36% (Y +43.93%), from +42.37% in the run for [reference B pictures](#reference-b-pictures). Instructions are 1.077 of main's, and wall time is 1.067 at one thread (0.98 to 1.14) and 1.061 at default threads (1.01 to 1.12). Streams decode to their reconstructions in the pinned FFmpeg and are identical at one and default threads.

### Level refinement speed

Level refinement of the winning candidate was 6.1 to 19.8% of instructions inclusive (E-22 the most), counted on main with its parts split into separate functions. It now repeats less of the work that does not depend on the level a trial tries:

- The winner's scored rate is kept instead of walking the macroblock again, and a block is rated only when a trial on it needs the rate.
- A block is transformed only when it has a coefficient to refine, and once for its DC sum and its AC levels.
- Squared error is summed only over the blocks a trial wrote, with fixed-size rows. In intra 4x4, a later block is predicted again only when a block it reads from was rewritten.
- The DC coefficient adds to every value of the inverse transform without a shift (clause 8.5.12.2). A luma or chroma DC trial, and each later block of an intra 4x4 trial, keeps its AC levels, so their residuals are transformed once and added with each trial's DC. A block whose coefficient magnitudes sum to more than 32,735 could leave the transform's range and reconstructs as before.
- The zero and range tests of a whole block, which every reconstruction runs, no longer branch per coefficient.

Ending a trial before reconstruction when its rate alone could not win was also counted: the bound never held in the ten cells, so it is not built. One reference run beside main with B pictures ([ee9f7df2](https://github.com/coreav-dev/coreav/commit/ee9f7df227716d94b270da75bc629c3c205e7edc)):

| Cell | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Instructions | −3.9% | −3.9% | −3.4% | −2.9% | −5.5% | −4.3% | −6.8% | −6.3% | −7.3% | −6.5% |
| Wall time, one thread | 0.981 | 0.964 | 0.984 | 0.975 | 0.961 | 0.969 | 0.960 | 0.963 | 0.958 | 0.953 |
| Wall time, default threads | 0.975 | 0.989 | 0.985 | 0.987 | 0.973 | 0.982 | 0.958 | 0.953 | 0.954 | 0.961 |

The mean wall ratio is 0.967 at one thread and 0.972 at default threads. Streams and reconstructions equal main in all 40 reference cells, at one and default threads. Refinement is now 5.0% of instructions on A-22 (7.4% on main) and 14.8% on E-22 (18.4%). Before B pictures, the same change measured −4.7 to −7.2% instructions per cell. Most of what remains is the trials themselves: the rate of each changed block, the reconstruction of one block and the bookkeeping around them.

Each step runs the step 1 harness two or three times (about 35 minutes each on Actions). The open speed pull request that bundles a fused reconstruction kernel, dispatched intra prediction and a settled-split bound touches the same files as steps 2 and 3; it lands first, and step 2 starts from it.

### Search and candidate bookkeeping

Motion search kept every vector it had scored in a table, looked each new one up, and ranked the best four and the best whole-sample vector. It now keeps only what is read afterwards: the best two vectors, the predictor and the best whole-sample vector. Search patterns are fixed lists of points, and after a move a second list holds the points of the pattern that the last ring did not score. A vector scored twice ranks the same, so the table is not needed. Tests keep the table as the reference and compare both searches.

- In an I picture's decision, and in the fallback of the other types, a pair of a luma and a chroma candidate whose squared error alone costs too much is dropped before it is copied. Each candidate's squared error is summed once instead of once per pair.
- The levels of an inter candidate are written in place.
- A skipped macroblock has no levels, so they are neither cleared nor counted.

Streams and reconstructions equal main in all 40 cells at both IDR intervals. Wall time of the reference driver and instructions at one thread, [07a256a7](https://github.com/coreav-dev/coreav/commit/07a256a78fd2208ea7fc05587c660f15779aec6c) against main at `fcca40553`, as the mean over the ten timing cells of the ratio of medians:

| IDR interval | Host | One thread | Default threads | Instructions |
|---:|---|---:|---:|---:|
| 250 | AMD EPYC 7763 | 0.927 | 0.944 | 0.918 |
| 250 | AMD EPYC 9V45 | 0.940 | 0.935 | |
| 32 | Intel Xeon 8573C | 0.924 | 0.948 | |

| Cell | A-22 | A-28 | B-22 | B-28 | C-22 | C-28 | D-22 | D-28 | E-22 | E-28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Instructions, interval 250 | −6.3% | −6.3% | −4.5% | −4.5% | −9.9% | −9.0% | −10.6% | −10.2% | −10.2% | −10.8% |

Computing the offset and vector rate of each column and row once per ring was also measured. With it the search change alone took 0.944 of main's instructions instead of 0.940, so it is not built.

### Intra limit beside inter

Each P and B macroblock coded one intra candidate beside its inter candidates, unless the best inter cost was already below the least cost of intra syntax. An intra candidate far behind in SATD rarely wins, so it is now coded only up to a limit on the SATD of its best 16x16 mode:

- The limit is four times in P, and three times in B, the lowest rank (luma SATD and vector rate) of the inter plans from the motion search. Skip and direct are tried apart from these plans, and the best candidate after exact scoring may be another one.
- There is no limit when the best candidate after exact scoring codes chroma. The rank measures luma alone, and intra can still win on chroma.
- There is no limit in pictures coded together when the brightness of one of them changed from the last reference picture. In a fade every inter macroblock needs an offset, and one intra macroblock that codes it well corrects those predicted from it. Without this rule a 720p fade from black took 113,256 bytes at QP 28 instead of 53,482, at 1 dB less.
- Chroma modes are ranked only for an intra candidate within the limit.

I pictures, macroblocks without an admitted inter candidate, and P macroblocks where coding a residual at the skip vector does not beat skipping, which try only intra 16x16, are decided as before.

The brightness of a picture changed when the mean luma of its macroblocks differs by half a level or more from that of the blocks their quarter-resolution vectors point at. The pass that compares the picture with the last reference picture for the length of a run sums both. Following the motion matters: a pan moves the plain mean by a level or more, and with a threshold of one level on the plain mean input A had no limit anywhere.

Wall time of the reference driver and instructions at one thread, [21736b01](https://github.com/coreav-dev/coreav/commit/21736b01b5b75ade056a4543be7babb076fa6a4c) against main at `f5a88062a`, as the mean over the ten timing cells of the ratio of medians:

| IDR interval | Host | One thread | Default threads | Instructions |
|---:|---|---:|---:|---:|
| 250 | AMD EPYC 9V45 | 0.989 | 0.982 | 0.987 |
| 32 | AMD EPYC 9V74 | 0.985 | 0.988 | 0.986 |

At QP 28 and an interval of 250, D saves 4.3% of instructions, E 3.2%, C 1.5% and A 0.3%, and B takes 0.4% more.

BD-rate against main at QP 22, 28, 34 and 40, percent, Y / U / V:

| IDR interval | A | B | C | D | E | Weighted mean |
|---:|---|---|---|---|---|---:|
| 250 | +0.03 / +0.08 / +0.09 | 0.00 / 0.00 / 0.00 | +0.06 / −0.01 / +0.05 | +0.05 / +0.02 / +0.21 | +0.10 / −0.24 / −0.05 | +0.04 |
| 32 | +0.03 / +0.07 / +0.03 | 0.00 / 0.00 / 0.00 | +0.04 / +0.02 / +0.02 | −0.10 / −0.07 / −0.05 | +0.07 / +0.06 / +0.09 | +0.01 |

At QP 20, 26, 32 and 38 and at QP 24, 30, 36 and 42 no plane loses more than 0.45% (D V at an interval of 250), and the weighted mean is at most +0.06.

The five inputs hold no fade, so generated clips of 320x192 and 40 pictures cover them. Weighted BD-rate against main, percent:

| Generated clips | Interval 250, worst | Interval 32, worst |
|---|---:|---:|
| Fades of the whole picture over 12 to 40 pictures, 25 clips | +0.26 | +0.48 |
| Letterboxed and inset fades, 10 clips | 0.00 | 0.00 |
| Fades over 150 pictures, 5 clips | +2.29 | +1.13 |
| Fades of 1/15 of the picture, 5 clips | +2.86 | +2.00 |
| Motion in chroma alone, 20 clips | 0.00 | 0.00 |
| Typed text, 5 clips | +0.25 | +0.24 |

Slow and small fades change the mean by less than half a level between reference pictures. A threshold of 3/8 of a level has no loss on these slow fades. On small ones it has none in this table, but over 25 seeds they still lose up to 5.5%. It keeps only 0.9% of the time at the default thread count, against 1.3% for half a level (mean of three hosts).

Other limits, measured before the rules for brightness and for chroma in B, weighted mean at an interval of 250:

| Limit | BD-rate | Planes over +0.5% |
|---|---:|---|
| Twice the rank in P and B | +0.69 | A and E in every plane, D V |
| Three times in P and B | +0.33 | U and V of A, D and E |
| Three times in P without coded chroma, three in B | +0.19 | none, but E U at an interval of 32 |
| Three times in B only | +0.02 | none; saves 1.6% of instructions |

### Multiple reference pictures

A P picture predicts each macroblock partition from any of up to four reference pictures, the first part of step 12.

- List 0 of a P picture holds every reference picture the decoder keeps, up to four: the last I or P picture first, then the others from the most recently decoded. After a run of three B pictures this is the last P picture, the middle B picture of the run, and the I or P pictures before them. The slice header sets `num_ref_idx_l0_active_minus1` through `num_ref_idx_active_override_flag` when the list holds more than one picture. The list modification and the release of the middle B picture by memory management operation 1 are unchanged; the middle B picture is released after the P picture is decoded, so that P picture may still predict from it (clause 8.2.5.4.1).
- The SPS signals `max_num_ref_frames = 4` and a VUI `max_dec_frame_buffering = 4`. The decoder's sliding window (clause 8.2.5.3) then holds the last four reference pictures, and the encoder follows the same marking, keeping each reference picture's padded and half-sample planes until the window drops it.
- B slices keep one reference picture in each list. Their next list entries would be pictures from the other direction, so extra entries in B slices are not used.
- Each partition codes `ref_idx_l0` before its vector differences: te(v) in CAVLC, and in CABAC unary bins with ctxIdxOffset 54 whose first context counts the 8x8 blocks left of and above the partition that use a reference index above 0 (clause 9.3.3.1.1.6). Motion vector prediction compares the neighbours' reference indices with the partition's (clause 8.4.1.3), P_Skip takes a zero vector only from a neighbour with reference index 0 (clause 8.4.1.1), a co-located block counts as still in spatial direct prediction only with reference index 0 (clause 8.4.1.2.2), and deblocking gives boundary strength 1 between blocks that predict from different pictures (clause 8.7.2.1).
- The 16x16 partition is searched in each list 0 picture. The first is searched as before; another is searched only when the first leaves more SATD than the bound that ends the integer search early, and only with the subpel refinement, from the neighbours' vectors, the co-located vector and the first picture's vector scaled by the ratio of the pictures' distances in output order. A 16x8, 8x16 or 8x8 partition searches the first picture and the picture its 16x16 plan chose. Each picture's cost adds the rate of its `ref_idx_l0` bins.
- `scripts/h264_p_conformance.py` and `scripts/h264_cabac_syntax.py` follow the decoder's reference pictures, require the override in every P slice whose list holds more than one picture, and read `ref_idx_l0` in both entropy coders. A generated 32x32 cell of 19 pictures whose content repeats every three pictures makes P pictures choose reference index 2. A 66x38 cell of 24 pictures, whose 8x8 blocks each cycle through their own period of 2 to 7 pictures, makes P pictures choose every reference index in the same picture. The run fails unless some generated cell has a P picture with four list 0 entries and a reference index above 0.

Ceiling counted first, on the reference inputs with both encoders at their default IDR interval of 250. In x264 medium with PSNR tuning, one reference picture instead of three costs 2.36% weighted BD-rate (C 8.98%); in an x264 configuration limited to the native encoder's tools, three references save 2.61% (C 8.69%, B loses 0.60%). Variants measured with the lab harness, weighted BD-rate against main per input, percent:

| List 0 entries | Search | A | B | C | D | E | Mean | Worst plane |
|---:|---|---:|---:|---:|---:|---:|---:|---|
| 2 | every partition in every picture | −1.47 | +0.19 | −2.37 | −1.64 | +0.95 | −0.87 | E Y +1.21 |
| 3 | every partition in every picture | −2.14 | +0.19 | −6.83 | −1.77 | −0.15 | −2.14 | B Y +0.20 |
| 4 | every partition in every picture | −3.76 | +0.27 | −9.79 | −2.15 | +0.95 | −2.90 | E Y +1.30 |
| 3 | other pictures for the 16x16 partition only | −1.46 | +0.19 | −5.92 | −1.21 | −0.03 | −1.69 | B Y +0.20 |
| 3 | this design | −2.21 | +0.19 | −6.55 | −1.56 | −0.01 | −2.03 | B Y +0.20 |
| 4 | this design | −2.97 | +0.27 | −8.74 | −1.28 | +0.06 | −2.53 | E U +0.30 |

Searching every partition in every picture took about 1.35 times main's encoding time for three pictures; this design took about 1.1 times for four, in lab timings that ran cells in parallel. B loses 0.19 to 0.27% in every variant: its macroblocks code `ref_idx_l0` without choosing another picture.

### Rate weight for every picture type

One rate weight, derived from the quantizer step, prices bits in every decision, and I pictures are quantized finer than the P pictures predicted from them.

- P and B macroblocks already weigh a bit at `q²/8` of squared error, `q` being the quantizer step ([derivation](h264-encoder-rate-weight.md)). I macroblocks used `2^(QP/3)`, rounded down to a power of two, 12 to 21 times as large, so an I picture gave up detail that the pictures after it paid to restore. They now use `q²/8` too.
- Decisions that compare sums of absolute (transformed) differences weigh a bit at the square root of that, `q/sqrt(8)`: motion search, partition and reference choice, the choice of prediction direction in B pictures, and the ranking of intra 4x4 and chroma modes. They used `2^floor(QP/6)`, which is 2.5 to 4.5 times as large and ignores the QP's remainder modulo 6. `transform.rs` owns both weights.
- An I picture is coded 3 QP finer than the P pictures, at least QP 10, at a fixed QP and at a CRF. Every picture up to the next I picture is predicted from it. When every picture is an I picture, its QP does not change.
- A finer QP or a lighter bit weight can push a noisy macroblock past the size limit of clause A.3.1, or a picture past the caller's access-unit cap (1,000,000 bytes by default, which noisy 1080p I pictures reach at QP 18 to 28). The picture is then coded once more with intra macroblocks decided for size: a bit weighs `2^(QP/3)` against squared error and `2^floor(QP/6)` against absolute error, and an I picture takes the QP it has in a sequence of I pictures alone. This is the I-picture policy without the changes above, so every I picture that policy can code within the caller's caps is still coded. P and B pictures get the same second attempt; their reference pictures differ from that policy's, so the guarantee does not extend to them.
- The last-resort intra 4x4 trial, which runs when no shortlisted mode fits that limit, keeps the old, larger weight, because it needs the smallest macroblock rather than the best trade.

Variants measured with the lab harness on 60 pictures at an IDR interval of 250, weighted BD-rate against main per input, percent:

| I-picture offset | A | B | C | D | E | Mean |
|---:|---:|---:|---:|---:|---:|---:|
| 0 | −2.09 | −0.91 | −2.23 | −2.91 | −3.22 | −2.27 |
| −1 | −2.33 | −0.63 | −4.85 | −3.99 | −3.18 | −3.00 |
| −2 | −4.72 | −0.34 | −5.67 | −4.24 | −2.88 | −3.57 |
| −3, this design | −5.89 | −0.66 | −8.67 | −4.81 | −2.81 | −4.57 |
| −4 | −5.99 | −0.92 | −9.21 | −4.90 | −2.39 | −4.68 |

The gain levels off at −3; −4 adds 0.1% on average and loses on E. Scaling the absolute-error weight by 0.7, 0.9 or 1.25 changes the mean by less than 0.5%.

This design in the other conditions, where the longer clips hold 300 pictures (61 for C):

| IDR interval | Pictures | A | B | C | D | E | Mean |
|---:|---|---:|---:|---:|---:|---:|---:|
| 250 | longer | −8.11 | −12.48 | −8.88 | −4.52 | −2.09 | −7.22 |
| 32 | 60 | −4.81 | −0.65 | −9.46 | −4.60 | −2.40 | −4.39 |
| 32 | longer | −5.26 | −6.95 | −9.31 | −4.34 | −1.38 | −5.45 |

A single offset does not suit every clip: some clips lose bits to the finer I picture that the pictures after it never repay. Choosing 0 instead of −3 for some I pictures was measured on 474 generated clips and not built, because no rule finds those clips reliably. BD-rate against always using −3, percent, at an IDR interval of 250 and then 32:

| Choice for each clip | Mean | Clips that lose more than 0.5% | Worst clip |
|---|---:|---:|---:|
| The better of the two, known afterwards | −1.88 / −2.95 | 0 / 0 | 0 / 0 |
| Always 0 | +1.28 / −0.86 | 192 / 163 | — |
| 0 where each of the next two pictures costs at least as much to predict as the I picture does by itself | −0.05 / −0.42 | 7 / 6 | +4.1 / +2.7 |
| The same at 0.8 of that cost | −0.26 / −0.54 | 9 / 9 | +4.1 / +25.9 |
| A random forest over the next three pictures' costs | +0.21 / −1.45 | 58 / 72 | +42.1 / +25.9 |
| A random forest over the next eight | +0.01 / −1.60 | 61 / 59 | +42.1 / +25.9 |

On A to E even the perfect choice averages only −0.10% and −0.18%, from B and E, and the U planes of B and E lose 2.4% and 3.9% at 250. Any such rule also has to see at least the picture after the I picture first, which adds a picture of delay.

The V plane of A does not follow the others. It is nearly flat and codes at 53 to 64 dB, where its PSNR does not fall steadily with QP: main gives 53.3 dB at QP 28 and 56.9 dB at QP 34. At QP 22, 28, 34 and 40 its BD-rate is +12.2% at an interval of 250 with 60 pictures and +26.2% at 32 with 300, and it is a gain in the other two conditions. Over nine sets of QPs, shifted by up to 8, the first figure runs from −35% to +74% and the one at 250 with the longer clip from −27% to +81%; unrelated changes run from −26% to +43% and from −48% to +37% there. The medians are −2.7%, +0.7%, −1.0% and +10.8%, for 250 and then 32, each with 60 pictures and then the longer clip. Its PSNR averaged over equal bitrates rises slightly in all four conditions. The V plane of B, over the same nine sets of QPs, has a median of +0.6% on 60 pictures and gains on 300.

### Higher rates for intra 4x4 and in fades

The lighter rates of the section above cost bits in fades, which the five inputs do not contain. Two of those rates are higher again where the estimate leaves something out:

- An intra 4x4 macroblock in a P or B picture competes with intra 16x16 on SATD plus its mode bits, and the coefficients that both still have to code are not counted. With light mode bits 4x4 won macroblocks that cost more to code. Its mode bits now count four times in that comparison. The choice among the nine modes of a block keeps the light rate: a heavier one there loses 1.5% on the U plane of C.
- In a fade, a vector to a brighter or darker place hides a part of the change of level. It costs bits, and the blocks around it predict their own vectors from it. Motion bits now count three times in the pictures coded together when, in their P picture, the change of brightness found for the [intra limit](#intra-limit-beside-inter) also makes up at least half of the SAD left after motion, and the P picture before changed its brightness the same way.
- The half of the SAD matters: moving and noisy video also passes the half-level check. With that check alone, E loses 1.7% in Y and D 0.7%.
- The direction matters too: after a flash the brightness returns, and the vectors that the heavier rate gives up are needed for the motion. Without this condition, pans with a flash every 3 to 12 pictures lose 6.8% on average and up to 23.5%. The first P picture of a fade therefore keeps the light rate.
- Without reordered pictures no pictures are compared ahead of time, and motion bits keep the light rate. Pictures coded again for size keep the rates of that attempt for intra and the light rate for motion: near the size limit the heavier one could make a picture too large that fits without it.

BD-rate against main at `eca78986d`, percent, Y / U / V, at QP 22, 28, 34 and 40:

| IDR interval | A | B | C | D | E | Weighted mean |
|---:|---|---|---|---|---|---:|
| 250 | +0.19 / +0.19 / +0.16 | 0.00 / 0.00 / 0.00 | 0.00 / 0.00 / 0.00 | −0.34 / −0.64 / −0.75 | −0.02 / +0.02 / +0.48 | −0.04 |
| 32 | +0.18 / +0.11 / +0.16 | 0.00 / 0.00 / 0.00 | 0.00 / 0.00 / 0.00 | −0.02 / −0.62 / −0.01 | −0.10 / +0.07 / −0.33 | 0.00 |

At QP 20, 26, 32 and 38 and at QP 24, 30, 36 and 42 the mean is between −0.06 and 0.00. Time does not change measurably: instructions rise by 0.1%, and the ratio of wall times is 1.002 and 0.999 at an interval of 250 and 0.999 and 0.998 at 32, at one thread and at the default count, with every 95% interval including 1.

Generated clips of 320x192 and 40 pictures, five for each kind, weighted BD-rate against main, percent, mean and worst:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Whole-picture fades, repeated | −5.0 (−0.1) | −4.2 (+0.7) |
| Fades from black | −5.9 (−0.6) | −4.2 (+0.2) |
| Fades to black | −5.6 (+0.6) | −5.4 (+0.8) |
| Fades to white | −7.1 (−1.3) | −5.0 (+0.3) |
| Fades while panning | −6.4 (−3.6) | −4.8 (−1.1) |
| Letterboxed fades | −3.5 (−0.9) | −2.4 (−0.1) |
| Inset fades | −1.9 (−0.2) | −1.3 (0.0) |
| Slow fades | −7.8 (−1.1) | −5.8 (−1.1) |
| Small fades | −1.1 (−0.1) | −0.7 (0.0) |
| Whole picture slowly brighter | −5.5 (0.0) | −4.8 (0.0) |
| Colour gradients moving over still luma | −5.0 (+0.1) | −4.6 (0.0) |
| Colour changing at once over still luma | −3.3 (−0.3) | −3.6 (−0.3) |
| Colour changing in blocks over still luma | 0.0 (+0.4) | 0.0 (+0.4) |
| Colour flashes over still luma | −0.1 (+0.1) | −0.1 (0.0) |
| Colour pattern moving over still luma | −3.6 (−0.1) | −3.5 (−0.2) |
| Typed text | +0.3 (+1.0) | +0.3 (+0.7) |
| Scrolling text | +0.2 (+0.7) | +0.1 (+0.4) |
| Flashes over a picture that hardly moves | −1.7 (−0.1) | −1.7 (−0.1) |

The same for clips of photographs that move, and of text, eight for each kind:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Pan, a flash every 3 to 12 pictures | −0.3 (+4.6) | −0.7 (+4.3) |
| Pan, every second pair of pictures lit | −1.1 (+5.2) | −1.1 (+3.1) |
| Pan, one flash | −0.4 (+0.8) | −0.2 (+0.7) |
| Pan, one mild flash | −0.3 (+0.1) | −0.2 (+0.1) |
| Pan, two flashes | −0.4 (+1.8) | −0.2 (+1.5) |
| Pan, light added evenly in two pictures | −1.6 (+1.3) | −1.1 (+1.2) |
| Caption fading over a pan | +0.5 (+1.9) | +0.3 (+1.4) |
| Cuts between pans | −0.7 (+2.5) | −0.1 (+5.6) |
| Text scrolling fast | +0.6 (+3.3) | +0.5 (+3.0) |
| Text scrolling slowly | 0.0 (0.0) | 0.0 (0.0) |

On eight more clips of each kind, measured after the rules were fixed, pans with a flash every 3 to 12 pictures lose 0.6% on average and up to 7.3% at an interval of 250 (0.1% and 3.9% at 32), and pans with every second pair of pictures lit 1.3% and up to 9.3% (0.9% and 6.3%). The other eight kinds lose at most 1.9% (1.7%).

The losses on flashes, cuts and scrolling text come from the mode bits of intra 4x4: with that rule alone the worst clips lose the same. The rate for motion adds the loss on captions, which are 0.1% worse on average and 0.8% at worst without it at an interval of 250.

Variants measured on the reference inputs at an interval of 250, weighted mean against main. Their motion bits in fades count 2.5 to 4.5 times, the rate before the section above:

| Variant | BD-rate | Planes over +0.5% |
|---|---:|---|
| Mode bits four times, motion bits as in a fade everywhere the half-level check passes | +0.40 | A V, D Y, E Y |
| The same, where the change makes up 30% of the SAD | 0.00 | A V |
| 50% | −0.04 | none |
| 50% and the same direction as the P picture before, this design | −0.04 | none |
| 70% or 85% | −0.03 | none |
| Mode bits four times alone | −0.04 | none |
| Mode bits six times alone | +0.04 | none |

The rate for motion bits changes little on the reference inputs and is there for fades. Against the encoder before the lighter rates, slow fades lose 7.5% on average at an interval of 250 and 10.9% at 32 with the mode bits alone, and 0.8% and 6.0% with both.

What is left against the encoder before the lighter rates: 31 of 90 clips lose more than 0.5% at an interval of 250 and 45 at 32, mostly repeated fades, slow fades, scrolling and typed text. There the finer I picture costs more bits than it saves later. Measured before the condition on direction, choosing the I-picture offset that suits each clip best left 5 and 3.

### B runs while little changes

A run also holds three B pictures when the picture four after the last reference picture changed little from it, whatever the last group's bytes say.

- The byte rule of [adaptive B pictures](#adaptive-b-pictures) judges a run by the one before it, and on slow content it stays at one B picture: a P picture two pictures away costs so little that the B picture between cannot cost a tenth of it.
- The change is the quarter-resolution cost of predicting the picture from the last reference picture, over the cost of predicting each macroblock from its mean. A macroblock counts the smaller of the two. The run holds three B pictures when the change is between 1/100 and 1/5.
- Below 1/100 the byte rule decides. Such pictures cost almost nothing either way, but the run they leave behind sets where the next reference picture falls when motion starts.
- The encoder decides only when the fourth picture arrives, so up to three pictures wait, as before. When two pictures in a row changed by more than 1/5, it stops waiting, and the byte rule decides at once. One such picture may be a flash and does not end the run.
- When the fourth picture says no, one B picture and the reference picture after it are coded from the pictures held, and the vectors and changes of the others are found again from that reference picture.
- The last pictures before an IDR picture or the end form one run of up to three B pictures.
- A picture four ahead can cost more than one two ahead, up to a size limit on noise that changes gradually. A group with more than one B picture that passes a picture or macroblock limit is therefore coded again as shorter groups, whichever rule chose its length. In the middle of a sequence the call codes one B picture and the reference picture after it, and the others wait. Before an IDR picture, at the picture limit and in `finish` no later call can code the others, so the call codes two groups.
- The reference picture of a shorter group can be the one that is too large: a noisy flash may fit as a B picture and not as a P picture. All the pictures held are then coded as one group after all, once more for size if needed, also when the change four pictures ahead had ruled that group out.
- Noise close to the picture limit can still be refused with this rule and coded without it, or the other way round, because the two place their reference pictures differently. Of 120 random 1920x1080 sequences with single noisy pictures close to the limit, main codes 45 and refuses 75; this design refuses 1 of those 45 and codes 26 of those 75.
- A failed call still changes no sequence state. The two groups are coded by a copy of the state that shares the reference pictures, and the copy replaces the state only when both groups succeed.
- A group is not coded again as shorter ones when the bytes left for the whole stream are fewer than one picture limit for each of its pictures. The stream limit may then be what it passed, and shorter groups cost more in total.
- Later pictures are predicted from other reference pictures than without this rule, so a stream can still hold a picture some bytes larger than before. A caller that sets a byte cap close to the size of its stream can therefore reach it sooner. `coreav` commands set no cap of their own: they use the encoder's 1,000,000 bytes per picture and the transcode path's 64 GiB for the whole stream.
- The choice reads only source pictures and coded bytes, so it does not depend on the thread count.
- A flash that repeats is kept as a [long-term reference picture](#repeated-flashes) for the next one.

Ceiling counted first: a search that codes every arrangement of the next four pictures and keeps the best gains 2.37% at an IDR interval of 250 and 2.17% at 32 on the 60-picture inputs. It looks eight pictures ahead, so it is an estimate and not a bound.

All 62 variants measured, weighted BD-rate against main, mean of A to E over three sets of QPs, percent. A change is a quarter-resolution cost over the intra cost, and the byte rule's threshold is 1/10 where none is given. The last four groups are versions of the encoder; the others were measured with fixed arrangements or test settings.

| Variant | 250, 60 pictures | 250, longer | 32, 60 pictures | 32, longer | Largest loss of an input |
|---|---:|---:|---:|---:|---|
| *Fixed length* | | | | | |
| No B pictures | +18.09 | +20.11 | +11.62 | +11.99 | C +67.96 |
| One B picture | +5.01 | +7.50 | +2.78 | +3.65 | C +16.85 |
| Two B pictures | +3.08 | +5.85 | +2.11 | +3.74 | B +10.09 |
| Three B pictures | −0.78 | −0.16 | −0.06 | +0.01 | E +5.61 |
| *Byte rule with another threshold (this encoder: 1/10)* | | | | | |
| 1/3 | +0.44 | −0.96 | +0.82 | −0.03 | E +5.24 |
| 1/5 | +0.14 | −0.63 | +0.43 | −0.12 | E +4.00 |
| 1/7 | +0.13 | −0.09 | +0.29 | −0.19 | E +2.80 |
| 1/14 | +0.70 | +1.09 | +0.38 | +0.54 | B +1.96 |
| 1/20 | +1.83 | +2.70 | +0.96 | +1.58 | C +5.38 |
| 1/30 | +2.79 | +4.27 | +1.70 | +2.51 | A +8.88 |
| *Byte rule with a longer first run* | | | | | |
| Three B pictures first in the stream | −0.04 | −0.27 | +0.01 | −0.10 | E +0.99 |
| Three first after every IDR picture | −0.04 | −0.11 | −0.01 | +0.03 | E +1.74 |
| Two first after every IDR picture | +0.31 | +0.47 | +0.38 | +0.89 | B +1.98 |
| Three first after every IDR picture, 1/4 | −0.02 | −1.37 | +0.44 | −0.51 | E +5.61 |
| The same, 1/7 | +0.02 | −0.39 | +0.29 | −0.16 | E +4.34 |
| The same, 1/14 | +0.62 | +0.83 | +0.25 | +0.51 | C +2.16 |
| *Quarter-resolution costs instead of the byte rule* | | | | | |
| Decision tree of depth 2, fitted to the searched arrangement | −1.64 | −0.20 | −1.35 | −0.41 | D +6.62 |
| The same, depth 3 | −1.63 | −0.67 | −1.27 | −0.76 | D +5.14 |
| Three up to a change of 0.238, else none | −0.30 | +1.05 | −0.30 | +0.38 | D +10.35 |
| Three up to 0.238, else one | −1.41 | −0.41 | −1.14 | −0.93 | D +3.88 |
| Three up to 0.15, else none or one by the cost of a B picture | +2.28 | +2.51 | +0.79 | +0.92 | C +9.49 |
| Three up to 0.2, else none or one by the cost of a B picture | −0.17 | +0.06 | −0.40 | −0.25 | D +7.86 |
| Three up to 0.238, else none or one by the cost of a B picture | −1.23 | −0.20 | −1.06 | −0.45 | D +6.95 |
| Three up to 0.3, else none or one by the cost of a B picture | −0.94 | −0.24 | −0.69 | −0.12 | D +5.86 |
| Three up to 0.38, else none or one by the cost of a B picture | −0.65 | −1.24 | −0.05 | −0.29 | E +5.26 |
| *Three B pictures up to a change four pictures ahead, else the byte rule* | | | | | |
| Up to 0.05 | −0.05 | +0.06 | −0.18 | −0.31 | B +2.48 |
| Up to 0.1 | −0.70 | −0.76 | −0.63 | −0.85 | B +2.60 |
| Up to 0.15 | −1.47 | −1.16 | −1.10 | −1.01 | B +2.44 |
| Up to 0.2 | −1.54 | −1.30 | −1.12 | −1.09 | B +2.15 |
| Up to 0.238 | −1.62 | −1.30 | −1.14 | −1.01 | B +2.15 |
| *The same with the change two pictures ahead* | | | | | |
| Up to 0.03 | +0.10 | +1.80 | −0.05 | +0.86 | A +5.15 |
| Up to 0.06 | −0.24 | +0.91 | −0.20 | +0.43 | B +4.14 |
| Up to 0.1 | −0.34 | +0.77 | −0.25 | +0.39 | B +3.88 |
| Up to 0.15 | −0.81 | +0.56 | −0.62 | +0.31 | B +3.84 |
| *With one B picture above a second limit* | | | | | |
| Three up to 0.15, one above 0.238 | −1.23 | −0.40 | −1.09 | −0.85 | D +3.78 |
| Three up to 0.2, one above 0.4 | −1.40 | −1.19 | −1.12 | −1.01 | B +2.14 |
| One above 0.238, byte rule at 1/5 | −0.24 | +0.73 | −0.33 | −0.28 | D +3.68 |
| One above 0.3, byte rule at 1/5 | −0.08 | +0.84 | −0.15 | +0.09 | D +3.62 |
| One above 0.238, byte rule at 1/3 | −0.67 | +0.10 | −0.49 | −0.51 | D +3.70 |
| Three up to 0.1, one above 0.238, byte rule at 1/5 | −0.67 | −0.15 | −0.75 | −0.84 | D +3.68 |
| Three up to 0.1, one above 0.3, byte rule at 1/3 | −0.41 | +0.05 | −0.47 | −0.36 | D +3.74 |
| *Three B pictures between two limits four pictures ahead, else the byte rule* | | | | | |
| 0.005 to 0.2 | −1.57 | −1.75 | −1.14 | −1.15 | D +0.22 |
| 0.01 to 0.2 | −1.57 | −1.75 | −1.14 | −1.15 | D +0.22 |
| 0.02 to 0.2 | −1.57 | −1.65 | −1.14 | −1.10 | B +0.40 |
| 0.01 to 0.15 | −1.50 | −1.63 | −1.12 | −1.07 | D +0.19 |
| 0.01 to 0.238 | −1.65 | −1.75 | −1.15 | −1.07 | E +0.19 |
| *Decided at each picture, without waiting for the fourth* | | | | | |
| 0 to 0.1 | −0.32 | +0.86 | −0.27 | +0.43 | B +3.88 |
| 0 to 0.15 | −0.61 | +0.73 | −0.63 | +0.30 | B +3.83 |
| 0 to 0.2 | −0.49 | +0.59 | −0.48 | +0.34 | B +2.96 |
| 0 to 0.24 | −0.84 | +0.43 | −0.62 | +0.30 | B +2.88 |
| 0.01 to 0.15 | −0.64 | +0.89 | −0.65 | +0.29 | B +4.60 |
| 0.005 to 0.2 | −0.52 | +1.11 | −0.50 | +0.33 | B +5.57 |
| 0.01 to 0.2 | −0.52 | +1.17 | −0.50 | +0.33 | B +5.90 |
| 0.02 to 0.2 | −0.52 | +0.89 | −0.50 | +0.15 | B +4.46 |
| *In the encoder, one large change ends the wait* | | | | | |
| 0.01 to 0.15 | −0.72 | −1.02 | −0.67 | −0.73 | B +0.25 |
| 0.01 to 0.2 | −0.68 | −0.87 | −0.66 | −0.56 | B +0.21 |
| *In the encoder, one large change ends the wait only before the last picture of a group* | | | | | |
| 0.01 to 0.15 | −0.77 | −1.18 | −0.67 | −0.83 | B +0.25 |
| 0.01 to 0.2 | −0.74 | −1.23 | −0.61 | −0.84 | B +0.21 |
| *The same, each macroblock counting the smaller of its inter and intra cost* | | | | | |
| 0.01 to 0.15 | −1.55 | −1.60 | −0.67 | −0.94 | B +0.25 |
| 0.01 to 0.2 | −1.55 | −1.74 | −0.64 | −0.99 | D +0.19 |
| *The same, only two large changes in a row end the wait* | | | | | |
| 0.01 to 0.15 | −1.63 | −1.61 | −1.21 | −1.07 | B +0.25 |
| 0.01 to 0.2 (**this design**) | −1.65 | −1.74 | −1.19 | −1.12 | D +0.06 |

This design at QP 22, 28, 34 and 40, where the longer clips hold 300 pictures (61 for C):

| IDR interval | Pictures | A | B | C | D | E | Mean | Worst plane |
|---:|---|---:|---:|---:|---:|---:|---:|---|
| 250 | 60 | −5.98 | −0.01 | −1.47 | −0.05 | 0.00 | −1.50 | D Y +0.13 |
| 250 | longer | −5.74 | −1.69 | −2.00 | −0.25 | 0.00 | −1.93 | none |
| 32 | 60 | −3.82 | −0.01 | −1.80 | +0.07 | 0.00 | −1.11 | D Y +0.25 |
| 32 | longer | −2.98 | −0.83 | −1.89 | −0.13 | 0.00 | −1.17 | none |

The thresholds and the rule that two large changes in a row end the wait were chosen on these five inputs, from the variants above. Other video may gain less, and it can lose: nearly still synthetic bars with light noise cost 44 bytes more over 90 pictures for the same reconstruction, which is 2.7% at an interval of 250. E's streams do not change. At 250 on the longer clips the other two sets of QPs have planes that lose more than 0.5%: at QP 24, 30, 36 and 42 B loses 1.4% (Y), 2.7% (U) and 2.4% (V), and D's V 0.6%; at QP 20, 26, 32 and 38 A's V loses 2.7% and D's U 0.7%. Averaged over the three sets, no plane loses more than 0.2%.

Against x264 medium with PSNR tuning at one thread, the weighted mean is +2.10% and +2.23% at 250 on two hosts, whose x264 streams differ, and +4.00% at 32, from +3.79% and +5.19% in the runs for the [rate weight](#rate-weight-for-every-picture-type). Wall time against main, the mean over the ten timing cells of the ratio of median times: 0.996 and 1.017 at one thread and 0.988 and 0.991 at default threads in two runs at 250, and 1.004 and 0.991 at 32. B takes 1 to 8% longer at one thread and 2 to 4% at default threads, most likely because its pictures cost little to code and more of them are copied and searched.

### Repeated flashes

With three B pictures for every flash, each flash was coded anew: about 480 bytes instead of 135 on one clip. A flash that repeats is now a P picture kept as the long-term reference picture.

- The encoder keeps the quarter-resolution luma of the last flash. A picture breaks from another one that saves at most a fifth of its intra cost and differs from it by at least 0.75 levels a sample. A flash is a B picture that breaks from the last reference picture and from the last picture before it that does not itself break, when the first picture after it that does not break changed little from the latter. In a run with two flashes, the later one is kept.
- A later picture that breaks from the last reference picture and from the picture before it, and costs less than half as much to predict from that flash as from the last reference picture, repeats it. It waits beside the pictures held, and nothing is coded yet. Up to three such pictures in a row may wait beside up to three held, so up to six pictures wait for the caller instead of three.
- Content without a repeated flash waits as before, for at most three pictures. Output order and the units of each call follow the same rules.
- The encoder has no memory limit of its own: the number of pictures that wait bounds this memory, and a refused reservation fails the call and changes no state. While a flash waits and is kept, the call also holds the state before it, so that it can go back, and returns more reconstructions at once. Peak memory of 1920x1080 sequences with repeated flashes, 60 pictures read from a file on an M5 Pro, rises from 168 MB to 204 to 220 MB with one thread and from 213 MB to 250 to 264 MB with four and 250 to 258 MB with fourteen. Only sequences with repeated flashes need this, and with them a tight limit of the operating system or a container can be hit where the encoder without this rule fits.
- When the next picture changed little from the picture before the flash, the light has returned. The pictures held are coded as a group, and then each waiting picture as a P picture. Its list 0 starts with the long-term reference picture (clause 8.2.4.3.2), and it takes the place of that picture with `LongTermFrameIdx` 0 (memory management operations 4 and 6). When there is none yet and four short-term reference pictures are held, operation 1 removes the oldest. `max_num_ref_frames` stays 4. One waiting picture has a QP offset of 5, that of the middle B picture, and several have none, because they predict each other.
- A kept flash uses up a `frame_num` but does not move the sliding window. `frame_num` has four bits, so many flashes could give a new picture the number of a short-term reference picture still held, and clause 8.2.5.3 would then remove another picture than the oldest. A P picture that is kept, or that releases the long-term reference picture, therefore removes the oldest short-term reference picture (operation 1) when that one is 15 numbers back.
- The next pictures are predicted from the reference picture before the flash, as if the flash were not there. Long-term reference pictures come last in the initial list 0 of P pictures, so other slices need no change. As an ordinary P picture that ends its run, the flash was the only earlier reference picture of the B pictures after it, the next P picture had to reach further back, and the lookahead compared the next pictures with it. Few flashes far apart then lost up to 15%.
- When the fourth picture shows that the light stays on, or another picture comes, the waiting pictures are coded or held by the rules above, as if none had waited. The first P picture from there on may still be predicted from the long-term reference picture, which holds the light, and then releases it (operation 2). Kept longer, its coarser quantizer would hold back the quality of all pictures after it, and it would take the place of a newer reference picture. The light that stayed on is remembered as the last flash.
- The first flash is still a B picture, because a single one costs less that way. When a kept flash or a picture coded with it is too large, the pictures are coded by the rules above from the unchanged state, so a picture limit refuses nothing because a flash was kept in the same call.
- A kept flash also moves the start of the groups after it, so a large picture that would have been an outer B picture, with a QP offset of 6, can become a P picture, the only B picture of a group or the middle one of three, all quantized less, and pass the limit. When no grouping of the pictures that wait fits, the call is therefore run once more from the unchanged state, and a group still too large when coded for size then takes the offset of 6 for its P picture and all its B pictures. A stream that fits without this step does not change. The step stays available for the rest of the sequence: the length of the next run is learned from the group before it and carries over an IDR picture, so the groups can differ after it too. Following the grouping without the flash would take a second encoder. Coarser pictures are better than a refusal, and when they are too large too, the call fails as it does without this rule. On 14,000 random 96x64 patterns of flashes and noise at 24 or 32 noise levels, with the limit scaled down from 1,000,000 bytes at 1920x1080, none of the 104,399 settings that fit without the rule for flashes is refused, and 39,225 that do not fit without it are coded.

Weighted BD-rate at QP 22, 28, 34 and 40 against the encoder without this rule, clips of 320x192 and 40 pictures, 16 of each kind, made and measured after the rule was fixed, in percent, as mean and worst clip:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Pan, a flash every 3 to 12 pictures | −19.3 (0.0) | −14.6 (0.0) |
| Pan, every second picture lit | −36.7 (0.0) | −30.1 (0.0) |
| Pan, every second pair of pictures lit | −17.2 (0.0) | −14.2 (0.0) |
| Pan, three of every six pictures lit | −5.3 (0.0) | −3.7 (0.0) |
| Pan, two flashes 15 to 18 pictures apart | −1.0 (+0.1) | −1.1 (0.0) |
| Pan, two flashes four pictures apart | −1.3 (0.0) | −1.2 (+0.1) |
| Pan, two flashes eight pictures apart | −2.2 (0.0) | −1.7 (0.0) |
| Pan, three flashes six pictures apart | −7.4 (0.0) | −6.1 (0.0) |
| Still picture, two flashes | −2.2 (0.0) | −1.7 (0.0) |
| Pan, light added evenly in two pictures | −1.6 (+0.2) | −1.5 (+0.4) |
| Pan, flashes that grow brighter | −4.7 (0.0) | −3.4 (0.0) |
| Pan, a dark picture every 3 to 12 pictures | −6.8 (+1.3) | −4.6 (+0.8) |
| Pan, another picture shown every 3 to 12 pictures | −34.5 (0.0) | −24.7 (0.0) |
| Pan, two flashes, then the light stays on | −0.7 (+7.8) | −0.4 (+6.0) |

35 more kinds of moving clip give the same streams, among them one flash, flicker, exposure changes, longer lit periods, cuts and fades. So do 85 of the 90 clips that the section on higher rates starts from. The other five, flashes over a picture that hardly moves, gain 13.9% on average at an interval of 250 and 9.2% at 32, and none loses. Ending every run at a flash instead, repeated or not, loses 4.0% on A.

Lights that blink for a long time, clips of 320x192 and 120 pictures, 44 of each kind:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Pan, lit and dark for one to nine pictures at random | −1.3 (+5.2) | −0.6 (+0.9) |
| Still picture, lit and dark for one to nine pictures at random | −4.8 (+5.6) | −2.8 (+4.6) |
| Two slides, each for one to five pictures at random | −32.0 (+20.0) | −21.7 (+7.3) |
| Two moving shots, each for two to eight pictures at random | −1.0 (+3.7) | −0.4 (+0.5) |
| Sign on a smooth wall, random lengths | −29.8 (+13.3) | −17.2 (−0.8) |
| Page that inverts for one to three pictures | −35.0 (+0.1) | −16.3 (0.0) |
| Three light states on a beat | +0.1 (+11.5) | −0.2 (0.0) |
| Sign on a still wall, short, short, long | −32.9 (0.0) | −21.3 (0.0) |
| Still scene lit short, short, long | −26.4 (0.0) | −17.0 (0.0) |
| Pan lit short, short, long | −8.3 (0.0) | −6.4 (0.0) |
| Two slides, short, short, long | −26.2 (0.0) | −16.2 (0.0) |
| Two moving shots, short, short, long | −10.9 (0.0) | −8.9 (0.0) |
| All 24 kinds, 1,056 clips, mean | −8.7 | −5.4 |

Three of the 1,056 clips lose more than 10% at an interval of 250 and none at 32. Of 240 further clips of fifteen of these kinds, two lose more than 10% at 250, the worst 30.0%, and one 17.5% at 32, with means of −13.3% and −8.2%. In such clips a lit picture costs as much as an I picture whenever no reference picture held shows the light, and which pictures are reference pictures depends on where each group starts. Without this rule, repeating the first picture of 396 of these clips once, which moves every group by one picture, changes their BD-rate by −74 to +101%, and 85 of them get more than 10% worse. On the same clips the rule gains 11.5% on average. Waiting for at most one lit picture gains 6.1%, for at most two 8.8%, and both leave clips that lose more than 15%. On random 8x8 blocks that move one to three samples a picture, 4 to 13 of 375 blinking rhythms grow by more than 10% in bytes at QP 28, the worst by 24%; the same blocks at rest gain 19% on average and none loses.

### Reconstruction only where it is read

Every access unit carried a packed copy of its reconstructed picture, which only tests and the reference driver read. `Encoder::without_reconstruction` leaves it empty. The default keeps it, and `coreav`'s native path leaves it out. The encoder still reconstructs every picture for prediction, so the stream is the same.

The reference driver also wrote the reconstruction of all sixty pictures to a file inside each timed call and copied it once more inside its own encoding time. x264 does neither, so the figures against x264 above are too high. Timed and profiled calls now leave the reconstruction out, and the native encoding time covers reading the input picture by picture and writing the stream; so the summary compares whole calls only and no longer has an encode-only column. The builds still differ in how they read and write, in the bytes they write, in how they choose their default thread count, and, in the runs of this section, in rate control: the native arms ran at a fixed QP and x264 at its CRF. The reference now also runs the native encoder at a CRF ([running the reference](#running-the-reference)). The weekly codec status takes its ratio against x264 from the same summary; its history entries from here on carry `timed`, and the entries without it used the old driver. Entries with a CRF on both sides also carry `rate`. The quality calls still compare every reconstruction with the pinned FFmpeg's decode.

One run timed the reference drivers of main and this change, the old and the new one, beside x264 medium, twelve calls per arm and cell in shuffled order, on two hosts per interval. The native encoder runs at a fixed QP and x264 medium at a CRF, so these ratios leave out what the native encoder does only at a CRF ([the CRF activity pass](#the-crf-activity-pass)). Times are divided by those of x264 medium, whole calls unless the column says otherwise, as the arithmetic mean of the ten per-cell ratios; the last column is this change against main with the new driver on both sides, with its 95% interval over repeated calls. It times the library through the driver, raw pictures in and an Annex B stream out:

| IDR interval | Host | Threads | Main, old driver | Main, new driver | This change, new driver | This change, x264 limited to AVX2 | This change, encode only | This change against main |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 250 | EPYC 9V74 | 1 | 1.296 | 1.180 | 1.149 | 1.188 | 1.165 | 0.968 (0.961 to 0.980) |
| 250 | EPYC 9V74 | default | 1.397 | 1.214 | 1.151 | 1.145 | 1.199 | 0.944 (0.941 to 0.948) |
| 250 | Xeon 8573C | 1 | 1.358 | 1.249 | 1.217 | 1.200 | 1.229 | 0.971 (0.968 to 0.973) |
| 250 | Xeon 8573C | default | 1.502 | 1.332 | 1.282 | 1.250 | 1.323 | 0.959 (0.956 to 0.961) |
| 32 | EPYC 7763 | 1 | 1.430 | 1.306 | 1.278 | 1.277 | 1.293 | 0.977 (0.976 to 0.979) |
| 32 | EPYC 7763 | default | 1.577 | 1.368 | 1.317 | 1.316 | 1.364 | 0.960 (0.957 to 0.964) |
| 32 | Xeon 8573C | 1 | 1.438 | 1.317 | 1.296 | 1.266 | 1.308 | 0.982 (0.979 to 0.984) |
| 32 | Xeon 8573C | default | 1.600 | 1.418 | 1.375 | 1.339 | 1.417 | 0.968 (0.965 to 0.972) |

"Encode only" divides the native driver's own interval, which includes reading the input and writing the stream, by the encoding time that x264 reports. It is worse for the native encoder than the whole call, by 0.012 to 0.048: x264 spends 4 to 10 ms of a call outside its reported time and the native driver 2 to 4 ms, which counts in clips of only sixty pictures.

The copy costs the same for every picture of a size, so inputs that encode quickly gain most: 3 to 11% on B and 0.4 to 2% on E.

Whole `coreav --native-h264-encoder ffmpeg -i IN.mp4 -c:v libx264` commands, which also decode and mux, gain about as much. The five inputs, coded as H.264 at CRF 12, were transcoded at CRF 22 and 28 in twelve calls per build and cell, on an EPYC 9V45 and a Xeon 6973P-C: against main, the command takes 0.958 and 0.967 of the time at an interval of 250 and 0.969 and 0.978 at 32 with one thread, and 0.951 and 0.962, and 0.955 and 0.967, at the default thread count. The upper bounds of the 95% intervals are at most 0.995 with one thread and 0.975 at the default thread count, and both builds write the same files. In the same run the command takes 1.11 to 1.22 times as long as the pinned FFmpeg with libx264 at one thread and 1.20 to 1.31 times at the default thread count, at the same CRF, at which the sizes and the quality differ.

### 8x8 transform of inter macroblocks

An inter macroblock whose partitions are all 8x8 or larger now chooses between the 4x4 and the 8x8 transform. Intra 8x8 is not coded. The transform needs the High profile, so the default output changes from Main to High, as x264 medium's and libx264's under FFmpeg are. A sequence of IDR pictures alone cannot use it and keeps the Main profile. A command that asks for a profile or a level does not reach the native encoder.

- The choice is made after the best inter candidate is known and before its levels are refined. The luma residual is transformed and quantized again with the 8x8 transform, and the macroblock takes it where distortion plus rate falls. The distortion of the 8x8 levels comes from their coefficients, so a macroblock that keeps the 4x4 transform needs no inverse transform.
- An 8x8 block whose levels cost more than they save is left out. A chosen macroblock refines the last two levels of 1 or 2 in each block, trying the nearest level, one less and none. The 4x4 luma refinement is then skipped, which pays for about half of the trial.
- No trial is made where at most four 4x4 blocks are coded with four or more levels each on average, because the 8x8 transform hardly ever wins there.
- The transform keeps each coefficient at full precision and divides by the exact step through a stored reciprocal. `forward8` in `simd.rs` computes it with AVX2; the scalar twin gives the same coefficients.
- Deblocking treats an 8x8 block with levels as coded in all of its four 4x4 blocks and leaves the edges inside it alone.
- CAVLC pictures interleave the 64 levels into four 4x4 blocks (clause 7.3.5.3.2), and the encoder stores them that way for both entropy coders.
- With `transform_8x8_mode_flag` set, every I_NxN macroblock and every inter macroblock with luma levels that could use the transform carries one more flag. That bit can push a macroblock past the 3,200 bits of clause A.3.1, or a picture past the caller's access-unit cap, although both fit without the transform. A group that passes a limit is therefore coded again without the transform before anything else is tried, with picture parameter sets that do not allow it, and the attempts for size keep it off.
- Such a picture can still be a little larger than in a Main stream, because its reference pictures were coded with the transform. When no grouping fits, the call therefore runs once more with the coarser retry that kept flashes brought: a P picture and its B pictures take the QP offset of 6, and if that is not enough, as for an outer B picture, which always has it, another 3. Only pictures that would otherwise be refused get coarser. This also codes pictures that a Main stream refuses.
- A sequence that may use the transform carries four picture parameter sets: 0 (CABAC) and 3 (CAVLC) allow the transform, 1 (CAVLC) and 2 (CABAC) do not. A picture coded without the transform is never larger than in a Main stream with the same reference pictures: with set 1 the slice header has the same length, and set 2 leaves out the deblocking syntax, which is worth more than the longer set number. Without deblocking, set 2 has to name it and costs two bits.
- The parameter sets share the access unit of an IDR picture and are about 9 bytes longer than in a Main stream. An IDR picture that would fit but for them is quantized 6 steps coarser, which costs quality in that picture but refuses nothing at the default cap. With caps below about 130 bytes, or from QP 47, where little or nothing coarser exists, such a picture can be refused. The largest 1920x1080 picture found at QP 51, black and white noise, takes 892,000 bytes, below the default cap.

BD-rate against main, weighted over the planes, at QP 22, 28, 34 and 40, percent:

| IDR interval | A | B | C | D | E | Mean |
|---:|---:|---:|---:|---:|---:|---:|
| 250 | +0.08 | +0.12 | −2.03 | −1.87 | −3.02 | −1.34 |
| 32 | +0.10 | +0.13 | −0.85 | −1.42 | −2.83 | −0.97 |

The largest loss of a single plane is 0.13% (Y of B at 32). The longer parameter sets cost 16 bytes per IDR picture with start codes, 0.06 and 0.08 points of the means. Against x264 medium with PSNR tuning, at one thread, the weighted mean is +0.7% at 250 and +2.8% at 32.

Encoding time against main, whole calls, mean over the five inputs at QP 22 and 28, in three runs of the reference workflow with five calls per arm and cell:

| IDR interval | Host | One thread | Default threads |
|---:|---|---:|---:|
| 250 | Xeon 8573C | 1.014 | 1.016 |
| 250 | Xeon 8573C | 1.016 | 1.019 |
| 250 | EPYC 9V45 | 1.026 | 1.031 |
| 32 | EPYC 7763 | 1.015 | 1.012 |
| 32 | Xeon 8573C | 1.019 | 1.017 |
| 32 | EPYC 9V45 | 1.016 | 1.028 |

The twelve figures range from +1.2% to +3.1%, with a mean of +1.9%. The third run is the only one with the retries for pictures past a size limit. A longer lab run compared main, the encoder before those retries and the encoder with them in the same eight jobs, on five kinds of host, with 30 calls per arm and cell at one thread and 24 at the default thread count. With the retries the encoder takes 1.4 to 1.6% longer than main at one thread and 1.0 to 2.1% at the default thread count, and as long as without them (−0.3 to +1.0%). The higher figures of the third run are therefore most likely its host, whose repeated calls of main differ by up to 33% in one cell; this is not proven.

Instructions at one thread rise 1.0% at an interval of 250 and 0.9% at 32. The time goes to the inputs that gain: in the lab run E takes 0.8 to 3.5% longer, 2.2% on average, and A and B 0.8%.

Generated clips that the inputs do not contain gain most in fades and brightness ramps, up to 9.5% on average over a kind. The kinds that lose most on average are fades of a still picture at an interval of 32 (+1.9%), chroma-only changes of flat areas (+0.6% at 250 and +1.0% at 32), flashes (+0.4% and +0.9%), scrolling text (+0.7% and +0.6%) and typed text (+0.6% and +0.5%); the worst single clip of these kinds loses 4.4%, while blinking clips lose up to 123% and moving ones up to 10.0%. The clips are small, so the longer parameter sets weigh more in them than in the inputs.

Variants, weighted BD-rate mean at 250 and 32 and instructions at 250 against main, before the AVX2 transform and the added parameter sets:

| Variant | 250 | 32 | Instructions |
|---|---:|---:|---:|
| Every inter macroblock with levels tried, two levels refined | −1.39 | −1.06 | +2.2% |
| One level refined | −1.32 | −1.05 | +2.8% |

The second row also carries the rule for few dense blocks, whose first form kept the compiler from inlining the level rates in the rest of the encoder. Skipping the trial where the 4x4 levels cost less than 64 bits made one generated clip 2.4% larger. Deciding by the ratio of the Hadamard sums of 4x4 and 8x8 blocks kept no more than −1.0% of mean BD-rate and cost A 0.2%.

### Fewer candidates scored exactly

Scoring a candidate exactly codes its residual, reconstructs it and counts its bits. Two of these trials are left out where the search's estimates rank them behind another candidate. The estimates are not exact, so a trial that would have won is left out now and then; the figures below include that loss:

- **B_Direct_16x16 with a residual.** It was scored for every B macroblock whose skip candidate leaves something to code. It is now scored after the search, and only when its estimate is at most the lowest estimate (SATD, vector and header rate) of the searched plans. Its own header costs next to nothing, so its estimate is the SATD, less half of the absolute difference between the sums of the 16x16 luma samples of source and prediction. That is what an even change of brightness adds to the SATD, and such a change is coded as DC levels alone. Without this term, 120 clips of six pictures with one to three flashes lost 1.3% in BD-rate on average, and 18 of them more than 3%.
- **The second finalist in P.** The two plans with the lowest estimates were both scored. The second is now left out when its estimate is more than 5% above the lowest and the best candidate so far codes no chroma. The estimates measure luma alone, so they say little about a macroblock whose chroma changed.

Both rules act only once another candidate has been admitted, so neither can leave a macroblock without one.

Encode time against main at `7bc0255c8`, mean over the ten timing cells of the ratio of medians, with 30 calls per arm and cell at one thread and 24 at default threads. Mean, lowest and highest of 16 jobs on five kinds of host:

| C library | One thread | Default threads |
|---|---:|---:|
| glibc | 0.987 (0.977 to 0.995) | 0.990 (0.985 to 0.995) |
| musl with mimalloc | 0.987 (0.980 to 0.991) | 0.989 (0.981 to 0.995) |

In eight other jobs the first rule alone, without the term for brightness, took 0.990 and 0.992 with glibc. Instructions at one thread, with both rules, are 0.988 of main's at an interval of 250 and 0.989 at 32.

BD-rate against main at QP 22, 28, 34 and 40, percent, Y / U / V:

| IDR interval | A | B | C | D | E | Weighted mean |
|---:|---|---|---|---|---|---:|
| 250 | +0.02 / +0.02 / 0.00 | 0.00 / 0.00 / 0.00 | +0.03 / +0.05 / +0.07 | +0.08 / +0.19 / −0.19 | −0.10 / +0.34 / −0.16 | +0.01 |
| 32 | +0.01 / +0.06 / −0.01 | 0.00 / 0.00 / 0.00 | −0.02 / −0.01 / +0.01 | +0.07 / +0.18 / −0.37 | −0.13 / −0.28 / +0.05 | −0.02 |

At QP 20, 26, 32 and 38 and at QP 24, 30, 36 and 42 the weighted mean is at most +0.02. One plane loses more than 0.5% there: E's U at the second set and an interval of 32, by 0.83%.

Generated clips of 320x192, weighted BD-rate, and size as the mean of the four QPs' ratios, against main, percent, mean over the kind:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Fades, 50 | −0.01 / −0.01 | 0.00 / 0.00 |
| Scrolling, 21 | +0.20 / +0.23 | +0.13 / +0.09 |
| Typed text, 5 | 0.00 / 0.00 | 0.00 / 0.00 |
| Flashes and strobes, 66 | 0.00 / 0.00 | 0.00 / 0.00 |
| Motion in chroma, isolated motion, 20 | −0.01 / +0.03 | −0.03 / +0.04 |
| Captions and cuts, 16 | +0.01 / +0.03 | +0.01 / 0.00 |
| Blinking lights, slides and text, 288 | +0.02 | +0.02 |

In the first six rows the worst BD-rate is +1.6% and the largest growth in size, again as the mean over the four QPs, +2.7%, both on scrolling. The largest growth at a single QP is 10.4%: a clip of scrolling text at QP 40 and an interval of 250 goes from 49,320 to 54,446 bytes, with 0.13 dB more luma PSNR. Main codes the same clip in 67,493 bytes at QP 39 and in 52,809 at QP 41. Among the 576 results of the last row two lose more than 3%: +12.6% at 250 and +4.8% at 32. In both the size jumps at one of the four QPs. Whether such a clip keeps an earlier flash as a reference, or finds the same picture again, turns on small differences: main itself codes the worst one in 17,824 bytes at QP 26, 24,070 at QP 27 and 15,900 at QP 28.

Photographs of 480x272 with a still or moving crop and exposure that drifts, steps or flickers, 129 clips, average +0.03%, and the 120 short clips with flashes 0.00% (43 have one flash, 50 two and 27 three). One kind loses more: four clips whose exposure wobbles slowly average +0.87% at 250 and +1.23% at 32, with +6.7% and +4.1% on one of them. Its size does not fall evenly with QP on main either, which grows by 14.4% from QP 35 to 36. Over five sets of QPs, starting at 20 to 24 in steps of 6, the four clips average +0.67% and +0.26%.

Other rules measured with these, each alone at an interval of 250. None is built: every one breaks 0.5% on a plane or 3% on a clip, or saves nothing. Instructions are against the same build without a rule.

| Rule | Instructions | Worst plane | Worst clip |
|---|---:|---:|---:|
| No second finalist in B when its estimate is more than 5% above the lowest and the best candidate codes no chroma | 0.995 | D U +0.85 | +1.2 |
| P 8x8 split searched only when 16x8 or 8x16 beats 16x16 | 0.984 | D V +0.83 | +4.3 |
| The same, only where the 16x16 prediction is already close | 0.986 | A V +0.70 | +4.2 |
| No B partition search where the skip prediction is as good as 16x16 | 0.988 | C U +0.66 | +4.7 |
| The same, only where the 16x16 prediction is already close | 0.990 | C U +0.67 | +0.8 |
| Rescoring only vectors within 3% of the best | 0.982 | C U +1.03 | +7.0 |
| Refining only levels of 1 | 0.990 | C Y +0.52 | +5.9 |
| Intra limit also beside coded chroma | 0.995 | none | +40.8 |
| No trial of a B finalist predicted no better than skip | 0.995 | none | +83.9 |
| Coded twin of the P skip vector left to the search | 1.003 | C U +0.57 | +20.6 |

Sets that joined several of them saved 3% to 5% of the time. At an interval of 250 each of these sets had at least one plane over 0.5%; the closest lost 0.70% on A's V and coded one clip of scrolling text 5% larger, as the mean over the four QPs.

### Two streams that Apple's software decoder misreads

VideoToolbox's software decoder shows wrong pictures for two kinds of valid stream; FFmpeg and `coreav-h264` decode them exactly. On macOS 27.0 with an M5 Pro, VideoToolbox used that decoder when the coded width or height was 48 or less, and its hardware decoder, which is exact, from 64x64 up. Forced to software, larger pictures go wrong too, so a machine without hardware decoding may show them at any size. The encoder avoids both.

- **Large chroma DC values.** The decoder keeps the product of a chroma DC value and its step, `normAdjust4x4 << (QP′c / 6)`, in signed 16 bits where the picture parameter set does not allow the 8x8 transform. A value that leaves them wraps or saturates, and 255 can become 0. Clause 8.5.11.2 limits the input of the scaling and its result, which is half of this product, but not the product. All four products of a component now stay within 16 bits, in the first quantization and in every level the refinement tries. Only a component that goes from one end of the range to the other reaches the limit, and there one level at a time comes closer to zero until the products fit.
- **A B picture next to a kept flash.** Clause 8.2.4.2.3 puts long-term reference pictures last in list 0, but the decoder predicts from the long-term picture when it is the nearest earlier reference picture in output order: 78 of 79 such B pictures were wrong, and all 49 other B pictures with a long-term picture held were right. Naming the right picture with a list modification (clause 8.2.4.3.1) does not help. The first picture after a kept flash is therefore a P picture without B pictures before it. The streams of A to E do not change.

Weighted BD-rate against the encoder without these two rules, percent:

| Clips | Interval 250 | Interval 32 |
|---|---:|---:|
| Blinking lights, 288 clips | −0.10 | −0.04 |
| Flashes, captions and scrolling, 88 clips | +0.55 | +0.21 |
| A strobe, 8 of the 88 | +2.36 | +1.47 |

Single blinking clips move by up to 48% down and 34% up, because the groups after a flash start at another picture.

### The CRF activity pass

A CRF run measures the activity of every picture ([CRF](h264-encoder-crf.md)). A fixed QP skips that, and the timed calls above use a fixed QP, so they do not show it. On main the pass takes 2 to 27% of a call: it reads each luma sample twice through a checked accessor, which costs 1.8 to 2.4 ns a sample. A command without a rate option uses a CRF.

The pass now reads eight rows as slices, up to 256 samples wide: once for the means of the 8x8 blocks, which it writes out as a row of bytes, and once for the distances from them. It is safe code with the same result for every picture. Two small functions stay out of line, because inlined into the encoder the compiler turns them back into sample-by-sample code. The new code costs 0.09 to 0.12 ns a sample. The activity is measured when a picture arrives instead of when it is coded, up to four pictures later. Measured when coded, the new code takes about a quarter longer, 1.18% instead of 0.93% of the call at an interval of 250 and default threads.

Six jobs, three per interval, timed main and this change at CRF 22 and 28 in ten shuffled calls per arm and cell. Share of the pass in the whole call, and the call's time against main, arithmetic means over the ten cells and three jobs:

| IDR interval | Threads | Share on main | Share now | Time against main (A / B / C / D / E) | Mean |
|---:|---|---:|---:|---|---:|
| 250 | 1 | 10.4% | 0.6% | 0.859 / 0.812 / 0.905 / 0.960 / 0.978 | 0.903 |
| 250 | default | 15.1% | 0.9% | 0.794 / 0.745 / 0.848 / 0.925 / 0.952 | 0.853 |
| 32 | 1 | 9.6% | 0.5% | 0.849 / 0.827 / 0.908 / 0.958 / 0.979 | 0.904 |
| 32 | default | 15.0% | 0.9% | 0.791 / 0.763 / 0.841 / 0.915 / 0.951 | 0.852 |

These are glibc builds. A musl build with mimalloc takes 0.899 and 0.853 of main's time at 250, and 0.899 and 0.851 at 32. The pass costs the same for every picture of a size and runs on one thread, so inputs that encode quickly gain most, and its share is larger at default threads. The largest share in one cell is now 1.9%, on B. The streams of A to E are identical to main's at every CRF from 10 to 51, at both intervals, with one thread and default threads.

The same jobs timed x264 medium with its defaults. Native time divided by x264 time, a CRF on both sides, arithmetic mean over the ten cells and three jobs, glibc:

| IDR interval | Threads | Main | This change | This change, fastest and slowest input |
|---:|---|---:|---:|---|
| 250 | 1 | 1.182 | 1.076 | 0.76 (B) to 1.41 (E) |
| 250 | default | 1.273 | 1.091 | 0.83 (B) to 1.38 (E) |
| 32 | 1 | 1.240 | 1.126 | 0.88 (B) to 1.42 (E) |
| 32 | default | 1.338 | 1.142 | 0.96 (B) to 1.38 (E) |

At the same CRF the native files are larger and score a higher PSNR, so these ratios do not compare equal quality.

## Comparison basis

- Speed: x264 medium with its defaults, both encoders at a CRF, at one thread and at the default thread count, as x264 runs on the measuring host (AVX-512 included); the AVX2-limited figure is reported beside it.
- Every figure names how each side chooses its quantizers. A native time at a fixed QP divided by x264's at a CRF is not the gap to x264: it leaves out the work that only a CRF needs, and the two streams differ in size.
- BD-rate: x264 medium with PSNR tuning (`--tune psnr`), both encoders at a CRF, per plane and on the weighted-PSNR curve. Against x264 medium's defaults, adaptive quantization and psychovisual options lower x264's PSNR, so a PSNR comparison with them measures a difference of objectives as well as coding efficiency.
- Order: phase 2 starts once phase 1 is built, without waiting for parity at the matched settings; the matched basis is measured at every step. The matched gap is now mostly speed, which phase 1 addresses, while the gap to x264 medium comes from tools only phase 2 adds.
- Moving the default output to High profile with B pictures follows from this basis and needs no separate configuration.
- The reference codes the native encoder with an IDR picture every 32 pictures and x264 with its own default of up to 250, which for sixty pictures means one. Most of the weighted BD-rate against x264 medium with PSNR tuning comes from that difference: in one lab run, the native encoder at main was +42.2% against x264 medium, +14.7% when it also coded one IDR picture, and +15.1% against x264 medium with an IDR picture every 32 pictures.

## Running the reference

`.github/workflows/h264-x264-reference.yml` runs this method on GitHub Actions for one encoder commit on a branch of this repository, optionally beside a second commit (for a step, main):

```sh
gh workflow run h264-x264-reference.yml -f candidate=<full sha> -f baseline=<full sha of main>
```

Each run measures two IDR interval bases in parallel jobs; `-f gop32=false` measures only `default`, as the weekly codec status does. `default` codes the native arms with 250 pictures from one IDR picture to the next, the interval `coreav ffmpeg` uses without `-g` and the one libx264 uses under FFmpeg, and runs x264 medium at its default keyint, also 250, so each 60-picture input holds one IDR picture in the native stream and, unless x264 detects a scene cut, in x264's. `32` codes the native arms with an interval of 32 and x264 medium with `--keyint 32` and its other defaults, as `ffmpeg -c:v libx264 -g 32` would; earlier runs coded the native arms this way against x264 at keyint 250, so their native-against-native figures carry over and their figures against x264 do not. The matched anchor always uses the native interval, without scene cuts.

The native encoder runs at CRF Q and at fixed QP Q in the same job. The arm at a CRF is compared with the two medium anchors, which also use a CRF, and gives the figures at the top level of `summary.json`; the arm at a fixed QP is compared with all three anchors under `fixed_qp`. The tables name both rate modes in every row. A baseline whose driver takes no CRF is measured at a fixed QP only.

The `default` artifact keeps the name `h264-x264-reference-<sha>`; the other is `h264-x264-reference-<sha>-gop32`. Both bases match the configured interval, not where x264 puts its I pictures: x264 keeps scene-cut detection, so it may code an I picture earlier. Each summary lists the presented positions of x264's I pictures per input, read with the pinned `ffprobe`.

It builds each commit's own `bench/h264-x264-reference/encode.rs`, so a commit that changes the encoder API is measured beside one that does not, prepares A to E, measures with `scripts/h264_x264_reference.py` and uploads `results.json`, `summary.json`, `summary.md` and the native function reports. Timed and profiled calls of both encoders read the input, encode it and write the stream; the native driver returns and writes its reconstruction only in the quality calls. Beside a commit whose driver predates `Encoder::without_reconstruction`, the older arm still copies its reconstruction, so its time is not comparable. Every call starts with its outputs removed and must write them, and the pinned FFmpeg decodes without pixel-format conversion and stops on any decoding error. The run stops when a native stream does not decode to its reconstruction or changes with the worker count. An instruction count is kept only when the profiled call writes the same stream as its arm outside Valgrind; x264 is profiled capped at AVX2, because Valgrind exposes no AVX-512. Figures from it are shared-host reference figures: compare arms within one run, not across runs.
