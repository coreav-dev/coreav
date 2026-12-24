# AAC bitstream filter on a join

## Problem

Commands that join MP4 files often carry `-bsf:a aac_adtstoasc`. The filter removes the ADTS header of an AAC packet and supplies the AudioSpecificConfig instead, as described in the [public FFmpeg bitstream-filter documentation](https://ffmpeg.org/ffmpeg-bitstream-filters.html#aac_005fadtstoasc). AAC in MP4 has no ADTS headers and already has its AudioSpecificConfig, so there the filter does nothing: the pinned FFmpeg 9.0.2 writes the same file with and without it.

## Decision

`-bsf:a aac_adtstoasc` on the output of a join from MP4 files to MP4 is accepted, and the join is the one written without it. The option has no effect when no audio is selected, as in FFmpeg.

Two inputs are refused and reach fallback, because the filter does not leave them as they are:

- **Audio other than AAC.** FFmpeg fails with an error.
- **An AAC packet that starts with an ADTS sync word**, twelve one bits (ISO/IEC 14496-3 1.A.3.2.1). FFmpeg reads it as an ADTS header, and drops or shortens the packet. `JoinCompatibility::refuse_adts` reads the first two bytes of every audio packet while the join lists its inputs, before anything is written. A `raw_data_block()` that starts with these bits ends before its first channel (`ID_END`, 4.5.2.1), so no valid packet is refused.

Other filters, other spellings (`-bsf:a:0`, a filter list, filter options), the option before the input, and a copy that is not a join are not covered and reach fallback.

A join differs from the file FFmpeg writes in the ways [join.md](join.md) lists. The filter neither adds to them nor removes them.

## Verification

`crates/coreav-cli/tests/ffmpeg_aac_filter.rs` compares the join with the filter to the pinned FFmpeg's, with and without audio, and requires the same bytes as the join without it. It covers non-AAC audio, a packet with an ADTS sync word in a later file, and the spellings that are not covered: strict-safe mode exits 4 and leaves the destination alone, and fallback writes FFmpeg's exact file.
