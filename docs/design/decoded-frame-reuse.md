# Reuse decoded frame storage

The CLI and transcode should publish the same bytes without allocating new packed H.264 or HEVC planes for every frame. The CLI also clones CPU pictures and allocates a second packed output buffer for every raw frame.

## Ownership

Keep one bounded packed-picture pool per native H.264 or HEVC decoder. Both use `coreav_decode::picture_pool::Pool`. A picture owns its writable planes exclusively. Dropping it returns its storage through a weak recycler handle, including after asynchronous encoder writes. CPU picture clones remain independent deep copies and do not inherit the return handle, except that clones of a shared HEVC picture share its memory (see below). A picture may outlive its decoder.

The pool reuses only matching geometry and format. Every visible row is overwritten before publication. Retained frames never block decoding; when all managed storage is in use, allocation falls back to the existing fallible path without adding an admission rule.

The pool manages at most `threads + 2` pictures. Its live and idle pixel capacities together cannot exceed `min((threads + 2) × packed frame bytes, max_pending_bytes)`. Idle capacity also shares that bound with pending frames: it may use only what the frames still in the output queue leave free. With several threads, the HEVC decoder stops counting a late frame against the pending limit before the consumer receives it. The pool still counts that frame while it is queued. Retained consumer frames never reduce frame admission; unmanaged allocation remains available when all managed slots are occupied. The codec's separate `max_memory_bytes` accounting is unchanged and does not include this cache. Evict idle storage on geometry changes and budget reductions. Keep cumulative decoded-byte and pending-frame charges unchanged. One-IDR decoding does not retain a cache.

The native HEVC decoder charges an output picture to `max_memory_bytes` from the time it is prepared until the consumer receives it, whether its storage is new or reused. Idle storage is not charged, as in H.264. A prepared picture can hold samples of an earlier one until it is filled, so only filled pictures are returned; after a failure the decoder drops the others.

After a burst, up to `threads + 2` idle packed frames may remain resident until reuse or decoder destruction. Previously those packed buffers were freed when consumers dropped them.

The CLI consumes CPU pixels rather than cloning them and writes raw picture rows directly through the existing file and pipe writers. PNG and BMP encoding remain unchanged. Shared-memory reads, sandboxing, encoder queues, decoder kernels, release allocators and build defaults stay unchanged.

## HEVC pictures shared without a copy

The native HEVC decoder hands out most 8-bit pictures without copying them. The frame and the decoder refer to the same samples, and the memory is freed or reused when neither needs it.

**Frame type.** `Plane::shared(owner, range, stride)` makes a plane over bytes that a reference-counted owner keeps. Reading works as for any other plane. Clones share the memory. `Picture::row_mut` copies the plane before it writes, so a writer never changes what the decoder or another clone reads. No unsafe code is involved.

**Which pictures.** A picture is shared when its rows lie in memory as a copy's rows would:

- 8-bit samples. Samples of 10 bits are stored as `Vec<u16>`, which safe Rust cannot view as bytes.
- No cropping at the left, right or top. Cropping at the bottom only makes the planes end earlier. Rows with padding would have to be gathered by the writer, which moves the copy instead of saving it.

Every other picture is copied into the pool above.

**A held frame never changes.** The decoder's planes are `Arc<Vec<_>>` and are written only through `Arc::get_mut`, which fails while a frame refers to them. A released picture whose samples a frame still shares waits in a short list. The next picture takes it back once the frame is gone, and the list drops it when three pictures have started without that. Waiting for two pictures was too short for streams with reordered pictures: their buffers were freed and allocated again. Waiting for four raised the peak memory of a caller that keeps every frame above that of copying.

**Memory.**

- A shared frame counts from the moment its picture is admitted until its last plane is dropped, including planes of clones. A picture is shared only if all of these frames and the decoder's charged memory fit in `max_memory_bytes` together. Otherwise it is copied. Held frames without hidden rows therefore never cause a refusal, just as held copies do not.
- A frame waiting in the output queue is charged to `max_memory_bytes` like a copy, plus 136 bytes for its reference counts. A caller that lets many frames queue before it receives any can therefore reach the limit slightly earlier than with copies.
- The list of released pictures is part of the reconstruction cache, which is dropped before a picture is refused for memory.
- Rows hidden by cropping stay allocated with the frame, and a copy would not hold them. They stay charged to `max_memory_bytes` until the frame is dropped, and those of all held frames together may take no more than one packed frame. So that this charge rarely refuses a picture that copies would leave room for, a cropped picture is shared only while 34 times its samples would still fit: sixteen references, the current picture and three waiting for reuse, with their block data. Below that it is copied. The room does not cover a later, larger size or the decoder's other memory. A caller that holds cropped frames can then need a higher limit than with copies: 22,528 bytes more of 120.9 MB when 1080p with 8 hidden rows is followed by 4K, and always less than 3% of the limit. A picture with half its rows hidden can still take more memory shared than copied, up to 1.12x in total at 1080p, within the limit.
- Idle copies are freed when a picture is shared. They are not charged, and a decoder that switches between copies and shared pictures near the limit would otherwise hold both.

A caller that keeps every frame therefore gets shared frames up to the limit and copies after it.

**Other decoders.** The AV1 decoder keeps each 8-bit plane in one buffer with rows padded to 64 samples, so it could share pictures of widths such as 1280, 1920 and 3840 in the same way. The H.264 decoder could do so on one thread. With several threads it splits reference pictures into separately allocated bands. Neither is implemented.

## Verification

For shared HEVC pictures, hold and overwrite frames over a whole stream at 1 to 16 threads and compare every frame with its copy. Sweep the memory limit with a caller that keeps every frame: the frames and the refusal must equal those of a decoder that copies.

Add deterministic allocation regressions and retained-frame, clone, geometry-change, teardown and budget tests. Existing raw file, pipe and YUV4MPEG tests must preserve every sample. Check transcode packet identity against the unchanged baseline, not only decoded pixels.

Run Linux reference measurements only on GitHub Actions. Recreate the three existing lossy 480p, 720p and 1080p inputs and verify their raw hashes. Interleave baseline and candidate CLI calls for musl and glibc, with the decoder example and pinned FFmpeg as controls. Record elapsed, user and system time, page faults, and separate mmap/munmap traces. Include one inexpensive H.264-to-AV1 comparison. These are reference numbers without acceptance bars; results are recorded separately after the code merges.
