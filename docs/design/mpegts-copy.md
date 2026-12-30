# H.264 and AAC copy into MPEG-TS

`coreav ffmpeg -i in.mp4 -c copy -f mpegts out.ts` copies one H.264 stream and at most one AAC-LC stream of an MP4 file into a transport stream. The packets read back from it, their bytes, times, durations, flags and order, are those of the pinned FFmpeg 9.0.2, with three exceptions: the time of audio after a gap and of a file cut inside its last audio frame ("Times and order"), and the place of the last audio ("Transport packets"). The output is written as the source is read, so memory grows only with the sample tables of the file.

## What is copied

| Property | Copied | Refused, and left to FFmpeg |
|---|---|---|
| Streams | One H.264 video, with at most one AAC audio | Other codecs, two streams of a kind, no video |
| Container | A whole local MP4 or MOV file | Fragments, lists, seeks, limits, other inputs, a title or provider that a service cannot have ("The service"), `.m2ts` |
| Edit lists | One media edit that starts at a frame of the video, after an empty edit or not | Edits that start between two frames, skip a keyframe or hide whole frames at the end; several edits |
| H.264 | One SPS and one PPS in `avcC`, the same everywhere | Parameter sets that change |
| AAC | LC, one or two channels, a rate ADTS has an index for | HE-AAC, more channels, a program config element |
| Times | Any start | A frame shown before its decode time, times past 2^33 ticks |

`-bsf:v h264_mp4toannexb` is accepted. The copy always converts, so it changes only where parameter sets repeat ("H.264 bytes"). A refusal leaves the destination alone, also when it comes from a late sample: the output is written beside the destination and moved into place at the end.

## Times and order

FFmpeg's observed behavior, reproduced because every packet read back depends on it:

- The start of the file is the earliest start of its audio and video, copied or not, in whole microseconds. Another stream sets it where it starts less than one second before them. It is rounded to ticks of each track and subtracted there, and an empty edit is rounded to ticks of its track too. Only then is a time rounded to the 90 kHz clock.
- The output starts at 126,000 ticks (1.4 s), where the earliest decode time stands if it is before the start of the file, and else the start of the file.
- An edit list hides frames; it does not remove them. Hidden video is written, and hidden audio from one second before the edit's start. Of an audio that ends before that, the last frame is written.
- An edit that starts between two frames is left to FFmpeg, which moves the video to its start but not the audio.
- Packets are written by decode time, the video first when two are equal. Every video packet is one PES packet.
- Audio frames share PES packets, and only the first has a time. The others follow it without a gap. A PES packet ends when the next frame, with its 7-byte ADTS header, would take it past 2,930 bytes, or starts 0.35 s or more after its first one. It is written then, so it follows the video packets before that frame.

**Audio after a gap differs from FFmpeg.** Where a frame starts later than the frames before it last, it starts a PES packet and so has its own time, as H.222.0 2.7.5 requires after a decoding discontinuity. FFmpeg keeps such a frame in the same PES packet, and a reader then places it and the frames up to the next stated time too early, by up to the 0.35 s that a PES packet spans. Gaps of this kind come from cut or dropped audio, and from files that FFmpeg writes with `-use_editlist 0`, whose first audio frame lasts longer than its samples. Rounding is not a gap: a frame may be late by one tick of the file's clock and two of 90 kHz. A frame that starts before the end of the frames ahead of it stays in their PES packet, as with FFmpeg, and a reader places it at that end.

**A cut inside the last audio frame differs too.** With `-ss 1.995 -c:v libx264 -c:a copy` and 2 s of audio, the audio from before the cut is all that the file has, and it starts about a second before the video. FFmpeg warns of times that do not increase and squeezes that audio into 43 ms, which moves the video to the start. Here both streams keep the times of the source.

Where every stream starts late, the audio can be two ticks (0.02 ms) later than FFmpeg's. This was seen only in files written with `-use_editlist 0 -avoid_negative_ts make_non_negative`.

At 44.1 kHz a frame is 2,089.8 ticks long, so a reader computes other times for the frames of a PES packet when they are grouped in another way.

## H.264 bytes

- A sample without an access unit delimiter gets one in front (`00 00 00 01 09 f0`). H.222.0 2.14.1 requires it.
- In a sample without parameter sets of its own, SPS and PPS go before the first IDR slice or buffering period SEI, whichever comes first.
- With a buffering period right after an IDR picture they are not written, or with `-bsf:v h264_mp4toannexb` in front of the sample.
- The first NAL unit, every SPS and PPS and the unit after sets in front of a sample have a 4-byte start code, the others one of 3 bytes.

## Transport packets

Program 1, PMT PID 0x1000, video PID 0x100 with the clock (PCR), audio PID 0x101. PAT, PMT and SDT come first and are repeated. The clock is 0.7 s behind the decode time of the video packet that carries it.

### The service

FFmpeg names the service in the SDT (EN 300 468 6.2.33) after the tags of the file, whose names count in any case, and so does this:

- The name is the tag `service_name`, else `title`, else `Service01`. The provider is the tag `service_provider`, else `FFmpeg`. In an MP4 file the two `service_` tags are keyed ones (`-movflags use_metadata_tags`) or free-form items of iTunes (`----`).
- ASCII text stands as it is. Other text is UTF-8 after the byte 0x15 (Annex A, table A.3).
- With long names the table takes two transport packets.

The language descriptor of the audio (H.222.0 2.6.19) has the type 2 where the source marks it as hearing impaired, else 3 where it is visual impaired, else 0, as FFmpeg writes it. Where the file leaves the language open, there is a descriptor only for the types 2 and 3, with the language `und`. FFmpeg's HLS segments always have the type 0, so these have it too. The other dispositions, and all of the video, change nothing in FFmpeg's stream.

No other tag of the file changes a byte of FFmpeg's transport stream or playlist, so the others are left out here too.

A descriptor holds 255 bytes, so with the provider `FFmpeg` a name has at most 246. FFmpeg writes a wrong length for one slightly longer, and stops at names over 255 bytes. In a name that starts with a control character, that character would name a character table. A name that is not UTF-8 stands with its own bytes in FFmpeg's table. All three are left to FFmpeg. The probe replaces bytes that are not UTF-8 with U+FFFD, so a name that really has this character is left to FFmpeg too.

A tag over 1 MiB is not read, so the names are those of the file without that tag. FFmpeg stops with an error where it would use the tag.

### Rules

The writer keeps these rules of H.222.0 and stops with an error where a file would break one:

- The clock is stated at least every 100 ms (2.7.2). Where frames are further apart, or the audio is longer than the video, packets with only a clock fill in. FFmpeg leaves gaps there, 0.5 s at 2 frames a second.
- Continuity counters advance with each payload (2.4.3.3).
- PAT and PMT come at least every 0.5 s.
- A video whose SPS states no timing has an AVC timing and HRD descriptor in the PMT (2.6.66). FFmpeg writes none. Where every frame lasts equally long, the descriptor gives the clock: two ticks a frame, from the sample table. Otherwise it only says that no timing is known, because the file does not tell which clock the stream was coded for. The same holds where the SPS has HRD parameters or announces picture timing messages, which count in ticks of that clock, and where the clock would be faster than 27 MHz. It never claims a fixed frame rate or a buffer schedule.
- Every PES packet ends before the decode time of its first frame, counted between the clocks before and after it. What follows the last clock has no arrival time to check. FFmpeg writes the last audio frames after all the video, which is too late when the audio ends 0.35 s or more before it, and those before a gap in the audio at the end of the gap. Here they are written in time. That is the exception for the order: the frames and their times are the same. Written that late, 0.2 s of audio beside 15 s of video reaches the decoder about 14 s after its time, and its buffer runs empty, which 2.4.2 does not allow.
- Where the audio starts long before the video, the clock starts with the audio. FFmpeg states none until the first video packet.

The random access indicator stands where FFmpeg sets it: at IDR pictures, at recovery points, and at I pictures of streams that keep at most one reference frame. The list of sync samples in the file does not count.

**One rule stays broken, as in FFmpeg's output.** Video with frames more than 0.7 s apart must state a clock in the stream or in the descriptor (2.7.4). Where the SPS states none and the descriptor cannot give one, as above, the copy has none.

**Not proven: the decoder buffer model.** An earlier writer simulated the buffers of H.222.0 2.4.2 for each file and refused those that it could not prove. It took only video of a constant rate up to 32 MiB, and refused most ordinary files. This writer sends each frame at the same place as FFmpeg does and makes no statement about buffer sizes. The earlier check refuses its output for the sources tried, as it does FFmpeg's: packets come in bursts, faster than the level's transport buffer drains, and no packet with only a clock stands at both ends. So a hardware decoder with only the buffers of the standard may drop data of a file with large frames. Players were not tested for this. Callers of `coreav_isobmff_write::ts_output` get the same writer.

## Verification

- Packets of both streams (bytes, times, durations, flags, order) and decoded frames against the pinned FFmpeg, over frame rates from 2 to 60, audio from 8 to 96 kHz, B-frames, open GOP, slices, repeated headers, HRD, cuts with edit lists, streams that start late, and audio that ends early or long before a cut.
- Audio with a gap against the times of the source, and the video beside it against FFmpeg.
- The descriptor for each kind of SPS timing and sample table, from the bytes.
- The clock interval, continuity, table interval and arrival of each frame, counted from the bytes of every output.
- The earlier writer's sources give the same packets as before.
- Refusals leave an existing destination and its folder unchanged, and a source that is damaged late does too.
- Fuzzing of the whole copy.

## Sources and clean-room record

- [H.222.0, June 2021](https://www.itu.int/rec/dologin_pub.asp?lang=e&id=T-REC-H.222.0-202106-S!!PDF-E&type=items), joint with ISO/IEC 13818-1: sections 2.4.2, 2.4.3, 2.4.4, 2.6.66, 2.6.67, 2.7, 2.14, and Annex A.1 define transport timing, packetization, tables, AVC carriage, and CRCs.
- [H.264, August 2024](https://www.itu.int/rec/dologin_pub.asp?lang=e&id=T-REC-H.264-202408-S!!PDF-E&type=items): sections 7.3 and 7.4 and Annexes A, B, C, and E define AVC syntax, framing, level bounds, timing, and buffering.
- [ETSI EN 300 468 V1.17.1](https://www.etsi.org/deliver/etsi_en/300400_300499/300468/01.17.01_60/en_300468v011701p.pdf), sections 5.2.3 and 6.2.33 and Annex A define SDT and service descriptors.
- [ETSI TR 101 290 V1.4.1](https://www.etsi.org/deliver/etsi_tr/101200_101299/101290/01.04.01_60/tr_101290v010401p.pdf), sections 5.2 and 5.3 provide transport validation guidance.
- Existing record-layout handling is documented in [Matroska remux](mkv-remux.md), [transport parsing](mpegts.md), and [Apple encoder configuration sources](encoders/macos.md). The last note records ISO/IEC 14496-15:2004/Amd.1:2006, section 5.2.4.1, for High-profile extension fields.

An unsolicited search-result snippet displayed third-party Rust PCR-check source from `fishloa/rust-broadcast` during an earlier design attempt. The page was not opened, and no source was downloaded or used. That design was discarded. This plan uses a fresh design context, directly fetched authoritative documents, CoreAV's existing reviewed code, and independently generated black-box controls. No implementation source or retired design was carried into that fresh context.
