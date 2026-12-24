# AV1 decoding

Status: In progress (milestone 6). This note is the plan of CoreAV's own AV1 decoder. Code: `crates/coreav-av1` (parsing, entropy decoding, control code), which holds milestone 1's OBU, sequence header and frame header reader, milestone 2's symbol decoder, default CDFs and the tile decoding of intra frames, milestone 3's reconstruction of those frames, milestone 4's in-loop filters, milestone 5's inter frames and milestone 6's Annex B reader and operating point selection; `crates/coreav-kernels-av1` (pixel kernels), which holds the inverse transforms, intra predictors and in-loop filters; `crates/coreav-backend-av1`, milestone B's backend of the decode boundary, behind the `native-av1` feature. Like the native H.264, HEVC and VP9 decoders, it reaches users only through an opt-in backend of the decode boundary (`docs/design/decode.md`), never in a default build.

## What this is

CoreAV decodes AV1 through dav1d in the sandboxed decoder worker today (`docs/design/decode.md`, "dav1d"). That path is correct and fast, but it is C code behind a process boundary: every frame is copied out of the worker, the default build links a C library, and the worker has to exist on every platform that decodes AV1.

The goal is an AV1 decoder written from the specification in memory-safe Rust that decodes every AV1 stream bit-exactly, in the calling process, at least as fast as FFmpeg's default AV1 decoding. It is opt-in: the default build keeps dav1d in the sandboxed worker, and whether the native decoder replaces it is decided on its measured speed against the target below.

## Specification and the clean room

- **The specification** is the AV1 Bitstream & Decoding Process Specification, version 1.0.0 with Errata 1, as published at `https://aomediacodec.github.io/av1-spec/` (page last modified 2023-05-25, SHA-256 `acf58a3fdb82a85e25aa7fe19b8fe2a5ccc02884d0e852f2fc9b05ba7aa49609`; PDF `https://aomediacodec.github.io/av1-spec/av1-spec.pdf`, SHA-256 `ec44e9fc42c4e5851faa879a1818dcb9014d834bbdd9420ccca7dcea05a3abe9`). Section numbers in this note and in the code are that version's. Syntax element and variable names in the code are the specification's, so a reader can put the code beside its syntax tables.
- **Nothing else is read.** No source of any AV1 implementation is opened: not FFmpeg's, dav1d's or its Rust ports', libaom's or SVT-AV1's, nor any repository file of theirs. `ffmpeg` and `ffprobe` at the revision of `scripts/oracle-ffmpeg.env` are black boxes: their outputs are compared, their code is not read.
- **Conformance streams and their published MD5s are data.** They are downloaded and checked against a committed SHA-256 manifest, never committed.
- **Where the specification and the oracle disagree,** the specification decides. A stream the oracle decodes differently from the specification's process is recorded as a known divergence with the clause, both MD5s and the reason; a stream the specification cannot decide is reported to the maintainer with both readings.
- **The similarity guard covers the new crates from the first pull request that adds code.** `crates/coreav-av1` joins the code-similarity check (`docs/design/ci-checks.md`, "Before opening a pull request"), compared with FFmpeg's AV1 parsing and decoding files, dav1d and libaom. The comparison sets are added in the operations repository first. The specification's tables (default CDFs, scans, quantizer lookups, filter taps, warp and grain tables) are generated from the specification by a script and each is listed as a specification item of the allowlist, as the VP9 tables are.

## Scope

The finished decoder decodes every stream the specification defines for the three profiles: Main (8 and 10 bits, 4:2:0 and monochrome), High (adds 4:4:4) and Professional (adds 4:2:2 and 12 bits); every coding tool, including intra block copy, palette, film grain synthesis, superresolution, loop restoration, reference scaling, switch frames, error-resilient frames, operating points with temporal and spatial layers, and both the low-overhead (section 5) and length-delimited (Annex B) bitstream formats.

Large-scale tile decoding (tile list OBUs, section 7.3 and Annex D) is outside the decoding scope: it produces tiles for an application rather than frames, and no container CoreAV reads carries it. Its OBUs are parsed and skipped.

Until a milestone lands, what it would add is refused with `Error::Unsupported`, never decoded wrongly.

## Packaging: opt-in

1. No default build contains it. The CLI and `tools/decode-oracle` reach it only through a non-default feature, `native-av1`, added with the backend. The default build keeps dav1d in the sandboxed worker.
2. The crates are workspace members, so CI builds, lints, tests and fuzzes them like everything else.
3. Putting it in a release build, publishing anything that contains it and changing the default selection are the maintainer's decisions.

## Architecture

```
coreav-av1                      safe Rust, forbid(unsafe_code)
  bits        f(n), su(n), ns(n), le(n), leb128(), uvlc() (4.10, 8.1)
  obu         OBU header and extension, sizes, operating-point dropping,
              trailing bits, temporal units (5.3, 7.5)
  sequence    the sequence header: profile, operating points, timing and
              decoder model, color config (5.5, 6.4)
  frame       the uncompressed frame header: frame size, superres, render
              size, refs, set_frame_refs, tile info, quantization,
              segmentation, delta q and lf, loop filter, CDEF, loop
              restoration, tx mode, reference mode, skip mode, global
              motion, film grain (5.9, 6.8, 7.8, 7.20, 7.21)
  tile_group  tile group and tile list headers and tile sizes (5.11.1, 5.12)
  metadata    metadata OBUs (5.8)
  symbol      the symbol decoder and CDF adaptation (8.2)
  cdf         the default CDF tables and the frame's CDF arrays (generated
              from 9.4 and the semantics of 6.8.2)
  tables      the specification's other constant tables: block geometry,
              modes, scans, coefficient contexts, restoration (generated)
  tile        decode_tile: partition, mode info, palette, intrabc, segment
              ids, cdef and delta syntax, transform size and type (5.11)
  blocks      the block information a tile gives, in arrays the tile owns
  residual    residual syntax: transform blocks and trees (5.11.34 to 5.11.37)
  coeffs      coefficients, scans and their contexts (5.11.39)
  parsed      what parsing a superblock leaves for its reconstruction
  mvpred      reference MV stacks and motion field estimation (7.9, 7.10)
  recon       prediction, dequantization and reconstruction control (7.11 to
              7.13)
  filter      deblocking, CDEF, superres upscaling and loop restoration
              control (7.14 to 7.17)
  grain       film grain synthesis (7.18.3)
  refs        the eight reference slots, update and load (7.20, 7.21)
  limits, error, picture

coreav-kernels-av1              deny(unsafe_code), allowed in its private
                                SIMD modules only (milestone 8)
  scalar      inverse DCT, ADST, flipped ADST, identity and WHT of 4 to 64
              samples; intra predictors (DC, directional with edge filter
              and upsampling, smooth, Paeth, CFL, filter intra); 8-tap and
              bilinear convolution, scaled and unscaled; compound masks,
              OBMC and warp; deblocking, CDEF, Wiener and self-guided
              filters; superres upscaling; grain synthesis; for 8-bit and
              16-bit samples
  simd        AVX2 kernels behind the same interface, compared bit for bit
              with scalar ("SIMD kernels" below)

coreav-backend-av1              safe Rust, forbid(unsafe_code)
  lib         the native AV1 backend of the decode boundary
```

**Sans-IO, limits everywhere.** The decoder reads no files and starts no thread unless asked. The caller hands it one temporal unit and gets back the frames it shows. Every entry point takes `Limits` (frame sides and area, temporal unit and OBU sizes, tile count, a memory budget), checked before any allocation for a frame of a new size, as the VP9 decoder does. Hostile input gives an `Error`, never a panic; errors carry static reasons, never stream bytes.

**One reader per syntax structure.** Each syntax function of section 5 has one Rust function with the same name and the same element order, reading through one bit reader that takes each element's specification name. The same names give errors their context and, in tests, give a trace of every element read with its bit position and value, which is what milestone 1's real-stream gate compares.

**The kernel boundary** follows the H.264, HEVC and VP9 decoders: kernels take validated views, the scalar kernels are the shipped reference, and every faster implementation is compared with them bit for bit. Sample depth is a type parameter (8-bit in `u8`, 10 and 12 in `u16`).

**The decode-boundary backend** is in-process, as `coreav-backend-h264` and `coreav-backend-vp9` are: one packet is one temporal unit, the frame it outputs comes back with its pts, and the backend checks the boundary's frame, output, pending and deadline limits on every call.

## The plan, in milestones

Each row is one or more pull requests, each reviewed independently. A milestone's gate is checked on the pull request that completes it; a later pull request keeps every earlier gate green. "PRs" is the expected count.

| # | Milestone | PRs | Gate |
|---|---|---|---|
| 0 | This note | with 1 | Review |
| 1 | OBUs and headers: the crate skeleton, limits and errors; every descriptor; OBU framing and operating-point selection; the sequence header; the complete uncompressed frame header with the reference state it reads and writes (7.20, 7.21), `set_frame_refs`, superres, skip mode, global motion and film grain parameters; tile group and tile list headers; metadata OBUs; the stream manifest and harness; a `headers` fuzz target | 1 | G1 below |
| 2 | Entropy decoding of intra frames: the symbol decoder and its exit process, the default CDFs generated from the specification, CDF adaptation; partition and intra mode info, palette, intrabc syntax, segment ids, skip, CDEF and delta syntax, transform size and type, coefficients | 3 | G2: every tile of every intra frame of the streams decodes and its exit process (8.2.4) finds the padding the specification requires |
| 3 | Intra reconstruction: dequantization and quantizer matrices, every inverse transform, every intra predictor with edge filtering and upsampling, CFL, palette, filter intra, intra block copy | 2 to 3 | G3: every intra frame of the registered generated streams whose in-loop filters are off equals the oracle's MD5 |
| 4 | In-loop filters: deblocking, CDEF, superres upscaling, loop restoration (Wiener and self-guided); film grain synthesis | 2 | G4: every intra frame of the streams milestones 2 to 4 cover (8-bit 4:2:0, no layers, low-overhead format) equals the oracle's MD5 |
| 5 | Inter frames: CDF saving, loading and the frame end update, motion field estimation and reference MV stacks, inter mode info, every interpolation filter with reference scaling, compound modes (average, distance, geometric mask, difference), inter-intra, OBMC, local and global warp, skip mode, frame-end CDF update, reference update | 3 | G5: bar C1 on the streams milestones 2 to 5 cover (8-bit 4:2:0, no film grain, no layers, low-overhead format, no `show_existing_frame` of a key frame) |
| 6 | Everything else: 10 and 12 bits, 4:4:4, 4:2:2 and monochrome, Annex B, operating points and layers, `show_existing_frame` of key frames | 2 | Bar C1 on every stream, film grain applied as the oracle applies it |
| B | The backend: `coreav-backend-av1`, the `native-av1` feature of the CLI and `tools/decode-oracle`, a keyframe-only mode, the boundary's limits, a backend fuzz target | 1 | Bars C1, C2 and C4 |
| 7 | Threading: parsing split from reconstruction, then tiles and the in-loop filters by superblock rows, then frames in flight with per-row progress | 3 | Output identical to one thread at every thread count; speed checkpoint |
| 8 | SIMD kernels: inverse transforms, convolution and compound, deblocking, CDEF, restoration, intra prediction, grain; AVX2 first, then NEON; each family a round with its ceiling counted first | 4 to 6 | Bar C3 for each kernel; C1 with SIMD on; each round's measured gain |

About 20 to 25 pull requests in total: 12 to 15 to a complete, correct, scalar decoder with its backend (milestones 1 to 6 and B), then 6 to 10 for threading and SIMD.

**In-loop filters come before inter prediction,** as for VP9: no black box exposes unfiltered frames, so with the filters in place every intra frame is checked from milestone 4 on, and inter prediction is then checked frame by frame against references already known to be right. Milestone 3 is checked on generated streams whose encoder settings turn deblocking, CDEF and loop restoration off.

**`unsafe` is confined to SIMD.** Milestone 8 adds `unsafe` only in the kernel crate's private SIMD modules, under the rules the HEVC and VP9 kernels follow (`docs/unsafe-sites.md`: a row per site, a scalar reference, bit-exact checks, differential fuzzing). Milestones 1 to 7 add no `unsafe`.

## Conformance

### Streams

1. **Published AV1 test vectors.** The 244 public streams of AOM's test data bucket named `av1-1-b8-*` and `av1-1-b10-*` (6.5 MB): every quantizer, frame sizes from 16x16 to 226x226, size changes, CDF update modes, motion vectors and motion field projection, intra-only frames with intra block copy, layered streams, film grain and monochrome, in 8 and 10 bits. Milestone 1 commits their manifest with each file's SHA-256 and published MD5 list's SHA-256.
2. **AOM's open-source AV1 conformance streams.** The coverage streams AOM publishes for decoder verification, for every profile, with per-stream reference MD5s, including Annex B and layered streams: 3,350 streams in one 7 GB archive, each with a reference command per operating point. `scripts/av1_conformance.py` pins the archive's central directory by its SHA-256 and reads each file by range, checked against the CRC-32 and size that directory gives, so a run fetches only the streams of its shard. A full run takes 24 runners for up to 90 minutes, so they run daily and on manual dispatch rather than on each pull request or main push that touches the crates (milestone 6).
3. **Generated streams.** A committed recipe list encodes short synthetic sources with the encoders built into the pinned oracle, chosen to reach syntax the published sets use rarely: tiles, superres, resolution changes, 4:4:4 and 4:2:2, 12 bits, film grain, error-resilient and switch-like frames, screen content tools, and in-loop filters off (for milestone 3). The recipes are committed before any comparison runs, and each run records its outputs' hashes with its result.

### The oracle and how frames are compared

The oracle is `ffmpeg` at `scripts/oracle-ffmpeg.env`, with its default AV1 decoder and default film grain application. Each stream is decoded with `-f framemd5` and raw, unscaled (`-noautoscale`, so a frame after a size change keeps its own size), unrotated output in the stream's own pixel format, so every shown frame has one MD5 of its exact samples. CoreAV's frames are hashed the same way. Where a published MD5 exists, the oracle's output must first match it; a disagreement between the oracle and a published reference is decided by the specification and recorded.

For headers (milestone 1), the oracle's `trace_headers` bitstream filter prints every syntax element of every OBU header, sequence header, frame header and tile group header with its bit position and value, in the specification's names. Milestone 1's reader produces the same record from its own parse, and the two are compared element by element.

### Milestone 2: tile data

The first pull request adds the symbol decoder and the CDFs. The second decodes the tiles of intra frames that do not allow screen content tools, with the constant tables they need generated from the specification. The third adds palette and intra block copy, whose reference MV stack (7.10.2) it builds, and passes G2.

**The symbol decoder** (`symbol`) follows 8.2.2 to 8.2.6 with the specification's variables, on one tile's bytes. It reads no bit past them: past the end it uses the zero bits the specification supplies, and the exit process fails a tile that used more than 14 of them, whose trailing one bit is zero, or whose padding after that bit holds a one. Decoding itself never fails; a tile's errors appear at its exit.

**The CDFs** (`cdf`) are generated by `crates/coreav-av1/tools/gen_cdfs.py` from the specification's HTML page, pinned by the SHA-256 above, and the `av1-conformance` workflow reruns it with `--check`. It reads the 96 default tables of 9.4, and from the semantics of `init_non_coeff_cdfs` and `init_coeff_cdfs` (6.8.2) the frame's arrays: their names, the default each copies, the dimensions they add (for example `MvClassCdf[ i ]` for each of `MV_CONTEXTS`) and the `base_q_idx` thresholds that choose a coefficient set. It writes them as one struct, `Cdfs`, with `Cdfs::new(base_q_idx)` for both functions and `for_each_mut` to visit every array, which clears the counts that `load_cdfs` clears. It refuses a table whose braces do not nest as its dimensions say, an innermost array that is not a CDF, a sentence of those semantics it cannot read, a default no array uses, and a list in 8.2.2 that names other arrays.

**From tile sizes to symbols.** The tile group reader already checks that each tile's size fits the OBU. The tile decoder takes each tile as `TileNum` and exactly its bytes: `tile_size_minus_1 + 1` bytes after its size field, and for the last tile of the group what remains of the OBU. `init_symbol` gets that slice and nothing more, so the exit process's padding ends at the tile's last byte, as 8.2.4 requires.

**Where the CDFs live.** An intra frame has no `primary_ref_frame` (`FrameIsIntra` sets it to `PRIMARY_REF_NONE`), so its arrays are always `Cdfs::new(base_q_idx)`. Each tile decodes with its own copy, plus `TileIntraFrameYModeCdf` from its default. Saving arrays in the reference slots, loading them through `primary_ref_frame` and the frame end update (7.7, 7.20, 7.21) come with milestone 5.

**The other tables** (`tables`) are generated by `crates/coreav-av1/tools/gen_tables.py` from the same pinned page: block geometry, mode and transform conversions, the palette color contexts, the scans, the coefficient context offsets and the restoration parameters, each read from its table in the specification by name. The workflow reruns it with `--check`.

**The tile decoder** (`tile`, `coeffs`, `palette`, `mv`) follows 5.11 with the specification's names, with CDF selection (8.3.2) beside each element. It reads into the frame's per-4x4 mode info (20 bytes: size, modes, skip, segment, reference frames, motion vectors and interpolation filters), the transform sizes beside it, and the per-64x64 CDEF index, which later milestones' reconstruction and filters read. A palette block's colors and color index maps, and an intra block copy's motion vector, are left in the block for reconstruction; the palette cache reads its neighbours' colors from one row and one column of palettes per tile. The reference MV stack of 7.10.2 (`mv`) is built for single and compound prediction from the mode info, so inter prediction reuses it; its temporal candidates (7.10.2.5) read the motion field of milestone 5. An intra block copy motion vector that `is_mv_valid` (6.10.25) rejects is an error. A tile whose symbols run out (more than 14 bits past its end) stops reading at once, since its exit must fail, so a short tile in a large frame costs no more than its bytes.

### Milestone 3: intra reconstruction

The first pull request reconstructs every block of the intra frames milestone 2 decodes: dequantization with quantizer matrices, every inverse transform, every intra predictor with edge filtering and upsampling, filter intra and chroma from luma, at 8, 10 and 12 bits in every subsampling. The second adds palette prediction (7.11.4) and the prediction of intra block copy blocks: `compute_prediction( )` (5.11.33) predicts each plane of the block whole, before its residual, by the inter prediction process (7.11.3) from the frame being decoded, with `BILINEAR` filters and the rounding of a prediction from one reference. Intra block copy blocks are the only blocks of intra frames whose transforms come from the inter sets, so they are the only way an intra frame reaches the flipped ADSTs and the one-dimensional transforms (`V_ADST`, `H_FLIPADST` and the others).

**Where the work is split.** `transform_block( )` (5.11.35) stays in the tile decoder: it works out each transform block's neighbour availability (`haveLeft`, `haveAbove`, and `haveAboveRight` and `haveBelowLeft` from `BlockDecoded`), the mode and angle, the intra filter type (7.11.2.8) and the dequantized coefficients (7.12.3), and calls the kernels. The kernels (`coreav-kernels-av1`) take a plane of the frame and a position: `predict_intra` gathers the edges and predicts (7.11.2), `predict_cfl` adds the luma AC (7.11.5), `predict_palette` writes the palette colors (7.11.4), `block_inter_prediction` interpolates a block from a reference plane (7.11.3.4) and `write_prediction` stores it, and `inverse_transform_add` runs the 2D inverse transform and adds it (7.13.3). The decoder computes the motion vector scaling (7.11.3.3) itself; for intra block copy it gives positions in whole samples, and in half samples for chroma when a subsampled plane halves an odd vector. Each checks that every sample it reads or writes is inside the plane and returns `None` otherwise, which the decoder turns into an `Error`; each clamps the coefficients it is given to the range dequantization produces, so its arithmetic cannot overflow whatever the input.

**The frame's samples.** `CurrFrame` is allocated with the frame, `MiCols * MI_SIZE` by `MiRows * MI_SIZE` luma samples rounded up to 64 so that every transform block starting inside the decoded area fits, as `u8` at 8 bits and `u16` above. An intra block copy prediction is written as far as the planes reach: no process reads a sample past the decoded area. A frame's samples are final once every process between reconstruction and output is applied, and the parser gives them out cropped to the frame (`Parser::picture`).

### Milestone 4: in-loop filters

The first pull request deblocks (7.14) and applies CDEF (7.15) to the intra frames milestone 3 reconstructs. The second adds superres upscaling (7.16) and loop restoration (7.17). The third adds film grain synthesis (7.18.3), after which every intra frame's samples are final.

**What the filters read.** The tile decoder keeps, beside the mode info, the two arrays the specification fills for the filters: `LoopfilterTxSizes` per plane, written by `transform_block( )` (5.11.35), and `DeltaLFs`, written by `decode_block( )` (5.11.5). `filter` runs the frame-level processes on them after the last tile, as the decode frame wrapup process (7.4) orders them; the kernels (`coreav-kernels-av1`) filter one edge's four lines (`loop_filter_edge`, 7.14.6) and one 8x8 block's direction and samples (`cdef_direction`, `cdef_filter`, 7.15.2 and 7.15.3). CDEF reads the deblocked frame and writes a copy, so every block reads the same `CurrFrame`; its source is a view of exactly `MiCols * MI_SIZE` by `MiRows * MI_SIZE` luma samples, whose samples outside are the ones `is_inside_filter_region` makes unavailable.

**Deblocking goes from edge to edge.** The specification decides at every 4x4 position whether an edge is filtered. A transform block has one size and lies in one block, so the 4x4 blocks along an edge that share a transform block on both of its sides also share one decision and one filter. The decoder finds these runs, down each column in the vertical pass and along each row in the horizontal one, and the kernel filters a run in one call. Neither order changes the result, because a filter reads only the lines it filters, and each line still meets its edges from left to right or from top to bottom. The tests also filter each of their frames position by position and compare.

**Upscaling and restoration.** With superres, the deblocked frame and the CDEF output are each upscaled (`superres_upscale`, 7.16) into frames `UpscaledWidth` wide, and loop restoration reads both: samples of the current 64-row stripe from the upscaled CDEF output, the two rows above and below it from the upscaled deblocked frame (7.17.6). The tile decoder stores each restoration unit's type and parameters as `read_lr` (5.11.57) reads them, in one array per plane sized by `count_units_in_frame` with that plane's subsampling. `filter` runs the loop restore block process (7.17.1) on the 4x4 rows of a unit at once, up to 64 samples wide; the kernels (`wiener_filter`, `self_guided_filter`) check that every sample they read or write is inside their views. The upscaler reads up to `MiCols * MI_SIZE` samples of each row, as 7.16 specifies, so the decoded samples right of the frame matter here.

**Film grain.** When a shown frame's header applies film grain, the output process adds it to the restored frame in place (`film_grain`, 7.18.3); a frame that is not shown keeps its samples without grain, which belongs to output only. Inter frames, which reference frames before their grain, will need that copy kept. The kernel builds the noise one 32-row luma stripe at a time, with the stripe above it for the overlap blend, so it holds two stripes rather than the whole noise image, as the note in 7.18.3.5 allows, and in each stripe adds noise to chroma first, from the luma samples before their noise, then to luma. `FilmGrain`, the parameters as `film_grain_params( )` (5.9.30) reads them, is defined in the kernel crate and re-exported by the decoder.

### Gate G4 (milestone 4)

The generated streams add recipes whose names start with `filtered`: every frame a key frame with deblocking and CDEF on and loop restoration off, at several presets and quantizers, sharpness, 8, 10 and 12 bits, 4:2:0, 4:2:2, 4:4:4, RGB and monochrome, 128x128 superblocks, tiles, odd sizes, delta q and delta lf, and segmentation; and, with the encoder that restores key frames, the same with loop restoration on, superres at denominators 9 to 16, and both together, up to 1280x720; the other formats reach loop restoration and superres through the random frames; and film grain from both encoders, estimated from noisy sources at 8, 10 and 12 bits and 4:2:0 and 4:4:4, and libaom's fixed test parameters with restricted range clipping, luma only, chroma scaling from luma and a grain scale shift. The 400 random intra frames of gate G3 now draw their loop filter levels, sharpness, reference and mode deltas, delta lf, segment loop filter features, CDEF strengths, superres denominator, restoration types and unit sizes, film grain parameters and, in 4:4:4, `MC_IDENTITY` at random too, so they cover what encoders rarely choose; they are named `filtered-random-*`. Each `filtered` recipe must show in the oracle's trace what it is for (`WITNESSES` in `scripts/av1_headers.py`): a loop filter level other than 0 in some frame, `delta_lf_present` for the delta lf recipe, `segmentation_enabled` for the segmentation one, a restoration type other than none for the restoration recipes, `use_superres` for the superres ones, `use_128x128_superblock` for every recipe named for 128x128 superblocks, `apply_grain` for the film grain ones, and `clip_to_restricted_range`, `chroma_scaling_from_luma` or `grain_scale_shift` for the film grain recipes named after them; and no two recipes may encode the same stream, which would mean an encoder ignored a setting. In those streams and in the streams whose filters are off, every intra frame must be shown and equal the oracle's MD5. An in-loop filter that refuses a random frame its tiles reconstructed fails the generator instead of dropping the frame. One random frame in 25 is up to 1100x700 with up to 16 by 16 tiles. In every other stream, every intra frame's samples must be final and equal the oracle's MD5. Only the oracle's trace excuses an intra frame from comparison, when the oracle does not output it at its frame header: its `show_frame` is 0 (listed apart when a later `show_existing_frame` names the reference slot holding it, since the decoder does not give such frames out yet), or a later frame of its temporal unit is shown, since with spatial layers the oracle outputs only the last frame a temporal unit shows (section 7.18.1 leaves the choice to the application); whatever the decoder reports about a frame never does, and the decoder giving out a frame the oracle does not output is a problem. In the published vectors, every output frame whose samples are final must equal its published MD5.

Two kinds of stream stay out of the generated set. With superres and an upscaled frame narrower than 16 samples after downscaling, the oracle's output is that of a `FrameWidth` of `Min(16, UpscaledWidth)`, not the `FrameWidth` of section 5.9.8; the decoder follows the specification, and the random frames keep `FrameWidth` at 16 or more. Annex A.3 requires a `FrameWidth` of at least 16 at every defined level, so only streams at `seq_level_idx` 31, which sets no level constraints, can reach this case. With superres at sizes that are not multiples of 8, the encoder can write a `frame_width_minus_1` above the sequence header's `max_frame_width_minus_1`, which section 5.9.5 forbids; the decoder refuses such a stream as invalid, and the superres recipes use multiples of 8.

### Milestone 5: inter frames

Three pull requests. The first decodes the tiles of every inter frame and predicts blocks from one reference frame by translation; the second adds compound prediction (average, distance and masked), inter-intra and skip mode; the third adds OBMC, local warp and global motion.

**Reference state.** The reference frame update process (7.20) saves, in each refreshed slot and beside the slot's header state, one shared value holding the frame's samples, its CDF arrays, its saved motion vectors (7.19, at the odd 4x4 positions, the only ones motion field estimation reads) and its segment ids, so a slot never mixes two frames. A frame with a primary reference frame loads that slot's CDF arrays with their counts cleared (`load_cdfs`), and its segment ids when the sizes match (`load_previous_segment_ids`). At the frame's end the arrays of tile `context_update_tile_id`, after its exit process, become the frame's (`frame_end_update_cdf`) unless `disable_frame_end_update_cdf`. A frame header with `show_existing_frame` outputs the slot's samples and, for a key frame, loads the slot and refreshes every slot with it (7.21). The memory budget of `Limits` counts the frames the slots hold, each once, and is checked when a frame header is read, before its frame is allocated: the slots' frames, and the new frame's block state, CDF arrays, motion field, loaded segment ids and samples with the copies its in-loop filters or film grain make. A frame shown again with film grain is checked with the copy grain is added to.

**Motion vectors.** With `use_ref_frame_mvs`, motion field estimation (7.9) projects the saved vectors of the references onto the frame's 8x8 grid, and the reference MV stack adds its temporal candidates from it (7.10.2.5, 7.10.2.6). The inter mode info syntax (5.11.23 to 5.11.31) reads every element with its CDF selection (8.3.2), those of the later pull requests included, so the tiles of every inter frame decode from the first pull request on.

**Prediction.** `compute_prediction( )` predicts each plane of an inter block before its residual, as for intra block copy, from the reference's saved samples through the kernel `block_inter_prediction`, with motion vector scaling (7.11.3.3) for a reference of another size and the block's interpolation filter for each direction. Each frame then goes through the in-loop filters of milestone 4 as an intra frame does, and the reference slots save its filtered samples. Film grain is added to a copy that is given out, for a shown frame and for a frame shown again with the parameters its header loads, so it never reaches the saved samples.

**Compound and inter-intra prediction.** A compound block predicts from each of its two references with the compound rounding (7.11.3.2, `InterRound1` of 7) and combines the two predictions by its `compound_type`: their average, the distance weights of the two references' order hints (7.11.3.15), or a mask blend (7.11.3.14) by the geometric mask of the block size, `wedge_index` and `wedge_sign` (7.11.3.11) or by the difference weight mask of the two luma predictions (7.11.3.12); the chroma planes read the luma mask, subsampled. A block with `skip_mode` is a compound average of the two skip mode frames. An inter-intra block first predicts the whole block of each plane by its `interintra_mode` as an intra block does (V and H as the directional predictor at 90 and 180 degrees), then blends the inter prediction into it by the intra mode variant mask of that plane (7.11.3.13) or by the luma geometric mask. The masks and blends are kernels of `coreav-kernels-av1`, and the geometric masks are computed per block from the three one-dimensional tables of `initialise_wedge_mask_table( )`; a kernel test compares them with the table that function builds.

**Warped and overlapped prediction.** A prediction of a block at least 8x8 samples in its plane warps the reference (7.11.3.5) instead of translating it when `force_integer_mv` is 0 and either the block is `LOCALWARP` with a valid local warp, or its `YMode` is `GLOBALMV` or `GLOBAL_GLOBALMV`, the reference's global motion is more than a translation, the reference has the frame's size and its global parameters give a valid shear (7.11.3.6): `useWarp` of 7.11.3.1. The local parameters are a least squares fit (7.11.3.8) of the warp samples found when the block's motion mode was read (7.10.4), made once at luma and valid when the fit's determinant is not 0 and its shear is valid; chroma blocks smaller than 8x8 of a warped block are predicted by translation. Each 8x8 section is filtered horizontally then vertically with `Warped_Filters`, the reference's samples clamped at its edges, with the rounding of a compound or single prediction. An OBMC block's prediction of each plane is then blended with the predictions by the first motion vectors of up to four inter neighbours above it and then of up to four to its left (7.11.3.9), with the mask of their overlap's length (7.11.3.10). The warp, shear, fit and overlap blend are kernels of `coreav-kernels-av1`, each tested against a transcription of its process; `Warped_Filters`, `Div_Lut` and the OBMC masks are generated from the specification. With them every block is predicted, so every frame's samples are final: the parser gives out every shown frame, and `FrameSamples`, which told a caller whether a frame was predicted, goes away.

### Milestone 6: formats, Annex B and operating points

The formats of the three profiles (8, 10 and 12 bits, 4:2:0, 4:2:2, 4:4:4 and monochrome) and `show_existing_frame` of key frames are decoded by milestones 2 to 5 and judged by the generated streams; what milestone 6 adds is the bitstream format and the operating point, and the conformance streams that judge everything together.

**Annex B.** `LengthDelimited` reads the length-delimited format one level at a time, the temporal units of a bitstream, the frame units of a temporal unit and the OBUs of a frame unit, each a `leb128()` length and that many bytes; a length past the end of its data is an error. `Parser::read_whole_obu` reads an OBU that must fill the bytes its `obu_length` gives, with or without `obu_size`, and fails when the two disagree.

**Operating points.** `Parser::set_operating_point` is the decoder's `choose_operating_point( )`, applied when a sequence header starts a coded video sequence. An operating point the sequence does not have selects operating point 0, which the specification allows and the conformance streams' reference commands show: the reference MD5 of every operating point past the last is that of operating point 0. OBUs outside the selected operating point's layers are dropped. Which shown frames are output is the caller's (7.18.1): the last shown frame of each temporal unit, which is the highest spatial layer of the operating point, or every shown frame, as the conformance streams' reference commands ask.

**Film grain** is applied to each shown frame whose header applies it, as the oracle applies it by default; `Parser::set_film_grain(false)` outputs frames without it, so a caller that applies grain itself, or a comparison with an MD5 of frames without grain, can have them.

### Gate C1 on the conformance streams (milestone 6)

The `av1-conformance` workflow decodes every stream of set 2 in 24 shards with `crates/coreav-av1/examples/framemd5.rs`, once for each distinct format, layer output and operating point its reference commands ask for, and with the oracle the same way (`-oppoint`, `-alllayers`). For each reference command the MD5 of all output frames must equal the reference MD5, and each output frame must equal the oracle's in order, size, pixel format and MD5. The report rebuilds from the plan which reference commands each shard owes and fails when one is missing, repeated or in another shard; a filtered run passes only as a filtered run. Where FFmpeg's command line fails to negotiate a format, the recorded cause is the filter links and the color spaces each side takes. The lines its threads log as they stop are left out, because their order changes from run to run; any other line stays in the cause and fails. The reference MD5s hash a monochrome frame as its one plane. Large-scale tile streams are outside the decoding scope (see "Scope"). The error streams have no reference output: each must be refused or decoded without a crash, by a decoder built with overflow checks. A known divergence is recorded in `crates/coreav-av1/tests/data/conformance-divergences.json` with its reason, for each variant it shows in (the format, the layer output and the operating point). Only two kinds can be recorded: a named frame the oracle omits while every other frame is equal in order, and frames whose MD5 the oracle does not give while their count, sizes and formats are equal. The report fails on any other problem, on a recorded divergence that changes or disappears, and always on a failed decode or an output MD5 that is not the reference.

The oracle omits one frame of three streams, whether the stream is decoded whole or in pieces, with one thread or more:

- In two, an operating point is in use (`OperatingPointIdc` is not 0), and which frames are output is then the application's choice (7.18.1), so neither output is wrong. The reference output has every shown frame of the operating point's layers. The oracle, asked for every layer, leaves out one frame that its own header trace shows with `show_frame` 1 in a layer of the operating point, soon after a new coded video sequence starts. The omitted frame is of spatial layer 0 or 1 or 2, depending on the operating point.
- In the third no operating point is in use, so every shown frame is output. Its first temporal unit has a sequence header and a key frame with `show_frame` 0 that refreshes slot 1; its second shows slot 1 with `show_existing_frame`. That is a delayed random access point and, immediately after it, its key frame dependent recovery point (7.6.2), a stream a conformant decoder is required to decode (7.6.3), although its first frame is not the shown key frame that 7.5 asks a coded video sequence to start with. The oracle's output starts at the third temporal unit.

The oracle is FFmpeg's command line, which cannot follow some valid streams with one output: the encoder that `framemd5` hashes through keeps the pixel format and color space of the first frame. The stream is therefore cut into pieces where a sequence header changes `color_config( )`, each starting with that sequence header, and each piece is decoded on its own. A piece that still fails is hashed with `setsar=1` (the sample aspect ratio a render size gives may be one FFmpeg's encoder refuses), and then also with `av1_metadata` setting the color primaries and transfer characteristics to unspecified, the matrix coefficients to unspecified unless they are the identity, and the color range to full: of those values the decoding process reads only `MC_IDENTITY` (film grain, 7.18.3.5), which is kept, so the samples do not change.

### Milestone 7: threading

**What limits it.** One-thread profiles of the 88 corpus files with the AVX2 inter prediction, CDEF, transform, deblocking and restoration kernels, 60 frames each, at 4.0 times FFmpeg's time, split the time into tile decoding and reconstruction (57%), the in-loop filters (21%), motion field estimation (5%), film grain (2%) and library copies, clears and the rest (15%). From each file's own shares, as the geometric mean of the time left at 4 and 8 threads:

| What runs in parallel | 4 threads | 8 threads |
|---|---:|---:|
| The in-loop filters only | 0.84 | 0.81 |
| Frames, with entropy decoding serial from frame to frame | 0.36 | 0.35 |
| The same, with all library time counted as serial | 0.49 | 0.48 |
| Tiles and filters, if every frame had a tile per thread | 0.41 | 0.31 |

These are bounds, not forecasts: they leave out waiting for reference rows. 71 of the 88 files have one tile per frame, among them 19 of the 27 above 1080p, so the tile row does not apply to most files. Frames in flight are therefore what the milestone is built around.

**Entropy decoding is what makes frames wait.** A frame whose `primary_ref_frame` is not `PRIMARY_REF_NONE` starts from the CDF arrays that reference saved (7.20), and with `disable_frame_end_update_cdf` 0 those are known only when the reference's tile `context_update_tile_id` has been read to its end. Its motion field and `PrevSegmentIds` also come from what its references' syntax gave. None of these needs a sample. So decoding splits in two: *parsing*, which reads the tiles' symbols and gives block information and coefficients, and *reconstruction*, which predicts, adds residuals and filters. A frame parses once the frames it reads parsed state from have parsed, and reconstructs as its references' rows become final.

**Ownership, without `unsafe`.** The decoder crate stays `forbid(unsafe_code)`, so no two threads may hold parts of one buffer unless it is split first.

- *Block information belongs to its tile.* Each tile owns the arrays of its own rectangle, and a frame holds its tiles' arrays. Parsing a tile reads no block of another tile (every neighbour passes `is_inside`), so tiles could parse in parallel with no copy to merge them. The filters, which do read across tiles, look a position up through its tile.
- *Samples belong to the frame's own thread.* One thread parses a whole frame, then reconstructs and filters it superblock row by superblock row in one buffer that no other thread sees. Frames overlap, not the rows of one frame.
- *Final rows are copied out.* After each superblock row, the rows that have become final are copied into a run, and the runs of a frame are published behind a lock that wakes the frames waiting for them. When the frame is finished its own buffer replaces the runs. A frame that refreshes no slot publishes nothing. So a frame costs at most one copy of itself, and only with threads. Final rows trail reconstruction by 8 luma rows, whichever filters are on: deblocking the next superblock row changes at most the 6 luma or 2 chroma rows above it, CDEF reads 2 rows below those it filters (7.15), and a restoration stripe ends 8 luma rows above a multiple of 64 (7.17).
- *A block reads one run or a window.* A block whose reference rows lie in one run, or in a finished frame, reads them there. One that touches two runs copies the samples it can read, filter margins included, into a contiguous window, so the kernels keep the views they take today. Scaled references and warped blocks follow the same rule. In the corpus, with runs of 64, 128 or 256 luma rows, a mean of 92%, 73% or 37% of the predicted samples come from a block that touches two runs; these copies are made only while the reference is still being decoded. In the median file, half of the frames read no further below the 64-row superblock row being predicted than 2.7% of the frame's height, and nine in ten no further than 4.7%, so a frame can follow its references closely.
- *Intra prediction reads rows from before deblocking.* The first row of blocks of a superblock row predicts from the last reconstructed row above it, the samples above and to the right included (7.11.2), and deblocking changes that row. Between two superblock rows the frame therefore holds that row of each plane as it was reconstructed, and the filter keeps the deblocked one aside and puts it back before it goes on.
- *A frame waits only for frames before it in decoding order,* each of which has its own running job, so every wait ends. A job that fails or panics wakes its waiters with the failure.

**One thread.** It parses one superblock and reconstructs it before the next, filters the frame when its last tile is decoded, and copies and waits for nothing. No thread starts unless the caller asks. Both paths share the parser, the reconstruction and the filters, and differ in when each runs.

**Motion field.** `MotionFieldMvs` keeps seven projections per 8x8 block, all made from one saved vector and its distance, and written together. Keeping that vector and distance and projecting when a block reads one gives the same values, with one write in place of seven. The estimation is up to 36% of a file's time today, and it is in the part frames wait for.

**Results do not depend on the thread count.** The frames, their order and the first error are those of one thread. With threads they come later: `Parser::read_obu` returns before the frame it completes is decoded, `Picture::wait` waits for it and returns the first error of the frames up to it, and an error ends the stream, where one thread can go on at the next key frame. A frame whose later tile groups never arrive is still decoded for the errors of the tiles that did.

**Memory.** The budget charges every frame in flight as much as it can need: what one thread needs, the records of its parsed blocks, transform blocks, coefficients and color maps at their largest, its tiles' bytes and the copies of its final rows. The records are allocated at that size, and those of finished frames are reused by later ones of the same size; when fewer frames may be in flight, the ones left over are freed. Those of a 3840x2160 4:2:0 frame are at most 266 MB, or 282 MB with palettes, most of it 392 bytes for each 4x4 block, and only the part a frame uses is ever written. The number of frames in flight is what fits the budget beside every frame that something still holds: a reference slot, a frame in flight or the caller. A film grain copy of a frame shown again counts as a frame in flight. It is settled before a tile group is copied: when only one frame fits, the frames before it finish, the records are freed, and the calling thread decodes each tile where it was read. So a frame that one thread can decode is never refused for its threads.

**Pull requests.**

1. Parsing split from reconstruction, block information owned by tiles, the smaller motion field. No threads.
2. The in-loop filters run by superblock rows, in place, with the rows a filter still needs kept in small buffers instead of copies of the frame. Loop restoration calls its kernel on blocks a whole stripe high instead of 4 luma rows high: the kernel copies three samples around whatever it is given, so each strip filtered again rows that its neighbours filter. No threads.
3. Frames in flight over published rows, and the speed checkpoint at default threads.

Tiles of one frame are not parsed in parallel: 17 of the 88 corpus files have more than one. It can be added later, since each tile already owns what parsing it writes.

**Gate.**

- **T1, exact.** The published vectors and the generated streams at 1, 2, 3, 8 and 16 threads give the same frames, order and errors as one thread; the conformance streams give their reference MD5s at one thread and at the default count; a `threads` fuzz target compares 1 and 3 threads.
- **T2, one thread.** The geometric mean of one-thread instructions over the corpus files is at most 1.01 times the parent's for each pull request.
- **T3, scaling.** Reported at the checkpoint, at 1, 4 and 8 threads beside FFmpeg's at the same counts.

### Gate G5a (milestone 5, first pull request)

The generated streams include recipes whose in-loop filters are off and whose encoder predicts each block from one earlier frame by translation (`filters-off-inter-aom*`: libaom with no lookahead and compound, inter-intra, OBMC, warped and global motion off, at 8 and 10 bits, in 4:4:4, and with random resizing for references of another size). With them come 200 random streams whose tiles are encoded from random symbols against the parser's own reference frames (`write_random_streams`, `crates/coreav-av1/src/tile/tests/inter_streams.rs`), about half of them named `filtered-inter-random-*` with random deblocking levels, sharpness and reference and mode deltas, CDEF strengths, restoration types and unit sizes, and superres in every frame, and half of those with film grain, which inter frames may load from a reference (`update_grain` 0), the others with the in-loop filters off: a key frame, then inter, intra-only and hidden frames, hidden key frames and frames shown again, with order hints that step back as well as forward so that references follow the frame, references of the frame's size and of other sizes from the smallest to the largest scale the limits allow, `frame_refs_short_signaling`, every interpolation filter and dual filter, `use_ref_frame_mvs`, error-resilient frames, primary reference frames, segmentation with the reference and segmentation features loaded from it, global motion parameters of every type coded against the primary reference's, forced screen content tools with `force_integer_mv`, skip and global motion features, delta q and delta lf, lossless frames, and tiles with any `context_update_tile_id`. A stream is kept only when every frame it decodes and shows has final samples; a frame whose tiles were encoded but whose completion fails fails the generator instead of being dropped. The generator fails unless reading them back predicts from references of another size and with each of the ten filter pairs a frame can use (the nine switchable pairs and bilinear), motion field estimation sets positions by projecting a reference that follows the frame (7.9.2), some inter frame is predicted, filtered and upscaled, and some inter frame or frame shown again is given out with film grain. In those streams, as in the `filtered` streams of gate G4, every frame decoded must have final samples and every output frame, those of `show_existing_frame` included, must equal the oracle's MD5. The oracle's `framemd5` is recorded with `-noautoscale`, so a frame whose size differs from the first keeps its own size. A frame given out at its frame header must be one the oracle outputs there, and one the oracle outputs there must be given out. Every frame whose tiles are decoded must report its samples, and a frame shown again must be one the oracle shows again, in the state of the frame the oracle shows.

### Gate G5b (milestone 5, second pull request)

The generated streams add libaom recipes with every compound and inter-intra tool and a lookahead, so frames predict from references before and after them and skip mode is on, with OBMC and warped and global motion off: `filters-off-compound-aom` at 8 and 10 bits and in 4:4:4, and `filtered-compound-aom` with the encoder's in-loop filters at 8 and 12 bits. Each must show `reference_select` and `skip_mode_present` in the oracle's trace. Most random inter streams now enable some of `enable_interintra_compound`, `enable_masked_compound` and `enable_jnt_comp` and set `reference_select` in most inter frames whose references they name, with `skip_mode_present` where skip mode is allowed (5.9.22). The generator fails unless reading them back predicts with every `compound_type` (`COMPOUND_WEDGE`, difference weight, average, inter-intra and distance), with each `interintra_mode`, and with skip mode. The rules of gate G5a apply to all of them: every frame decoded must be final and every output frame must equal the oracle's MD5.

Every output frame must also be the frame the oracle outputs for its temporal unit: the frame the decoder gives out at a frame header must be the one the oracle outputs at that header for that temporal unit, and a frame shown again must be one the oracle shows again there, in the samples state of that frame. When the random frames or streams one seed draws miss a case the generator requires, it draws the batch again from seeds derived from it, so every seed gives a batch that covers each case; the files keep the seed given.

### Gate G5c (milestone 5, third pull request)

The generated streams add libaom recipes with every inter tool on and a lookahead, from a turning source so that the encoder finds global motion: `filters-off-warp-aom` at 8 and 10 bits, and `filtered-warp-aom` with the encoder's in-loop filters at 8 bits and in 4:4:4. Each must show `is_motion_mode_switchable`, `allow_warped_motion` and a global motion in the oracle's trace. Most random inter streams now set `is_motion_mode_switchable` in most inter frames and enable `enable_warped_motion` and then `allow_warped_motion`, and their frames override the frame size less often, so that more references have the frame's size; half of them code global motion for two of three references, more than a translation three times in four; in half of the inter frames of streams with compound prediction, the order hint is chosen so that two references lie at distances whose ratio puts the distance weights' search on an equal product, and most such frames name them; a third of the streams with compound prediction are 4:2:2. The generator fails unless reading them back predicts by local warp and by global warp, the chroma of a warped block by translation, with OBMC from above and from the left in the luma and the chroma planes, a 4:2:2 chroma plane by a masked compound blend, and with distance weights whose search ends at an equal product.

In every stream, generated or published, every frame decoded must be final and every output frame must equal the oracle's MD5, or for a published vector its published MD5, `svt-inter-filters-off` and the other SVT-AV1 recipes included.

### Gate G3 (milestone 3)

The generated streams include recipes whose in-loop filters are off (`FILTERS_OFF` in `scripts/av1_headers.py`): every frame a key frame, at several presets and quantizers, 8, 10 and 12 bits, 4:2:0, 4:2:2, 4:4:4, RGB and monochrome, quantizer matrices, lossless, delta q, 128x128 superblocks, tiles, frame sizes that are not multiples of 8, and screen content tools with palettes and intra block copy from both encoders. With them come 400 random intra frames whose tiles are encoded from random symbols (`write_random_streams` in `crates/coreav-av1/src/tile/tests/random_streams.rs`), for what encoders rarely use: every filter intra mode and intra transform type, 4:2:2 at every bit depth, every quantizer matrix level, extreme quantizer deltas, lossless segments next to lossy ones, and palettes and intra block copy in half of them. The generator fails unless reading the 400 frames back predicts palettes and intra block copy blocks, and reading them with the intra block copy frames at tile and format edges inverse transforms coefficients of all 16 transform types in intra block copy blocks, which carries the flipped and one-dimensional ADSTs to the oracle. A random frame is kept only when its transforms meet the range requirements of section 7.13.2, whose breach leaves the output undefined; the kernels' `conformance` feature reports a breach, for tests only. The oracle's `framemd5` gives each output frame's MD5. In those streams every intra frame must be reconstructed, shown and equal to the oracle's MD5. In every other stream and in the published vectors, each frame whose samples are final must equal the oracle's or the published MD5. Each run prints the number of frames compared and lists every intra frame not compared with its reason, and fails when a stream whose filters are off has no frame compared.

### Gate G2 (milestone 2)

The published test vectors (`tests/vectors.rs`) and the generated streams (`scripts/av1_headers.py compare`) are read through the decoder, which decodes the tiles of every frame (of intra frames only, until milestone 5) and runs each tile's exit process; a tile that fails fails its stream. Each run prints the number of tiles and of intra and inter frames decoded, and fails when no tile was decoded or when a frame's tiles are not decoded; whether a frame is intra comes from its `frame_type`, in the oracle's trace for the generated streams and in the parsed frame header for the published vectors.

### Gate G1 (milestone 1)

On every published test vector and every generated stream: every OBU of every temporal unit parses to its end with its trailing bits as the specification requires; every syntax element read equals the oracle's trace in name, bit position and value, or in name, position and bits where the trace prints a value of its own derivation (a run of bits it reads as one element); tile sizes, which the trace leaves out, must fit their OBU; every frame header's frame, upscaled and render sizes, subsampling, bit depth and tile counts equal the trace's frame summary; and the frames the stream outputs (direct and by `show_existing_frame`, the highest spatial layer of each temporal unit), in order, with their size and pixel format, equal the oracle's `ffprobe -show_frames` list and, for the published vectors, the frame count and sizes that each vector's MD5 list names in its entries (its MD5 values need decoded pictures and wait for milestone 4). Hand-built streams check what conforming streams cannot show: the requirements on frame ids, `showable_frame`, whole frame OBUs and payload ends, and recovery after a lost or broken tile group. The oracle comparison runs on Linux and the MD5 list check on Linux and macOS, on each pull request that touches the crate; header parsing has no pixel work, so the whole set runs in a few minutes.

### Milestone B: the backend

`NativeAv1` (`crates/coreav-backend-av1`) reads each packet as one temporal unit, OBU by OBU, and gives out the last frame the unit shows: the highest spatial layer of the operating point, the frame FFmpeg outputs for the unit. The frame keeps the decoded size (`UpscaledWidth` by `FrameHeight`) in the planar Y'CbCr layout of its bit depth and subsampling, one plane for monochrome, samples above 8 bits in two little-endian bytes; an identity matrix (RGB) stays in that layout with its colour description. The colour description is the container's where it gives one, else the sequence header's `color_config`, with code 2 (unspecified) as none. The sequence headers and metadata of an `av1C` record are read before the first packet and its other OBUs are skipped, so that the backend decodes no frame before the first packet; a record that fails to parse is dropped and the stream's own sequence headers decide. A discarded packet is decoded and gives out nothing.

Limits: the parser's memory budget before each OBU is the boundary's `max_memory_bytes` less the frames waiting to be received and the frame the unit has output so far, and the copy of an output frame is checked with the frames the reference slots hold and the film grain copy it was made from. The boundary's size and `max_frame_bytes` limits are the parser's, so a frame over them is refused when its header is read, before anything is allocated for it, and every output frame is checked again against the frame, decoded and pending limits; the deadline is checked before each OBU, the `av1C` record's included; eight reference frames must be allowed; a failed call ends the session and drops the frames waiting.

The keyframe-only mode (`NativeOptions::keyframes_only`, `Parser::with_keyframes_only`) reads every frame header, so the reference state is the stream's, and decodes the tiles of key frames only. The slots another frame refreshes hold no samples; a unit gives out a frame only when the last frame it shows, directly or again from a slot, is a decoded key frame.

`NativeOptions::threads` decodes several frames at once, up to 16; by default as many as the host has cores. The CLI's `--threads`, and `-threads` before the output of `coreav ffmpeg`, set it. A frame then comes up to one packet per thread later, and the error of a packet comes from `receive_frame` after the frames before it. A caller that receives what is ready after each packet gets the same frames and the same error at every number. The pending limits count the frames the caller could have received, not those the other threads may still be decoding. Those still being decoded when a packet has been read take at most an eighth of `max_memory_bytes`, and the session waits for the others. The next packet can need the whole budget on one thread and is not refused for them, so with threads the memory held can pass the budget by that eighth.

The gate: bar C1 through the boundary, on the published vectors against their MD5 lists (`tests/vectors.rs`, with the keyframe-only mode giving each unit's listed frame or none) and on the vectors and generated streams against the oracle's `framemd5` (`tests/oracle.rs`), both in `av1-conformance.yml`; bar C2 in `av1-corpus.yml` (`scripts/av1_corpus.py`), on the files without Common Encryption, whose samples are not AV1 until decrypted (7 of the 95 AV1 files of corpus v1); bar C4 with the `headers` and `boundary` fuzz targets. The CLI and `tools/decode-oracle` reach the backend with their `native-av1` feature; in `coreav thumbnail` it comes where the policy puts `Native`.

### Bars

| Bar | Set | Threshold |
|---|---|---|
| C1 conformance | streams 1 to 3 above | every shown frame equals the oracle's, in number and order, each with its size, format and MD5; every recorded divergence is checked on each run and fails when it disappears |
| C2 corpus | the unencrypted AV1 files of the registered corpus, by the method of the decode boundary's bar 1 | 100% of streams and frames equal to the oracle |
| C3 kernels | every SIMD kernel against the scalar reference | bit-identical in property tests over every block size, transform, filter and edge value, and in a differential fuzz target per kernel family |
| C4 robustness | every fuzz target of the three crates | in CI on each pull request that can affect them; no crash, hang or out-of-memory report; the workspace's no-panic lints |

## Speed target

The reference is FFmpeg at the pinned revision with its default AV1 decoder and default threads, decoding to raw output on the same host. The target is a wall-clock ratio (CoreAV over FFmpeg) of at most 1.00 on 8-bit and 10-bit 4:2:0 streams at default threads, and at most 1.00 single-threaded.

The default decoder is hand-written assembly, heavily threaded, so the scalar decoder will be several times slower; the target is reached, if at all, with milestones 7 and 8. Two checkpoints are reported before those milestones start, so their size is known: after milestone 6, the scalar decoder's one-thread instruction count and wall clock against FFmpeg on the conformance streams and the corpus's AV1 files, with FFmpeg profiled at function level only; after milestone 7, the same at default threads. Codec measurements are reference numbers taken on GitHub Actions (instruction counts) and a fixed cloud host class (wall clock), never on a development machine.

Before those checkpoints, `scripts/av1_corpus_speed.py` gives the first size of the gap: the first 60 packets of each AV1 file of the registered corpus, decoded by CoreAV and by the pinned FFmpeg with `-threads 1`, both on one CPU of a hosted runner, each file's fastest of three runs. The same script profiles CoreAV and gives each kernel family's share, which orders milestone 8. `av1-corpus.yml` runs it on a manual dispatch with `speed`, and with `baseline` also times and profiles an earlier commit in turn with the branch.

On the corpus's 88 AV1 files (69 of 8-bit 4:2:0, 17 of 10-bit 4:2:0 and 2 of 10-bit 4:2:2), each file weighing the same, the geometric means of the one-thread ratios are:

| Decoder | Time over FFmpeg | Range over the files | Time over the scalar decoder |
|---|---|---|---|
| Scalar kernels | 24.5 | 2.2 to 62.8 | 1 |
| AVX2 inter prediction, blends and CDEF | 6.3 | 1.1 to 16.1 | 0.26 (0.06 to 0.55) |
| The same and AVX2 transforms, deblocking and restoration | 4.0 | 0.8 to 8.0 | 0.16 |
| The same and AVX2 intra prediction and film grain | 3.8 | 0.6 to 7.6 | 0.15 |

The scalar decoder spends its time in block inter prediction (43%), CDEF (22%), the decoder's own filter control (7%), the inverse transforms (4%), loop restoration (4%), deblocking (3%) and the writes of predictions (1%). With the first AVX2 kernels the largest kernel families are the inverse transforms (14%), loop restoration (11%) and deblocking (8%). With those in AVX2 as well, most of the time is in the decoder rather than the kernels: symbol decoding (12%), tile syntax (10%), filter control (10%) and the C library (11%). Of the kernels then still scalar, intra prediction takes 3% and film grain 2%. With both in AVX2 they take 2% and 1%, and the C library 8%. The last two ratios are products of the runs' ratios, 0.26, 0.64 and 0.92. Every decoder showed the same number of frames of each file. The shards ran on hosts with different CPUs, but each file's decoders ran in turn on one host.

After milestone 7 and three more rounds on one-thread speed, the same measurement gives, on hosted runners with 4 virtual CPUs:

| Threads | Time over FFmpeg at the same count | Range over the files | Time over one thread | FFmpeg's |
|---:|---:|---|---:|---:|
| 1 | 2.36 | 0.57 to 3.52 | 1 | 1 |
| 4 | 1.72 | 0.38 to 3.00 | 0.60 | 0.82 |
| 8 | 1.77 | 0.36 to 2.91 | 0.59 | 0.78 |

The four CPUs limit these numbers: 8 threads gain nothing over 4. Decoding frames in flight itself costs one thread 1.008 times the instructions (0.998 to 1.029 over the files) and no time.

The first round removed work the specification describes for every 4x4 position and that whole blocks can share: deblocking decisions, the search for intra neighbours before an inter prediction, the flags of decoded blocks, the writes of the mode info, and the projection and storage of motion vectors. Together they took 25% of the time. Without most of it the decoder runs 0.79 times the instructions (0.50 to 0.98 over the files) in 0.83 of the time (0.55 to 0.99). Of what remains, the largest parts of the decoder itself are symbol decoding (11%), tile syntax (7%) and coefficient reading (5%), and the largest kernel is block inter prediction (11%).

The second round compiles the symbol decoder for each length of CDF array and adapts an array without a branch on the symbol: 0.976 times the instructions and 0.985 of the time (0.92 to 1.04). Two other changes were measured and left out:

- Finding the symbol of a short array by counting the bounds above `SymbolValue`, instead of stopping at the first below it, saves the branch but costs 4.4% more instructions and is no faster.
- Decoding into the samples of frames nothing holds any more saves 2.5% of the instructions, most of them the clearing of new samples, but only 0.5% of the time. The number of page faults, counted for six streams in a Linux container, hardly fell, because the allocator still returned memory to the system between frames.

The third round filters each run of an edge that shares one decision in one call of the deblocking kernel, 16 lines at once, instead of 4 lines a call: 0.960 times the instructions (0.76 to 1.00) and 0.975 of the time (0.80 to 1.05). Over the corpus a run is on average 25 lines long at the edges that allow the 16 sample filter, 14 at chroma edges that allow the 6 tap filter, 9 at luma edges that allow the 8 sample filter and 5 at the rest. The deblocking kernel went from 5.6% of the time to 3.5%.

## SIMD kernels

Milestone 8 replaces kernels in the order of their share of the profile. A family is built when removing all of its time would save at least 2%, and kept when the measured gain is at least 1%.

**Boundary.** The public kernel functions check their arguments as before, then run the AVX2 kernel when the crate is built for x86-64, the `scalar` feature is off and the CPU has AVX2. Otherwise the scalar kernel runs. The decoder crate does not know which one ran. An input outside what a frame header can ask for, such as a CDEF strength above the syntax's range, also goes to the scalar kernel, so the vector code need only be right where the specification's ranges hold.

**Memory.** Every vector load and store goes through six functions of `src/simd.rs`, which take a slice and an index and check the range. A wrong index gives zeros or stores nothing; it cannot reach memory outside the slice. The kernels themselves are safe functions with `target_feature(enable = "avx2")`.

**Block inter prediction** (7.11.3.4) covers references of the frame's own size, at every bit depth; a scaled reference stays scalar. It filters 16 columns at once. Every tap of the specification's subpel filters is even, so for 8-bit samples the taps are halved, fit signed bytes and use the byte multiply-add without saturating; the first rounding shift is one smaller to match. Outer pairs of taps that are 0 are left out, and a whole-sample position only scales. A block whose filter reaches past the picture, or whose vectors would load past the plane, is predicted from a copy with the edges repeated.

**The writes of predictions** (7.11.3.1, 7.11.3.10, 7.11.3.12, 7.11.3.14) cover single, averaged, distance-weighted, masked and inter-intra predictions, overlap blending and the difference weight mask.

**The inverse transforms** (7.13.3) cover every size and type at 8 and 10 bits; 12 bits and the lossless transform stay scalar. The butterfly networks are written once, as a macro both the scalar and the vector code expand. Columns, and rows at 8 bits, run 16 at a time in 16-bit elements, in which the clamp of the butterfly additions is a saturating addition; rows at 10 bits run 8 at a time in 32-bit elements. Rows that hold no coefficient are skipped, and a DCT block with only its first coefficient adds one value. Section 7.13.2 requires that a stream keep the intermediate values in range and defines no output for one that does not. For such a stream every kernel, scalar or not, saturates the values of a transform with a 16-bit range to it, so the same file decodes to the same frames on every CPU. With the `conformance` feature the scalar transforms run after the AVX2 ones, only to report the values that leave the ranges.

**Intra prediction** (7.11.2) covers the Paeth, smooth and directional predictors at every size, angle and bit depth. The edges are prepared by scalar code and lie in arrays with room for a vector to load around them. A directional prediction above 90 degrees is made column by column from the left edge and transposed, then the samples whose position is on the edge above replace theirs. The DC and recursive predictors and chroma from luma stay scalar.

**Deblocking** (7.14.6) filters 16, 8 or 4 lines across an edge at once, in 16 bits. Around a vertical edge it reads 8 samples of each line, or 16 for the 16 sample filter, and transposes them on the way in and out; the scalar kernel runs where they do not all lie in the plane, which no edge of a frame needs. The masks select, line by line, among the unfiltered, narrow and wide results.

**CDEF** (7.15) copies the block and the samples around it to a small buffer in 16 bits, in which a sample that is not available has a value so far from every other that the constraint function gives 0 for it. The filter then has no case for edges. The direction search adds the block's rows, each displaced by its direction, to make the partial sums.

**Loop restoration** (7.17) first copies the block and three samples around it through the get source sample process, so the filters have no case for stripes or picture edges. The Wiener filter runs 16 columns at once with 16-bit intermediates. The box filters run 8 columns at once in 32 bits; their division by `z + 1` is a division of floats, which rounds down to the same quotient for all 256 values of `z`.

**Film grain** (7.18.3) adds the noise 16 samples at once and computes the indexes of the chroma samples into the scaling table the same way. The table is expanded to one entry per sample value first, so the interpolation at 10 and 12 bits is done once per frame. Making the grain and the noise stripes stays scalar.

**How equality is checked (bar C3).** `src/simd/tests.rs` compares each kernel with its scalar one over every block size, filter, fraction and depth. The fuzz targets `inter`, `intra`, `cdef`, `transform`, `deblock`, `restoration` and `grain` do so on inputs the fuzzer chooses. `av1-conformance.yml` runs the tests with `COREAV_REQUIRE_AVX2` set, which makes them fail rather than pass unrun on a CPU without AVX2, and again with the `scalar` feature.

## Risks

- **Size.** AV1 has more coding tools than VP9 or HEVC; inter prediction alone is several pull requests. Each milestone is gated on real streams, so partial work is still verified work.
- **Default CDF tables.** Thousands of constants. They are generated from the specification's own text by a committed script that a workflow reruns, so no table is typed by hand.
- **Oracle blind spots.** The oracle shows frames only after every in-loop filter and film grain. Milestone ordering and generated streams with filters off narrow that gap; the published MD5s anchor the rest.
- **Speed.** Matching hand-written assembly needs SIMD kernels and threading; until milestones 7 and 8 land, the decoder is a correct, slower, opt-in path.

## Decisions

- One crate for syntax and control, one for kernels, one for the backend, as for VP9 and HEVC: the kernel boundary is where SIMD and its `unsafe` will live, so it is drawn from the start.
- Milestone 1's oracle comparison uses `trace_headers` element by element rather than only frame counts and sizes: it checks every syntax element of every header in every stream, which frame lists cannot.
- Large-scale tile decoding is parsed and skipped rather than decoded: nothing CoreAV reads carries it.
- The frame's CDF arrays are generated as one struct from the semantics that name them, rather than written by hand: the struct, its initialization and the list of arrays its loads and saves visit then cannot drift from the specification's list, which has 96 arrays.
- The intra kernels gather their own edges from the plane rather than taking edge arrays: the bounds of every read are then checked in one place, next to the arithmetic a faster kernel will replace.
- Milestone 3 lands every intra predictor in one pull request: a frame equals the oracle's only when each of its blocks does, so a subset of the predictors would give no frame to compare.
