# coreav-kernels-av1

The pixel kernels of CoreAV's AV1 decoder (`coreav-av1`): the inverse transforms, the intra and palette predictors, block inter prediction, the in-loop filters (deblocking, CDEF and loop restoration), superres upscaling and film grain synthesis, written from sections 7.11.2 to 7.11.5, 7.13, 7.14.6 to 7.17 and 7.18.3 of the AV1 Bitstream & Decoding Process Specification (version 1.0.0 with Errata 1).

## Read this first

**These kernels are part of an opt-in decoder that is not part of a default CoreAV build.** CoreAV's default AV1 path is unchanged: dav1d in the sandboxed decoder worker (`docs/design/av1-decoder.md`, "Packaging: opt-in").

## How it is built

- **Pure arithmetic.** A kernel holds no decoder state and reads no bitstream. It works on a plane view (`PlaneMut`) and returns `None`, writing nothing, when the samples it would touch are outside it.
- **Bounded.** Every input is typed to the domain the specification gives it (`BitDepth`, `TxSize`, `TxType`, `IntraMode`), and the coefficients are clamped to the range the dequantization process produces, so no input makes the arithmetic overflow.
- **Scalar and AVX2.** The scalar kernels follow the specification's text and are the reference. On x86-64, the inverse transforms of 8- and 10-bit video, the smooth, Paeth and directional intra predictors, block inter prediction, its blends, deblocking, CDEF, loop restoration and the adding of film grain run as AVX2 kernels when the CPU has it, bit for bit equal to the scalar ones (`docs/design/av1-decoder.md`, "SIMD kernels"). The `scalar` feature leaves them out.
- **Unsafe code in one module.** Only the private `simd` module uses it, for bounds-checked vector loads and stores and for calling AVX2 functions after detection (`docs/unsafe-sites.md`).
- **Comparison, for tests.** The `test-support` feature adds `without_simd`, which runs the scalar kernels in a build that has both.
- **Conformance, for tests.** The `conformance` feature makes `conformance_broken` report a transform that stored a value outside a range section 7.13.2 requires of a conforming stream. Test tools use it to keep only streams whose output the specification defines; a decoder build leaves it off.
- **Clean room.** Written from the specification only; its constants are read from the specification by `crates/coreav-av1/tools/gen_tables.py`.
