# Image and raw video output

`coreav ffmpeg` writes decoded video as PNG, BMP, packed raw video or YUV4MPEG2. The input remains an MP4, MOV, Matroska or WebM file read by CoreAV. Decoder backend features and strict-safe restrictions are unchanged.

## Correctness bars

These bars are committed before the comparisons that judge this change. No speed or compression-size advantage is claimed.

- A PNG or BMP decoded by the pinned oracle must reproduce every input image sample bit for bit. For video converted to RGB, the reference samples are CoreAV's existing frame conversion, not the compressed source's YUV samples.
- Native raw video must match the pinned FFmpeg output byte for byte when both decoders produce the requested format. Padding in a decoder's planes must never enter the output.
- Raw `rgb24` must hold the pixels of the PNG files that the same command writes, and `bgr24` the same pixels with blue first. Frame count, size, row layout, matrix, range and chroma placement must match the pinned FFmpeg. Values may differ only by its rounding ("RGB values", below).
- For the same command and input, compare the output's codec, dimensions and pixel format with the pinned FFmpeg's `ffprobe`. Compare sequence names, frame count and frame selection too. An unsupported command is a refusal, not a passing comparison.
- YUV4MPEG2 must decode to the same packed samples as raw output and report the source frame rate, aspect ratio and chroma layout. A format or timing the header cannot describe is refused.
- Command tests must prove that strict-safe mode never invokes FFmpeg, unsupported conversion is refused before output creation, and overwriting never replaces the input.

## Ownership and limits

The thumbnail crate owns the image encoders. The existing PNG writer remains the only PNG writer. The compatibility command owns image sequence names, frame limits, output seeking and frame-rate selection, independently of the image codec.

BMP follows Microsoft's [BITMAPINFOHEADER documentation](https://learn.microsoft.com/en-us/windows/win32/api/wingdi/ns-wingdi-bitmapinfoheader): one plane, 24 bits per pixel, BI_RGB, positive height for bottom-up rows and DWORD row alignment. PNG retains the existing ISO/IEC 15948 writer, with channel-aware filter distances, big-endian 16-bit samples and an optional `pHYs` aspect ratio.

Raw output accepts the decoded pixel format, or `rgb24` and `bgr24` from 8-bit video. `-s` is accepted with raw video when it names the decoded picture's size after autorotation, or the container's size where the native decoder gives H.264 pictures that have up to 15 pixels more in a direction, to which they are then cut (transcode.md, "VideoStream::cut"); any other size is refused, because it needs a scaler. There is no new colour conversion or resampler: images and raw RGB share one conversion. Image output accepts `%d` and `%0Nd` names with one to nine padding digits; numbering starts at one. `-update 1` replaces one image after each selected frame.

The packet reader supplies presentation seconds relative to the input start, including leading empty edits. Frame selection never treats a media timestamp as a presentation timestamp. This retains one optional rational per packet that the thumbnail planner already computed. Stream-copy commands add an output-family/default-codec check; their instruction-count guard and tolerance are unchanged.

The output loop drains ready frames before sending more packets. Pacing starts at 64 pending packets or one quarter of the decoder's pending-byte budget. A five-second no-frame stall clears the pacing estimate and starts a fresh observation interval, because a decoder may consume packets without producing pictures. The default decoded-byte limit is 4 GiB per decoder. Timeout scope depends on the decoder backend. On clock-supported targets the native H.264 backend uses a 60-second decoder-session deadline, set when the decoder opens and reused by later calls. A slow output sink can make the next decoder call time out. The command adds no separate wall-clock deadline. File outputs use a temporary file; image sequences commit each image independently, and a pipe cannot be rolled back. Raw video goes to standard output under each of FFmpeg's names for it: `-`, `pipe:` and `pipe:1`. Binary stdout uses the shared duplicated-descriptor writer and checks its final flush. A closed reader exits with status 141. After any output is emitted, an error can no longer become an FFmpeg fallback.

Frame limits and the exclusive end of a time window stop decoding once reached. Geometry is checked only on selected frames.

A damaged packet ends the command with an error, after the frames that the decoder gives before it. A command that needs only those frames writes them and succeeds, as FFmpeg does. The result is the same on every run, whatever the thread count. With reordered frames, the decoder may still hold back a finished frame for its order when the damage arrives. That frame is not written, and the command ends with an error where FFmpeg writes it: the damaged file doesn't tell reliably which frames are missing before it.

A change of size, bit depth or chroma format is refused before any output, because FFmpeg converts every frame to the size and format of the first one it decodes, also when `-ss` leaves that one out. `-ss` before `-i` starts at a later keyframe ("Where an input seek starts" below), so a change before that one doesn't matter. Neither does one before the first frame written if the frames written have the first size again, except with a `-t` before `-i`, which FFmpeg counts anew after a change. One pass before decoding finds it (`check_starts`): the decoder's configuration, then what each sync sample states before its first picture, from the one FFmpeg starts at up to the last frame written. That is the sequence parameter set of H.264 and HEVC, the sequence header and key frame header of AV1, and the frame header of VP8, VP9 and ProRes. Of each sample, 64 bytes are read, or 4,096 when the picture starts later. A two-hour H.264 file of 1.78 GB with 3,600 sync samples took 0.72 MB. The check covers raw video and YUV4MPEG2, not image files. The same pass finds a matrix that raw RGB can't convert, and parameter sets that disagree. When the decoder's configuration or one sync sample holds several that differ in size, storage or colour, the check doesn't pick one: raw RGB goes to the fallback, and the other raw formats count the size and format as unknown there. It can't see two kinds of change: one that only other samples than sync samples state, as VP9 and AV1 inter frames can state a size; and one in parameter sets after the first 4,096 bytes. Among the frames written, these end the command with an error at the changed frame. If `-ss` leaves out every frame before the change, the output keeps the later size, as image files always do.

RGB conversion uses `resize_to_rgb` at the coded size with `ChromaUpsampling::FfmpegCompatible`. A quarter-turn of 4:2:2 converts to RGB first, as the thumbnail renderer does. YUV4MPEG2 requires a known constant frame rate, known progressive video and 8-bit planar samples. Autorotation is refused for YUV4MPEG2 rather than declare an incorrect rotated chroma location; `-noautorotate` keeps the stored planes and their original location.

`-r` is limited to a video starting at the input's time zero, with constant presentation spacing. Higher rates than the source's and delayed video starts are refused.

## Threads

One thread reads and decodes the video, places its frames and writes every output byte. The images themselves (the turn, the conversion to RGB and the PNG or BMP) are made on other threads, for image files and for raw `rgb24` and `bgr24`. `ffmpeg/in_order.rs` starts a thread for each of the first images, up to the number of CPUs or the `-threads` after `-i`, and at most 16. Raw video in the decoded format, a single image (`-frames:v 1`) and `-threads 1` start none. `-threads` doesn't limit the H.264 and VP9 decoders.

- **Order.** Images are written in the order of their frames, so the files, a pipe's bytes and their number are those of one thread. Before the command ends with an error, it writes the images of the frames before it.
- **Memory.** One image for each thread and one more may wait, and their pictures, counted at 8 bytes per pixel, may take 512 MiB. A larger picture waits alone.
- **Reuse.** The RGB picture of a written image becomes that of a later one. A bitmap whose rows need no padding is made in its RGB picture.
- **Several times.** An image that is written again because FFmpeg repeats its frame is made once.

A pixel's three values are sums of what each sample adds, so 8-bit pictures at their own size are converted from tables of those addends in units of 2^-40 of a level, except where chroma is interpolated ("RGB values" below). A unit test compares every one of the 2^24 colours with the equations, for each matrix and range. The PNG row filters and their costs are computed in loops without branches, which the compiler turns into SIMD instructions; the filter chosen for each row is the same.

## Constant output rate

Images and raw video carry no times, so FFmpeg repeats and drops frames to keep the output at a constant rate, and so does CoreAV. The rules below were found by running the pinned FFmpeg on crafted clips.

- **Rate.** It is `-r`, else the source's rate, the first of these that applies:
  1. `avg_frame_rate`, when it is below 70 and `r_frame_rate` is above 210: the times share no useful step.
  2. The rate an H.264 stream states in its own headers, when it is below 0.7 times `r_frame_rate` and `avg_frame_rate` is more than 10% away from `r_frame_rate`.
  3. The `r_frame_rate` that `ffprobe` prints.
- **Position.** `ahead` is a frame's time in output frames, less the number of the next output frame, and `reach` is `ahead` plus the frame's duration in output frames.
- **Rounding.** FFmpeg rounds a frame's time and the output's `-ss`, each in output frames, to a multiple of 1/2^k of an output frame, an exact half up. k is 29 less the whole part of the base-2 logarithm of the output rate's numerator, in lowest terms, and at most 16: 1/65,536 at 25/1, 1/32,768 at 30000/1001, but 1/64 at an average rate of 8550000/142523. A frame that then lies between two output frames is placed 1/2^17 of an output frame later. The steps were measured by moving one frame of a clip until FFmpeg wrote it twice, at 31 average rates with numerators from 2^9 to 2^27. For small numerators they were measured with `-ss` about half an output frame before a frame: the rule gives FFmpeg's count for all 2,499 different cases, at 18 rates from 3 to 144 and 5 time scales.
- **Drop.** A frame whose `reach` is below -1.1 is not written. It is still the one that a later gap repeats.
- **Repeat.** A frame whose `reach` is above 1.1 gives `reach` output frames, rounded. When `ahead` is above 1.1, the first `ahead - 0.6` of them, rounded, repeat the frame before it. Any other frame is written once.
- **End.** The last frame is repeated by the median of how often the last three frames repeated the one before them.
- **Durations.** A frame without a stated duration lasts one frame at the source's rate, whatever `-r` says. That includes every frame of a VP9 track in MP4 or MOV, whose stated durations FFmpeg loses when it splits the packets. When an MP4 or MOV track without composition offsets starts at a later keyframe, the durations are still read from the first sample on.
- **Start.** An MP4 or MOV file cut between keyframes keeps the frames before the cut, and its edit list hides them. Its times count from the first frame shown whole. In a file with one stream, the first frame starts the output wherever it lies. Beside another stream, a late first frame is repeated from time 0.
  When every frame of a file is in fragments, FFmpeg also shows a frame that the edit list starts inside, and the file starts with it, before 0. ISO/IEC 14496-12 8.6.6 shows the rest of that frame too. FFmpeg writes such files when it copies a cut between two frames with `-movflags delay_moov` or `-f dash`. `coreav ffprobe` still prints a start time of 0. CoreAV shows the frame when it is one of the track's first 64 in decoding order. H.265 pictures that can't be decoded after the cut don't count as that frame.
  A Matroska file of one H.264 stream has no start time for FFmpeg when it has fewer than eight packets, or, with reordered frames, fewer than the reordering delay plus two; its times count from 0.
  An H.264 or H.265 track cut into Matroska can begin with pictures that reference others before the cut: in H.264, those shown before the first keyframe, and in H.265 the RASL pictures (ITU-T H.265 7.4.2.2). They can't be decoded, and the file starts at the first picture that can. `coreav ffprobe` still counts them in its start time.
  FFmpeg counts the `CodecDelay` of an Opus track in Matroska at the input rate the track states, not at 48 kHz: the usual 312 samples are 39 ms at 8 kHz. The file then starts later, by 32 ms in that case, and `coreav ffprobe` doesn't follow this either.
  FFmpeg knows where an AC-3 or E-AC-3 track in MP4 or MOV starts only once it has read the second packet, and it stops looking after 5 seconds of video. When a file without an edit list was cut long before a keyframe, that packet comes too late, and the file starts with the video. FFmpeg reads packets by decode time, but takes those stored earlier in the file first, up to one second ahead, so in a fragmented file a gap of 4 seconds can be enough. With one fragment for each frame, FFmpeg keeps the start up to two frames longer than CoreAV.
- **Trims.** `-ss` and `-t` choose frames by times rounded to the source's ticks. `-t` counts from the first frame chosen, and it also limits the number of output frames. A `-t` of less than half a tick rounds to 0 and chooses every frame: before `-i` it limits nothing, and after `-i` the number of output frames is the only limit.
- **Where an input seek starts.** For `-ss` before `-i`, FFmpeg starts to decode at the last keyframe at or before the time asked, rounded to the source's ticks, or at the first keyframe if none is. In Matroska it compares presentation times, and when the video has reordered frames it looks 3/23 of a second earlier. In MP4 and MOV it compares decode times. With an edit list, these count from where the edit starts to show the first sample, in decode order, that isn't before it; without one, they are those of the sample table. The rule gave FFmpeg's keyframe at each of about 12,000 times tried in 96 files, most of them within a tick of where the keyframe changes. It assumes that a Matroska file's index lists every keyframe. Reordered frames that come before that keyframe can still be shown at or after the time asked: in MP4 and MOV files without an edit list, such as fragmented ones, and in HEVC with open groups of pictures. Neither FFmpeg nor CoreAV writes those frames, except HEVC's decodable leading pictures (RADL, ITU-T H.265 7.4.2.2), which reference nothing before the keyframe. CoreAV still decodes from the start of the file.
  A segment index (`sidx`) whose last reference ends where the file does, or where a closing `mfra` box starts, changes this. FFmpeg then trusts the index and reads a fragment only when the time asked has reached the presentation time that the index gives for it, counted from the start of the edit. Where each reference holds one fragment, a keyframe in such a fragment counts once both that time and its own decode time are reached. This concerns every fragment but the first in a file with one index, and the last fragment in a file with an index for each. The rule gave FFmpeg's keyframe in 24 files whose index was moved by up to 4,000 ticks, except where audio has an index too: FFmpeg can then start at another keyframe. Two differences stay. FFmpeg also takes the index's time as that of the fragment's first frame; CoreAV keeps the time in the file. When a fragment has no keyframe at or before the time asked, FFmpeg starts at the first fragment and decodes broken pictures; CoreAV decodes the pictures before it.
  Other things can decide where FFmpeg starts. CoreAV doesn't follow them and leaves out no frame (`sought`) in these cases:
  - The file has several video tracks. FFmpeg appears to look for the keyframe in the first one, whichever is written.
  - A `sync` sample group (ISO/IEC 14496-15) states the types of the sync samples, as in HEVC from Apple's AVAssetWriter.
  - The edit list starts inside a frame.
  - A frame is shown before the first keyframe of the track, as after a cut at an open group of pictures.
  - A reference of the segment index holds several fragments, as those of some packagers do.
  - A fragment that the index gives a time for starts within the first 24 frames. FFmpeg can have read it while it opened the file, and then knows the fragment's own times.
  - The keyframe is one from which pictures become right only gradually (periodic intra refresh, a recovery point message that doesn't count 0). FFmpeg writes nothing until they are right.
  In these files every frame from the time asked on is written, which can be a few more than FFmpeg writes. Raw RGB goes to the fallback when the first of them is shown before the keyframe that the decode times point to. In a file with other tracks than the video, raw RGB always does so, because FFmpeg's start of such a file isn't always known.
- **Damaged times.** In an MP4 or MOV file, once more presentation times than decode times failed to increase, the decode times are used. The count starts where the input seek does.
- **Large gaps.** A frame that asks for more than 3,240,000 output frames, 36 hours at 25 frames a second, is skipped. A jump of more than 108,000 seconds between two Matroska frames counts as an error of the clock and is closed. When a damaged composition offset puts a frame of an MP4 or MOV file more than 108,000 seconds from its decode time, FFmpeg loses the times of the whole track and drops most of its frames; CoreAV writes each frame once. A small file can still give a very large output, as with FFmpeg; `-frames:v` and `-t` limit it.

The last frame is kept, decoded until it is first written and then as the bytes written, so a repeat costs neither a second decode nor more memory. `-fps_mode` and `-vsync` are not native for these outputs.

Some differences from FFmpeg remain:

- `r_frame_rate` is a guess when times are uneven. For 5 of 4,500 crafted MP4 tracks it differs from `ffprobe`'s, and a different number of frames can follow.
- A Matroska track that states no frame duration also has a guessed rate, and the guess differs from FFmpeg's more often. When such a track is unevenly timed, each frame in the time window is written once instead of being repeated or left out.
- The same holds for a Matroska track that states 5 frames a second or fewer, whose rate FFmpeg guesses all the same. It holds for even times too, so a late first frame isn't repeated from time 0. And it holds for a fragmented MP4 or MOV track of fewer than 17 frames.
- An unevenly timed VP9 track in MP4 or MOV whose rate is its `avg_frame_rate` (the first rule above) is also written once per frame. How long FFmpeg takes such a frame to last changes within the stream.
- In a cut MP4 or MOV track of keyframes only, `ffprobe` guesses the rate of uneven times from the packets it lists, and CoreAV from the whole track.
- When every frame of a file is in fragments, FFmpeg also shows the frames that lie wholly before the start of the edit list, for example the 5 frames before a copy that was cut 5 frames after a keyframe. The edit list leaves them out (ISO/IEC 14496-12 8.6.6), as FFmpeg does itself in a file without fragments, and CoreAV doesn't write them.
- In a damaged file the two decoders can recover different frames.
- When the matrix or the range changes within the video, raw video in the decoded format keeps each frame's samples. FFmpeg converts later frames to the first matrix and range.
- Images and raw video in the decoded format follow only quarter turns of the track. FFmpeg also follows a mirror, any other angle, the movie header's matrix and an H.264 or HEVC display orientation message.

## RGB values

CoreAV evaluates the matrix equations of ITU-T H.273 and rounds each value to the nearest integer, halves up, so a file gives the same bytes on every machine. FFmpeg uses fixed-point approximations that depend on the processor, and its own builds disagree with each other. The table compares CoreAV with the pinned FFmpeg on random 4:2:0 pictures of 320 by 192 and 322 by 182, one set over all sample values and one kept inside the RGB range. The mean is the lowest and highest of the four clips, over all bytes.

| Matrix | Range | Linux x86-64: largest | Linux x86-64: mean | macOS arm64: largest | macOS arm64: mean |
|---|---|---|---|---|---|
| BT.601, or none stated | limited, or none stated | 3 | 0.72 to 1.14 | 3 | 0.21 to 1.49 |
| BT.709 | limited, or none stated | 3 | 0.92 to 1.14 | 3 | 0.27 to 2.04 |
| BT.2020 | limited, or none stated | 3 | 0.92 to 1.13 | 4 | 0.27 to 1.81 |
| SMPTE 240M | limited, or none stated | 3 | 0.92 to 1.14 | 3 | 0.27 to 1.87 |
| FCC | limited, or none stated | 3 | 0.92 to 1.12 | 3 | 0.26 to 1.61 |
| BT.601, or none stated | full | 2 | 0.47 to 0.65 | 2 | 0.07 to 0.31 |
| BT.709 | full | 2 | 0.59 to 0.65 | 2 | 0.08 to 0.31 |
| BT.2020 | full | 2 | 0.59 to 0.65 | 2 | 0.08 to 0.48 |
| SMPTE 240M | full | 2 | 0.59 to 0.65 | 2 | 0.08 to 0.47 |
| FCC | full | 2 | 0.59 to 0.65 | 1 | 0.08 to 0.38 |

A unit test checks all 2^24 combinations of 8-bit samples against the equations in whole numbers, for these five matrices in both ranges. Chroma that is interpolated, at odd heights, stays an unrounded sum of whole numbers until this one rounding. Its weights are multiples of 2^-22 that sum to exactly 1, so a picture of one colour stays one colour. They are at most 0.0003 of a level away from the unrounded kernel.

Raw RGB is native for the matrices that FFmpeg converts: those in the table, matrix 5 (the same as BT.601), and full-range 4:4:4 video whose planes are green, blue and red (matrix 0). Any other matrix goes to the fallback before any output, also when only a later keyframe states it. So do some seeks to a time just before a keyframe ("Where an input seek starts" above). So does video that is shown mirrored, scaled or at an angle other than a quarter turn, or whose movie header or H.264 or HEVC display orientation message asks for a turn, unless `-noautorotate` is given. A display orientation message after the first 4,096 bytes of a keyframe, or only in other pictures, isn't seen, and the pictures are written unturned. FFmpeg refuses YCgCo, constant luminance, SMPTE ST 2085, the matrices derived from the primaries and ICtCp, and the reserved codes in AV1. PNG and BMP files are still written for these matrices. They use YCgCo's own equations, take BT.2020 constant luminance as non-constant, and take the others as BT.601, so except for YCgCo their colours are only approximate.

When the matrix or the range changes within the video, CoreAV converts each frame by its own. After a change from full to limited range, FFmpeg's frames differ from that by up to 20 of 255 on a test pattern; after the other changes measured, by 1.

Monochrome AV1 keeps its samples in all three channels, whatever range it states, as in its PNG files and in FFmpeg: limited-range grey isn't stretched. Monochrome H.264 is decoded as 4:2:0 and gives FFmpeg's bytes too.

Only VP8, VP9 and AV1 can have odd sizes in 4:2:0. At an odd height FFmpeg interpolates chroma instead of repeating it, and so does CoreAV ("Chroma" in `docs/design/thumbnails.md`); the largest difference there is 4, at every size from 1 by 1 to 13 by 13 too. At an odd width and an even height, the pinned FFmpeg for macOS arm64 leaves the last column of 4:2:0 and 4:2:2 pictures black. CoreAV writes that column, as FFmpeg does on Linux.

## Local correctness comparison

The pinned oracle is FFmpeg `n9.0.2-17-g2a571b6068-20260930`. The source is a two-second, 320 by 240, 25-fps `testsrc2` scene encoded with libx264 (`yuv420p`, GOP 25, one encoder thread), with a 440-Hz AAC sine track. Its SHA-256 is `529b0d0802c7a01de1cfd5c81811ffc2b7cec469e91cb11a7d3dff77e6a928e4`.

Nine of 19 selected command shapes execute natively. The raw pipe, raw file and YUV4MPEG2 decode match FFmpeg's samples byte for byte; a PNG packet output whose seek is beyond EOF agrees on an empty file. The other five outputs match sequence names, frame counts and the compared stream fields (codec, width, height, pixel format, sample/display aspect ratio and frame rate), but not exact RGB pixels. The remaining commands require resizing, frame duplication, other encoded containers, audio conversion or multiple inputs. These are refusals, not compatibility passes.

Across all 50 frames (3,840,000 pixels), the maximum absolute RGB differences are `(2, 3, 2)`. At least one channel differs in 3,731,998 pixels (97.1874479%). Per-channel PSNR is `(47.664325, 47.939329, 50.963785)` dB; combined PSNR is 48.621797 dB. PSNR uses `10 log10(255² / MSE)` over unmodified 8-bit samples, without alignment, scaling or quantization. These figures diagnose the existing conversion; they are not an acceptance tolerance.

The source reports left chroma location and no matrix or range tag. CoreAV uses its existing unspecified-matrix fallback (BT.601), limited-to-full range mapping and the unscaled FFmpeg-compatible chroma path (nearest sample replication). FFmpeg's default output is byte-identical to an explicit `scale=iw:ih:in_color_matrix=bt601:in_range=tv:out_range=pc` conversion with each of `flags=neighbor`, `flags=bilinear` and `flags=bicubic`; this establishes observable equivalence on this fixture, not which internal path FFmpeg used. Exact converter parity is separate work. The PNG and BMP encoder tests also pass arbitrary native image samples through the pinned FFmpeg decoder and require bit identity.

AVI, FLV and Matroska encoding, JPEG encoding through this command, audio, bitstream filters, and input raw-video demuxing are outside this change.
