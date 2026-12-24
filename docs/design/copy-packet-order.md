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
empty edit adds its delay in media ticks. Inexact delays or unsupported edit
shapes refuse before the header is written, except as described in
[the origin plan](copy-video-origin.md#files-with-edit-lists-beyond-the-simple-model). The existing heap merges these
sample chunks by signed rational DTS, then output track index. Header offsets
and payload copying both consume that same schedule. Cross-products fit in
128 signed bits because starts are 64-bit and media clocks are 32-bit.

The pinned binary also moves decode times back by the size of the most negative
composition offset (`compositionToDTSShift`, ISO/IEC 14496-12 8.6.1.4), and the
schedule does the same. The stored times do not change. Generated files show
these rules:

- Offsets are read signed whatever the version of the table.
- The last two entries of the source's table do not count. They are counted as
  stored, before the writer merges equal neighbors, and entries of no samples
  are among them, although their offsets move nothing. A table whose most
  negative offset stands only there moves nothing. The pinned binary then
  guesses some decode times and so can order the packets differently.
- An offset of -2^31 moves by 2^31 - 1.
- Offsets of movie fragments do not count, and fragment samples are not moved.
  In a file with samples in the movie box and in fragments, only the first ones
  move.
- `-f concat` moves the samples of each input by that input's shift.

The shift therefore comes from each source's own table, never from the output's.
Two kinds of joins keep the order of the stored times and can differ from the
pinned binary:

- H.264 beside AAC with encoder delay. The audio is ordered from 0 whatever its
  edits, so the video is not moved either. The pinned binary orders these
  packets by decode time in their own file, which is negative for the encoder
  delay, plus the start of that file in the output, less the start of the whole
  output. Each of the last two is rounded from microseconds to the stream's
  clock. All 214 native joins of a generated set differ in order for this
  reason, and only the order in the file is affected, not the times.
- Joins with a file whose video is all in fragments. When that video starts
  after 0, the pinned binary can place the next file later than the join does,
  so moving its samples would not give the same order.

In a version 0 table, offsets meant as negative are large positive ones (ISO/IEC
14496-12 8.6.1.3). The copy keeps them so. The pinned binary reads them as
negative and leaves out leading video that this puts before the edit list's
start; the packets it keeps have the same order.

Compare the order in the file, by packet position. `ffprobe` returns packets of
two streams in another order when their decode times are over about a second
apart, which a large shift causes.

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
