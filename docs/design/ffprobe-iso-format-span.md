# ISO ffprobe format spans

## Goal and scope

Match pinned FFmpeg 9.0.2 for the format duration printed by full JSON
format/stream reports and duration-only default or CSV requests. The format
bit rate follows from the same duration. Keep stream timing, native probe
durations, packet timestamps and native copy behavior unchanged.

The compatibility adapter currently excludes data streams from its earliest
start and latest end when audio or video exists. Existing diagnostic captures
include data/timecode tracks whose earlier start or slightly later end is
reflected in the reference format duration but not the adapter's span.
Metadata participation is a compatibility rule, not an ISO duration definition.

Pinned controls establish independent start and end rules. Every known stream
start contributes, including an ancillary stream whose end is excluded. Take
the maximum audio/video end and the maximum ancillary end separately; use the
latter only when it is less than one second after the former. At exactly one
second it is excluded. This is an aggregate decision: a far ancillary end also
prevents a nearer ancillary end from extending the audio/video bound, regardless
of track order or whether the ancillary streams are data or subtitles. Without
a known audio/video end, use the ancillary bound. Round each reported start and
duration to microseconds before adding them, preserving the current rounding.

A valid-picture control with audio/video ending at 2 seconds and timecode
ending at 2.5 seconds reports 2.5 seconds even with a stale 20-second movie
header. A 3-second timecode end instead reports 2 seconds. With audio/video
starting at 0.5 seconds, a timecode start at zero still gives a zero format
start even when its far end is excluded. Mixed subtitle/data controls and
reversed track order confirm that the cutoff is applied to the combined maximum.

In a movie with an `mvex` box an ancillary stream can be stated without a start,
also where no fragment follows the movie box, because `ffprobe` states the
streams after it has read only some packets. It reads in listing order until
every audio and video stream had a packet and
every video stream without samples in the movie box had 21, or 41 in a time
base coarser than 1/2,000 s. Chapters are never read as packets, so a chapter
track of such a movie never has a start. A stream without one does not
contribute a start, is printed with the start and duration of the format, and
extends the duration only where its own is less than one second longer. In a
movie without `mvex` the same holds for a chapter track without an edit list;
one with an edit list starts where that says. Files with the iTunes gapless tag
keep the track's own start: `ffprobe` then states a start of 0 for the audio
too, and CoreAV states the priming. A
control with 20 pictures before the subtitle gives a start of 0 s, and one with
21 the start of the video. At 1,500 ticks per second the counts are 40 and 41.
It also stops once it has read 5,000,000 bytes of packets: a subtitle after
4,999,185 bytes counts, and one after 5,021,140 bytes doesn't. CoreAV looks at
no more than the first 256 packets of an audio or video track and the first of
any other, because a file can state millions that are due together. Where more
than 5,000,000 bytes of video come before the first audio packet, `ffprobe`
states the audio without a start too. CoreAV still counts that audio, so it
keeps the audio before the video.
`unread_text` applies this rule. A copy that cannot subtract the resulting
start keeps the times it has without this rule.

## Fragmented files with an edit list

`ffprobe` doesn't cut the samples of fragments to their edit list. In a file with only video and AAC, MP3, Opus, FLAC, ALAC, AC-3 or E-AC-3 audio, when every sample of a track is in fragments:

- A video track starts with its first packet, before 0 where the edit list starts inside that frame, also when a later packet is shown earlier. So does audio other than AAC, whose decoder drops what comes before 0.
- A video or audio track lasts as long as its samples, plus the decode time of its first fragment. The edit list shortens nothing.
- With segment indexes (`sidx`), it lasts to the end of the last index that describes it, or to the end of the fragments after that index that `ffprobe` reads before it states the streams, where that is later. It reads the fragments before the last index of any track, which matters where each track has its own fragments (`-movflags separate_moof`), and until it has a packet of every audio track and 21 of the video, or 41 in a time base coarser than 1/2,000 s. When no last index reaches the last fragment, or a track has none, it reads every fragment, and the samples count. With `-show_packets`, `-show_frames`, `-count_packets` or `-count_frames` it has read every fragment before it prints the streams, so the samples count there too, but the format keeps its duration.

A track with samples in the movie box too starts where its edit list says, and lasts as long as all its samples.

These rules were found on 460 files with edit lists changed by hand, about 4,200 files that `ffmpeg` fragmented in 16 ways, 1,608 DASH files of up to 200 frames, and 3,240 files with the tracks in shared and separate fragments. CoreAV keeps other values in these cases:

- The index of a video with reordered frames can end past every sample, and `ffprobe` then prints that end. CoreAV prints the length of the samples ([KD-FF9-FIXTURE-SIDX-DURATION](../known-divergences-ffprobe9.md#kd-ff9-fixture-sidx-duration)).
- `ffprobe` moves the presentation times of a fragmented track with negative composition offsets, such as `-movflags cmaf` writes, later by the largest of them. ISO/IEC 14496-12 8.6.1.3 adds the offset to the decode time and nothing else, so CoreAV doesn't.
- A file that also has any other track, such as PCM, G.711, text, chapters or a time code, keeps all its times as the edit lists give them. `ffprobe` has further rules for each of these tracks, and new times for the video alone made some format durations wrong that were right.
- A file with a malformed index after its first fragment, or one over a limit on box size, work or memory, keeps all its times too. Nothing else needs those indexes, so such a file can still be probed, copied and encoded.
- In a file whose first segment is missing, `ffprobe` starts AAC at the time of the first fragment. CoreAV starts it near 0, where the edit list says.
- With `-movflags frag_every_frame`, some samples have a duration of 0, and `ffprobe` takes the time from the next fragment's `tfdt`. CoreAV adds up the durations and prints a shorter one.
- With `-read_intervals`, the fragments that `ffprobe` reads depend on the interval. CoreAV prints the durations it prints without packets.

`printed_spans` applies this to what `coreav ffprobe` prints. Copies and encodes are planned with the times the edit list gives, so no command changes its output or moves to FFmpeg because of it.

## Design boundary

Use the already reported stream kinds, time bases, starts and durations in the
existing format-span owner. Establish the exact participation rule with the
pinned binary before changing it; do not assume that every ancillary stream
end contributes. Distinguish stream-derived timing from a stale or coarsely
rounded movie header with independent generated controls.

Keep the existing report format bounds for stream-copy planning and attached
picture timing. Store only the three typed format-timing values for the
ffprobe output boundary, using the same timing-value builder. Only the format
writer consumes this override, so seek origins, concat placement and stream records do not
inherit the output correction. A data stream starting before video otherwise
changes the shared report's seek origin and the bytes of a one-second copy.
The copy regression pins those bytes to the unchanged implementation.

Non-timing format fields have one owner: the completed report. In particular,
cover pictures are added after the initial format record is built and update
its stream count. A duplicate format snapshot would miss that update. The
timing override cannot carry a stream count, and emission overlays only its
three named values on the completed record. Cover-art regressions check the
emitted count against the listed streams and pinned JSON/default/CSV output.

Outside the rules for fragmented files above, the change must not add source reads, sample scans, metadata parsing, budgets
or codec admission. Do not change stream duration selection, subtitle codec
classification, fragment-origin behavior or comparison policy. Keep the oracle
pin, command rows, known divergences, baselines and thresholds unchanged.

## Verification

Before choosing the group, check current main's feature-gated CLI library
fixtures and all-target Clippy. Commit this plan before implementation.

Generate valid-picture controls that vary ancillary data/timecode starts and
ends independently of audio/video and the movie header. Include near and far
ends, a one-second boundary, equal ends, missing timestamps, different time
bases, audio/video-only and data-only controls. Confirm the pinned rule rather
than applying a filename, codec-name or observed-value exception.

Add focused regressions that fail before the change. Compare complete selected
duration output and exit status for JSON, default and CSV writers, and check
the dependent format bit rate. Keep stream values and raw/native-copy results
identical on controls. Use only generated inputs and size/SHA-256-verified
non-holdout development reproductions; limited diagnostics are not a refreshed
scoreboard or a held-out or judged run.

Run affected CLI/ISO tests, feature-gated fixtures, Clippy, formatting, public
text checks and the canonical exact-head similarity guard. Independent review
and final approval remain required.
