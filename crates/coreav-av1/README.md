# coreav-av1

An AV1 decoder in Rust, written from the AV1 Bitstream & Decoding Process Specification (version 1.0.0 with Errata 1).

## Read this first

**This decoder is opt-in and is not part of a default CoreAV build.** CoreAV's default AV1 path is unchanged: dav1d in the sandboxed decoder worker. The CLI will reach this decoder only through a non-default `native-av1` feature, added with its backend (`docs/design/av1-decoder.md`, "Packaging: opt-in").

## What it does today

It is being built in milestones (`docs/design/av1-decoder.md`, "The plan, in milestones"). `Parser::read_obu` reads one OBU at a time in the low-overhead format (section 5): OBU headers with operating-point selection, sequence headers, the complete uncompressed frame header with the reference state it reads and writes (sections 7.20 and 7.21), tile group and tile list headers, and metadata OBUs. It says which frames a stream shows and at what size. It decodes the tiles of intra frames, reconstructs their samples, palettes and intra block copy included, and deblocks them and applies CDEF, with the kernels of `coreav-kernels-av1`; `Parser::picture` gives them out when no loop restoration, superres upscaling or film grain, which it does not apply yet, would change them.

With tracing on, it records every syntax element it reads with its bit position, width and value. `examples/headers.rs` prints that record, and `scripts/av1_headers.py` compares it with the pinned FFmpeg's `trace_headers` output on AOM's published test vectors and on generated streams (gate G1).

## How it is built

- **Sans-IO.** It takes bytes and returns what they hold. It opens no files, reads no environment and starts no threads.
- **Limits.** Every parser takes `Limits`; a frame over them is refused when its header is read.
- **Safe Rust.** The crate is `forbid(unsafe_code)`, and hostile input gives an `Error`, never a panic.
- **Clean room.** Written from the specification only; the specification's section numbers are in the code.

## Tests

- `cargo test -p coreav-av1` runs the unit tests, the doctest and the manifest check.
- The published vectors are not committed. `python3 scripts/av1_headers.py fetch --out DIR` downloads the ones `tests/data/vectors.json` names and checks their SHA-256; then `COREAV_AV1_VECTORS=DIR cargo test -p coreav-av1 --test vectors -- --include-ignored` reads every vector and compares the frames it outputs with its published MD5 list.
- `.github/workflows/av1-conformance.yml` runs both, and the oracle comparison, on each pull request that touches the crate. It compares the frame MD5s of every reconstructed intra frame of the generated streams that loop restoration, superres and film grain leave unchanged with the oracle's (gates G3 and G4).
- `fuzz/` holds the `headers` fuzz target, run by CI like every other.
