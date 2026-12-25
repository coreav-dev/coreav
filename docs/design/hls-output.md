# HLS output of `coreav ffmpeg`

`coreav ffmpeg -i in.mp4 -c copy -hls_time 6 out.m3u8` writes MPEG-TS segments and a playlist (RFC 8216), and so does the same command with an encode of the video by libx264. The playlist, the names of the segments, where they are cut and the packets in each are those of the pinned FFmpeg 9.0.2, but for one kind of cut ("Where segments are cut"). The packets come from the writer of [mpegts-copy.md](mpegts-copy.md), so the differences listed there hold here too: the time of audio after a gap or a cut inside the last audio frame, and the place of the last audio.

`coreav hls` is another job: it packages fragmented MP4 ([hls.md](hls.md)).

## What is written natively

| Property | Native | Refused, and left to FFmpeg |
|---|---|---|
| Format | `-f hls`, or an output name that ends in `.m3u8` | Other segment types, one-file output, encryption, a master playlist |
| Options | `-hls_time`, `-hls_list_size`, `-start_number` | Every other option of the muxer, among them `-hls_segment_filename`, `-hls_flags` and `-hls_playlist_type` |
| Copies | What a copy to MPEG-TS takes | What it refuses |
| Encodes | H.264 with libx264, with at most one mono or stereo AAC stream, encoded or copied | Other codecs, an encode of the audio beside copied video, more channels |
| Sources | One file with video and audio only | Chapters, subtitles, cover pictures, a title, several inputs, seeks and limits, `-re` |
| Names | Any with a stem | A name with `%`, `#`, `?` or a line break, which the playlist cannot state as it is |

`-profile:v` (`baseline`, `main` or `high`) and `-level` hold for every encode with libx264, not only for HLS. They are passed to the encoder program as they are.

## An encode is two steps

The command first writes the MP4 file that the same options give, beside the playlist, and then cuts that file as a copy. The file is removed at the end. So an encode takes the space of its output once more while it runs, and refuses what the encode to MP4 refuses.

The H.264 stream states the pixel shape, because a segment has no other place for it. It is the shape that `coreav ffprobe` reports for the source, from the file or from its video stream, and none where the source states none.

One thing differs from a copy of an MP4 file: in FFmpeg's direct encode, the parameter sets are the first units of every keyframe, before the SEI. The writer puts them there when it is told that the video was encoded for this output.

## Where segments are cut

FFmpeg's observed behavior:

- The `n`th cut is at the first keyframe that is shown `n` × `-hls_time` or later after the first frame written, of the video or of the audio. The default time is 2 s. The cuts do not drift: a late one does not move those after it.
- Audio that waits for its PES packet to fill is written at the end of the segment that is closed.
- A segment starts with SDT, PAT and PMT and a keyframe with a clock. Inside it, the tables stand only at keyframes. The continuity counters and the clock run on from one segment to the next.

**One kind of cut differs.** In streams with one reference frame, FFmpeg takes some I pictures that are not IDR pictures for keyframes, and cuts there too. Such a segment has no parameter sets, and a decoder that starts with it gets no picture. RFC 8216, section 3, asks for an IDR picture in every segment with H.264 video. So only sync samples of the source start a segment here, and FFmpeg's output can have a segment more. A file without a list of sync samples states nothing about them (ISO/IEC 14496-12 8.6.2); there an IDR picture or a recovery point counts, as with FFmpeg.

## The playlist

- `#EXTINF` is the time from the first video frame of a segment to that of the next, in six decimals.
- For the last segment it is the sum of its video frames' durations, with the duration of the first frame of the file in place of that of the segment's own first frame. The two differ where frames are not evenly spaced, or where the first frame of a file without an edit list lasts longer. It does not count audio that runs on.
- `#EXT-X-TARGETDURATION` is the longest of the listed durations, rounded to the nearest second, a half to the even one.
- With `-hls_list_size` (5 by default, 0 for all) only the last segments are listed, and `#EXT-X-MEDIA-SEQUENCE` is the number of the first of them. The files of the others stay.
- Segments are named after the playlist: `out.m3u8` gives `out0.ts`, `out1.ts` and so on from `-start_number`.

RFC 8216 4.3.3.1 requires that no duration, rounded to the nearest integer, exceeds the target duration. A half rounds up in the usual reading, so a longest segment of 2.5 s gets a target one second too low, as in FFmpeg's playlist.

## Existing files

FFmpeg replaces the playlist and the segments without `-y`, and with `-n` too, and so does this. Segments of an earlier, longer output that are not written again stay.

Unlike FFmpeg, all files are written under temporary names and moved into place together at the end. If one cannot be written or moved, every destination is as it was. A segment or playlist that would replace an input is refused.

## Verification

- Playlists as text, names of files, and every packet of every segment (stream, times, flags, bytes) against the pinned FFmpeg, for copies with several options and sources: B-frames, uneven frames, no edit list, audio that starts before the video.
- An encode with `-profile:v baseline -level 3.0` and a pixel shape, compared in the same way. FFmpeg does not give the audio and video of an encode the same order in every run, so the packets of each stream are compared on their own.
- The pixel shape in the stream, for sources that state it in the track header, in the stream alone, with an unusable box, in Matroska, and not at all, with and without scaling.
- Tables, counters and clocks across the cuts, from the bytes.
- Refusals and failures leave the folder unchanged.
