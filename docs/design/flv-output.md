# FLV output and real-time input

`coreav ffmpeg -i in.mp4 -c:v libx264 -c:a aac out.flv` writes the encoded
packets as FLV. `-re` before the input makes an encode take as long as FFmpeg
takes to read the input at its own pace. Users can combine them, as commands
that prepare or imitate a live stream do.

The writer is `coreav_isobmff_write::flv_output`. It takes the packets that the
MP4 and Matroska writers take from the encode pipeline
([transcode.md](transcode.md)). Its sources are Adobe's Flash Video File Format
Specification 10.1 (Annex E) and Action Message Format AMF 0. Where they leave
a choice, it follows the output of the pinned FFmpeg
([oracle-ffmpeg.md](oracle-ffmpeg.md)).

## The file

1. The header, with the flags for the streams that are there (E.2).
2. `onMetaData` as an ECMA array. Its count is the number of entries.
3. A tag with the `avcC` record, and one with the AudioSpecificConfig.
4. The packets by decode time, the video first at the same time. A video packet
   states how long after its decoding it is shown.
5. The end-of-sequence tag (E.4.3.1), at the last video packet's time.

**Times** are whole milliseconds, rounded to the nearest. The first picture is
shown at time 0 of the source. Pictures that wait for others and the encoder
delay of the audio are decoded before that, and FLV has no negative times, so
all times move together until the first is 0.

**Metadata**, in this order: `duration`, `width`, `height`, `videodatarate`,
`framerate`, `videocodecid`, then with audio `audiodatarate`,
`audiosamplerate`, `audiosamplesize`, `stereo` and `audiocodecid`, then the
source's tags, `encoder` and `filesize`. The data rates are the bit rates that
the command asks for, in units of 1,024 bits a second; the video's is 0 without
`-b:v`. Without `-b:a` the audio's is the default of the AAC encoder, 69,000 or
128,000 bits a second, and never more than a frame can hold
(ISO/IEC 14496-3 4.5.3.1). `encoder` is `CoreAV`.

Of the source's tags, `creation_time`, `company_name`, `product_name`,
`product_version` and `encoder` are left out, as FFmpeg leaves them out. Each
one's place goes to the last tag that is left.

The sizes of all packets are known before the first byte is written, so
`duration` and `filesize` are right without going back to them.

## What is refused

These commands go to the fallback, and nothing is written:

- FLV without a libx264 encode of the video, to standard output, or from more
  than one input. A copy to FLV is one of them.
- Audio other than one AAC encode of mono or stereo, and audio that starts
  before time 0 or presents nothing after its delay.
- A source that is not MP4 or MOV, or has covers or streams other than video and
  audio. With `-re` or FLV output, an input that cannot be opened or recognized
  is one too, such as an AVI file or the pattern of an image sequence. Other
  commands reject it with exit status 1 or 3.
- A video whose edit list does not start with a whole frame at time 0. FLV has
  no edit list to hide a part of a frame with.
- A tag with one of the metadata's own names, or over 65,535 bytes, and one of
  the tags left out above in two spellings (`creation_time`, `Creation_Time`).
- `-ss`, `-t`, `-frames:v`, `-fps_mode passthrough`, `-noautorotate` and
  `-movflags`.
- A packet of 16 MiB, a time past 2^31 ms or a composition time over 24 bits,
  which the format cannot hold.
- More packets than `Limits::max_table_bytes` holds: 6.7 million by default,
  about 24 hours at 30 frames a second with 48 kHz audio. Like the line above,
  this is known only after the encode.
- An encode to FLV, with `-re`, `-g`, `-profile:v` or `-level`, or any HLS
  output, that fails once its input is read: a picture or packet is above a limit, a table is damaged, the encoder
  program fails, or the directory of the output takes no new file, where FFmpeg
  writes over an existing one. FFmpeg then starts from the beginning. Other
  encodes end with an error (`ffmpeg::left_to_ffmpeg`), and so does every encode
  that makes no progress for an hour.

## Real-time input

`-re` does not change what FFmpeg writes, only when. FFmpeg reads the first half
second at once and each later packet when it is due, and the encode ends with
the stream that ends first. CoreAV encodes at full speed and then waits until
FFmpeg would have read the last packet of that stream, at its decode time and
not at the end of its frame (`ffmpeg::read_time`), before the output gets its
name. The time limits of the encoders end before the wait.

The output appears only when it is complete, as with every command, so nothing
outside can see that the reading was not paced. One difference can be seen:
**when the command is stopped before its end, there is no output**, and a file
that was there before is still there unchanged. FFmpeg leaves the part it has
written. While the command waits, its files have no name in the file system
(`output::to_file_at`), so stopping it then leaves none behind. As with every
encode, stopping it earlier, while the encoders run, can leave their temporary
files beside the output (`.<output>.coreav-<process id>` with endings such as
`.aac`), and so can a stop while the finished output is copied into place.

`-re` is taken for an encode of one MP4 or MOV file with libx264 to an MP4,
Matroska or FLV file, without `-ss`, `-t` or `-frames:v`. Other commands with
`-re`, one with a Matroska source included, go to the fallback, as does
`-readrate`.

## Checks

`crates/coreav-cli/tests/ffmpeg_flv.rs` compares with the pinned FFmpeg. Two x264
programs do not write the same video, so the packets are compared with FFmpeg's
own FLV copy of the MP4 that CoreAV writes for the same options, byte for byte
with their times and order. The metadata is compared with FFmpeg's own encode to
FLV. Unit tests in `flv_output` check a whole file against the specification and
the limits on both sides.
