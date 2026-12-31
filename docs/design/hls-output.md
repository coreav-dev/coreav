# HLS output of `coreav ffmpeg`

`coreav ffmpeg -i in.mp4 -c copy -hls_time 6 out.m3u8` writes MPEG-TS segments and a playlist (RFC 8216), and so does the same command with an encode of the video by libx264. The playlist, the names of the segments, where they are cut and the packets in each are those of the pinned FFmpeg 9.0.2, but every segment starts with the parameter sets of the video ("Where segments are cut"). The packets come from the writer of [mpegts-copy.md](mpegts-copy.md), so the differences listed there hold here too: the time of audio after a gap or a cut inside the last audio frame, and the place of the last audio.

`coreav hls` is another job: it packages fragmented MP4 ([hls.md](hls.md)).

## What is written natively

| Property | Native | Refused, and left to FFmpeg |
|---|---|---|
| Format | `-f hls`, or an output name that ends in `.m3u8` | Other segment types, one-file output, encryption, a master playlist |
| Options | `-hls_time`, `-hls_list_size`, `-start_number` | Every other option of the muxer, among them `-hls_segment_filename`, `-hls_flags` and `-hls_playlist_type` |
| Copies | What a copy to MPEG-TS takes | What it refuses |
| Encodes | H.264 with libx264, with at most one mono or stereo AAC stream, encoded or copied | Other codecs, an encode of the audio beside copied video, more channels |
| Sources | One file with video and audio only, whose video starts with a keyframe. A `-c copy` leaves out chapters and their track, as FFmpeg does | Files that cannot be read here or are damaged, subtitles, cover pictures, a mapped chapter track, an encode of a file with chapters, a title that cannot name a service, several inputs, seeks and limits, `-re` |
| Names | Any with a stem | A name with `%`, `#`, `?` or a line break, which the playlist cannot state as it is; `file:` names, which FFmpeg repeats in the lines of the playlist; a name without a period after a folder part that has one, such as `dir.test/out`, `./out` or `dir/./out`, which FFmpeg cuts at that period, writing `dir0.ts` for the first |
| Numbers | `-hls_list_size` up to 2147483647, as in FFmpeg, and `-start_number` up to 4294967295 | What is above, below 0 or an expression |

`-profile:v` (`baseline`, `main` or `high`) and `-level` hold for every encode with libx264, not only for HLS. They are passed to the encoder program as they are. With a copy they are refused.

A command with HLS output, a profile or a level that fails here goes to FFmpeg as a whole, unless strict-safe mode or a time limit is the reason: FFmpeg reads more formats and conceals damage. Nothing has been put in place then.

## An encode is two steps

The command first writes the MP4 file that the same options give, beside the playlist, and then cuts that file as a copy. The file is removed at the end. So an encode takes the space of its output once more while it runs, and refuses what the encode to MP4 refuses.

The H.264 stream states the pixel shape, because a segment has no other place for it. It is the shape that `coreav ffprobe` reports for the source, from the file or from its video stream, and none where the source states none.

FFmpeg as the encoder program times the frames by the rate of the source (`EncoderSettings::even_rate`, its `-r` before the input), which `coreav ffprobe` reports; the frames are evenly spaced. From their times it would find another rate in some files: 120 for 120000/1001 frames a second, 25 for one frame a second in a file that counts in 1/25 s, and level 6.2 instead of 1.0 for two frames at 24000/1001. Encodes to files do the same ("The rates as FFmpeg gives them to libx264" in [transcode.md](transcode.md)).

FFmpeg gives HLS a constant frame rate, and leaves gaps open only in formats such as MP4. An encode of a Matroska file, or of an MP4 or MOV file with uneven times, therefore writes the frame before a gap again until the next one comes, and the first frame from time 0 where the video starts later than another stream, as `-r` does ("Sources at FFmpeg's rate" in [transcode.md](transcode.md)).

**Known limit:** over all its gaps, an output writes at most 1,000,000 frames more than the source has. That is 11 hours at 25 frames a second. A source that needs more keeps its gaps open and all its frames, also where FFmpeg leaves the frames after a gap of more than 3,240,000 out. Without this limit a file of a few kilobytes could take any amount of memory, because the encode holds the place of every frame until the end.

One thing differs from a copy of an MP4 file: in FFmpeg's direct encode, the parameter sets are the first units of every keyframe, before the SEI. The writer puts them there when it is told that the video was encoded for this output.

**How an encode differs from FFmpeg's.** These differences come from the encode, and one to MP4 has them too:

- The audio of an AAC source decodes to slightly other samples than in FFmpeg, and noise that the stream only describes (ISO/IEC 14496-3, perceptual noise substitution) to quite other ones. The AAC encoder then writes other bytes.
- A scaled picture differs from FFmpeg's `scale` by rounding.
- In clips of a few frames, the times of B-frames start later than their decode times by the frames that are really reordered. FFmpeg takes the number that the encoder announces, often one more.
- Where the video would be decoded before the first audio frame, both streams start later or earlier by the same time.
- A file whose edit list starts after its first frames, before a gap, shows the video where the edit list says (ISO/IEC 14496-12, 8.6.6).

## Where segments are cut

FFmpeg's observed behavior:

- The `n`th cut is at the first keyframe that is shown `n` × `-hls_time` or later after the first frame written, of the video or of the audio. The default time is 2 s. The cuts do not drift: a late one does not move those after it.
- Audio that waits for its PES packet to fill is written at the end of the segment that is closed.
- A keyframe is an IDR picture, a recovery point, or an I picture in a stream that keeps at most one reference frame, whatever the list of sync samples in the file says ([the oracle's rule](../../tools/oracle/SPEC.md), "Keyframes"). `coreav ffprobe` flags the same frames.
- A segment starts with SDT, PAT and PMT and a keyframe with a clock. Inside it, the tables stand only at keyframes. The continuity counters and the clock run on from one segment to the next.

**The parameter sets differ.** At a recovery point or another I picture, FFmpeg writes no SPS and PPS, and neither at an IDR picture with a buffering period right after another. A decoder that starts with such a segment gets no picture. Here the first frame of every segment has them, in front of its other units. All other bytes and times are FFmpeg's.

**Segments of open GOPs and of intra-refresh streams do not decode alone, only in sequence.** The pictures that come after the first one of such a segment and are shown before it need the segment before. In an intra-refresh stream, no picture is whole until the refresh that starts at the recovery point has ended, so a decoder that has only a short segment gives no picture at all, as with FFmpeg's segments. RFC 8216, section 3, says that a segment SHOULD contain an IDR picture; keeping that would make one segment of a whole file of this kind. The playlist has no `#EXT-X-INDEPENDENT-SEGMENTS`, which would promise more.

A video that does not start with a keyframe is refused: FFmpeg leaves out what comes before the first one.

## The playlist

- `#EXTINF` is the time from the first video frame of a segment to that of the next, in six decimals.
- For the last segment of a copy it is the sum of its video frames' durations, with the duration of the first frame of the file in place of that of the segment's own first frame. The two differ where frames are not evenly spaced, or where the first frame of a file without an edit list lasts longer. It does not count audio that runs on. After an encode, FFmpeg lets each frame last as long as the frame rate it finds for the source; here the frames keep the durations of the source. That differs in files of a few frames whose rate cannot be read from their times.
- `#EXT-X-TARGETDURATION` is the longest of the listed durations, rounded to the nearest second, a half to the even one.
- With `-hls_list_size` (5 by default, 0 for all) only the last segments are listed, and `#EXT-X-MEDIA-SEQUENCE` is the number of the first of them. The files of the others stay.
- Segments are named after the playlist: `out.m3u8` gives `out0.ts`, `out1.ts` and so on from `-start_number`.

RFC 8216 4.3.3.1 requires that no duration, rounded to the nearest integer, exceeds the target duration. A half rounds up in the usual reading, so a longest segment of 2.5 s gets a target one second too low, as in FFmpeg's playlist.

## Existing files

FFmpeg replaces the playlist and the segments without `-y`, and with `-n` too, and so does this. Segments of an earlier, longer output that are not written again stay.

Unlike FFmpeg, all files are written under temporary names and moved into place together at the end. If one cannot be written or moved, every destination is as it was. A segment or playlist that would replace an input is refused.

An old playlist is taken away before the first segment is moved, and the new one is put in place last. So a command that is stopped on the way leaves no playlist that names segments of two runs. It leaves hidden files named `.*.coreav-*.part`, among them the old playlist. FFmpeg finishes its playlist when it gets SIGTERM; after SIGKILL its old playlist can stand beside the first new segment.

## Verification

- Playlists as text, names of files, and every packet of every segment (stream, times, flags, bytes) against the pinned FFmpeg, for copies with several options and sources: B-frames, uneven frames, no edit list, audio that starts before the video.
- An encode with `-profile:v baseline -level 3.0` and a pixel shape, compared in the same way. FFmpeg does not give the audio and video of an encode the same order in every run, so the packets of each stream are compared on their own.
- The pixel shape in the stream, for sources that state it in the track header, in the stream alone, with an unusable box, in Matroska, and not at all, with and without scaling.
- Each segment decoded alone, for open GOPs, I pictures that are no IDR pictures, HRD streams, and lists of sync samples that are wrong or empty.
- A command killed while it replaces the files of an earlier one.
- Sources in nine other formats and from a pipe, with FFmpeg as a working fallback.
- Tables, counters and clocks across the cuts, from the bytes.
- Refusals and failures leave the folder unchanged.
