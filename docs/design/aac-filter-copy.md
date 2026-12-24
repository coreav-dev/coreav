# AAC bitstream filter on a join

## Problem

Commands that join MP4 files often carry `-bsf:a aac_adtstoasc`. The filter removes the ADTS header of an AAC packet and supplies the AudioSpecificConfig instead, as described in the [public FFmpeg bitstream-filter documentation](https://ffmpeg.org/ffmpeg-bitstream-filters.html#aac_005fadtstoasc). AAC in a well-formed MP4 file has no ADTS headers and already has its AudioSpecificConfig, so there the filter does nothing: the pinned FFmpeg 9.0.2 writes the same file with and without it.

## Decision

`-bsf:a aac_adtstoasc` on the output of a join from MP4 files to MP4 is accepted, and the join is the one written without it. The option has no effect when no audio is selected, as in FFmpeg.

Four inputs are refused and reach fallback, because the filter does not leave them as they are:

- **Audio other than AAC**, also when the AudioSpecificConfig of an AAC sample entry names it. The filter is taken for the object types CoreAV reads as AAC: Main, LC, SSR, LTP, LD and ELD (1 to 4, 23 and 39 in ISO/IEC 14496-3 table 1.17), alone or as the core of HE-AAC. Every other type is refused. FFmpeg fails with an error on some of them, such as MPEG-1/2 Audio Layers I to III (32 to 34) and ALS (36), and copies others, such as USAC (42).
- **AAC without a readable AudioSpecificConfig** in its `esds` box. FFmpeg then expects every packet to start with an ADTS header, and drops those that do not, where the join without the filter keeps them.
- **An AAC packet that starts with an ADTS sync word**, twelve one bits (ISO/IEC 14496-3 1.A.3.2.1). FFmpeg reads it as an ADTS header, and drops or shortens the packet. The first two bytes of every audio packet are read while the join lists its inputs. In the object types whose packets are `raw_data_block()`s, AAC LC among them, a packet that starts with these bits ends before its first channel (`ID_END`, 4.5.2.1), so no valid packet is refused. The error-resilient types, such as AAC LD, have another syntax without that element; a packet of theirs that starts with these bits is refused too.
- **An AAC packet shorter than two bytes.** FFmpeg calls it too small and drops it, though the single byte `E0` is a valid `raw_data_block()` with nothing but `ID_END`.

`JoinCompatibility::aac_adtstoasc` asks the join for the three AAC checks. They run before anything is written.

A join with the filter that fails, because a file of the list is missing, damaged or of another container, reaches fallback too, also when the native H.264 encoder is selected. FFmpeg can still write a file from such a list, and from an MP4 file followed by an MPEG-TS file the filter changes it. The same list without the filter keeps the exit codes of [compat-cli.md](compat-cli.md).

Other filters, other spellings (`-bsf:a:0`, a filter list, filter options), the option before the input, and a copy that is not a join are not covered and reach fallback.

A join differs from the file FFmpeg writes in the ways [join.md](join.md) lists. The filter neither adds to them nor removes them.

## Verification

`crates/coreav-cli/tests/ffmpeg_aac_filter.rs` compares the join with the filter to the pinned FFmpeg's, with and without audio, and requires the same bytes as the join without it. It covers non-AAC audio, an AudioSpecificConfig that names MPEG-1 Layer III, a file without an AudioSpecificConfig, a packet with an ADTS sync word in a later file, an MP4 file followed by a missing one or by one of another container, and the spellings that are not covered: strict-safe mode exits 4 and leaves the destination alone, and fallback writes FFmpeg's exact file. The lists that fail also run without the filter, and are not handed to FFmpeg. `crates/coreav-cli/tests/native_h264_cli.rs` has a failing list with `--native-h264-encoder`. A second test gives a file each audio object type and requires a refusal of all but those above. A third changes single packets, in either file and at several places, and requires a refusal exactly where the filter changes FFmpeg's file.
