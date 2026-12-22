# coreav-kernels-av1

The pixel kernels of CoreAV's AV1 decoder (`coreav-av1`): the inverse transforms, the intra and palette predictors, block inter prediction, the in-loop filters (deblocking, CDEF and loop restoration), superres upscaling and film grain synthesis, written from sections 7.11.2 to 7.11.5, 7.13, 7.14.6 to 7.17 and 7.18.3 of the AV1 Bitstream & Decoding Process Specification (version 1.0.0 with Errata 1).

## Read this first

**These kernels are part of an opt-in decoder that is not part of a default CoreAV build.** CoreAV's default AV1 path is unchanged: dav1d in the sandboxed decoder worker (`docs/design/av1-decoder.md`, "Packaging: opt-in").

## How it is built

- **Pure arithmetic.** A kernel holds no decoder state and reads no bitstream. It works on a plane view (`PlaneMut`) and returns `None`, writing nothing, when the samples it would touch are outside it.
- **Bounded.** Every input is typed to the domain the specification gives it (`BitDepth`, `TxSize`, `TxType`, `IntraMode`), and the coefficients are clamped to the range the dequantization process produces, so no input makes the arithmetic overflow.
- **Scalar first.** These are the reference kernels. Faster ones come later and are compared with them bit for bit (`docs/design/av1-decoder.md`, milestone 8).
- **Conformance, for tests.** The `conformance` feature makes `conformance_broken` report a transform that stored a value outside a range section 7.13.2 requires of a conforming stream. Test tools use it to keep only streams whose output the specification defines; a decoder build leaves it off.
- **Clean room.** Written from the specification only; its constants are read from the specification by `crates/coreav-av1/tools/gen_tables.py`.
