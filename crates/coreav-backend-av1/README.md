# coreav-backend-av1

CoreAV's AV1 decoder (`crates/coreav-av1`) behind the decode boundary, in safe Rust and in the calling process.

This backend is opt-in and is never linked by a default or release build; the default build decodes AV1 with dav1d. See `docs/design/av1-decoder.md`, "Packaging".

`NativeAv1` accepts every AV1 profile, bit depth and chroma format. One packet is one temporal unit; it gives out the last frame the unit shows, the highest spatial layer of the operating point, with the packet's timestamp. The `av1C` record's OBUs are read before the first packet. Its keyframe-only mode decodes key frames only: a temporal unit gives out a frame only when the last frame it shows, directly or again from a slot, is a decoded key frame. Every decode-boundary limit is checked; a failed send is terminal and drops pending output.
