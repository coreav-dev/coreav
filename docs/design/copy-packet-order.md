# Copied packet order

## Goal and scope

Make ordinary ISO video stream copy agree with pinned FFmpeg 9.0.2 at the
packet level, including cross-stream packet order, payload hashes and exact
rational PTS, DTS and durations. The existing writer keeps per-stream samples
but groups them into approximately one-second chunks. That storage policy
can change the order in which a demuxer returns packets from several streams.

Investigate ordinary MP4 copy first, including faststart, explicit audio/video
copy codecs and input-zero stream maps. Use independently generated controls
with distinct video and audio, reordered maps, B-frames, nonzero edit origins
and unequal sample clocks. Determine the pinned binary's ordering and tie
behavior from its outputs, not another implementation's source.

## Boundary

Keep native remux, concat, seeking, audio-only copying and unrelated container
paths unchanged. Do not change copied payloads, per-stream clocks, stream
selection, output metadata or the existing comparison predicate to make a
packet-order difference disappear. If exact behavior cannot be established,
refuse before publication and retain the original-argument fallback.

Reuse the existing two-pass writer and its authoritative output tables.
Any compatibility-only scheduling must drive both chunk offsets in the
header and payload copying from the same policy, include edit-derived decode
origins, use exact rational comparisons, and remain under the existing table
and sample-work budgets. Add no media-sized packet buffer or second parser.
`RemuxOptions::interleave_packets` opts ordinary ISO compatibility copy into
this layout when it keeps several streams including video. Native callers
leave it disabled. Set the existing chunk byte threshold to zero so even an
empty sample owns one chunk, charged against the existing table allowance.
Retain one signed decode origin per table, derived from the final output
edits. No edit means zero; a media edit subtracts its media time; a preceding
empty edit adds its delay in media ticks. The pinned binary then moves the
origin back by the size of the most negative composition offset, read signed
whatever the table's version (`compositionToDTSShift`, ISO/IEC 14496-12
8.6.1.4). Generated tables show that it leaves the last two runs of the table
out. That matters only for a video with a handful of runs, whose packets keep
the order of their stored decode times; the pinned binary guesses some of
those times, and so can order them differently. Inexact delays or unsupported edit
shapes refuse before the header is written, except as described in
[the origin plan](copy-video-origin.md#files-with-edit-lists-beyond-the-simple-model). The existing heap merges these
sample chunks by signed rational DTS, then output track index. Header offsets
and payload copying both consume that same schedule. Cross-products fit in
128 signed bits because starts are 64-bit and media clocks are 32-bit.

Pinned generated controls establish output-track-order ties, including an
audio-first map. For both zero and two B-frames, the initial implementation
has identical per-stream hashes and clocks but a different complete packet
sequence. The compatibility schedule corrects that interleaving without
changing the stream clocks or payloads. The existing one-second chunk layout
remains the native default, including single-stream compatibility copies.

For packet chunks, the sample-to-chunk table is either empty or the single
entry `(first_chunk=1, samples_per_chunk=1, sample_description_index=1)`.
Build that directly rather than repeatedly walking every sample to rediscover
it. Keep the existing chunk iterator unchanged. The shared heap updates its
earliest track in place, repairing once
instead of removing and reinserting a track for every packet. These changes
remove scheduling and table-building work without changing the layout,
packet clocks, tie rule, limits or comparison predicate.

## Verification

Commit this plan before implementation and oracle controls. Demonstrate the
current mismatch, then add a focused regression that observes the complete
ordered packet sequence rather than sorting or grouping it by stream. Assert
payload hashes, counts and exact rational timing independently of container
sizes. Check decoded output and adjacent stream/format metadata as well.

Exercise default and explicit maps, audio-first maps, unequal clocks, ties,
B-frames, single-stream controls, faststart and atomic failure/fallback.
Preserve native remux bytes and existing unrelated tests. Run the affected
CLI and writer suites, formatting, Clippy, public-text and shape checks, and
the canonical similarity guard at the final public head. This is a generated
development reproduction, not a rerun or update of frozen coverage results.

Refs coreav-dev/coreav#25.
