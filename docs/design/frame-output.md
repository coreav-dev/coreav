# Image and raw video output

`coreav ffmpeg` writes decoded video as PNG, BMP, packed raw video or YUV4MPEG2. The input remains an MP4, MOV, Matroska or WebM file read by CoreAV. Decoder backend features and strict-safe restrictions are unchanged.

## Correctness bars

These bars are committed before the comparisons that judge this change. No speed or compression-size advantage is claimed.

- A PNG or BMP decoded by the pinned oracle must reproduce every input image sample bit for bit. For video converted to RGB, the reference samples are CoreAV's existing frame conversion, not the compressed source's YUV samples.
- Native raw video must match the pinned FFmpeg output byte for byte when both decoders produce the requested format. Padding in a decoder's planes must never enter the output.
- For the same command and input, compare the output's codec, dimensions and pixel format with the pinned FFmpeg's `ffprobe`. Compare sequence names, frame count and frame selection too. An unsupported command is a refusal, not a passing comparison.
- YUV4MPEG2 must decode to the same packed samples as raw output and report the source frame rate, aspect ratio and chroma layout. A format or timing the header cannot describe is refused.
- Command tests must prove that strict-safe mode never invokes FFmpeg, unsupported conversion is refused before output creation, and overwriting never replaces the input.

## Ownership and limits

The thumbnail crate owns the image encoders. The existing PNG writer remains the only PNG writer. The compatibility command owns image sequence names, frame limits, output seeking and frame-rate selection, independently of the image codec.

BMP follows Microsoft's [BITMAPINFOHEADER documentation](https://learn.microsoft.com/en-us/windows/win32/api/wingdi/ns-wingdi-bitmapinfoheader): one plane, 24 bits per pixel, BI_RGB, positive height for bottom-up rows and DWORD row alignment. PNG retains the existing ISO/IEC 15948 writer, with channel-aware filter distances, big-endian 16-bit samples and an optional `pHYs` aspect ratio.

Raw output accepts only the decoded pixel format. There is no new colour conversion or resampler. Images reuse CoreAV's existing RGB conversion. Image output accepts `%d` and `%0Nd` names with one to nine padding digits; numbering starts at one. `-update 1` replaces one image after each selected frame.

The packet reader supplies presentation seconds relative to the input start, including leading empty edits. Frame selection never treats a media timestamp as a presentation timestamp. This retains one optional rational per packet that the thumbnail planner already computed. Stream-copy commands add an output-family/default-codec check; their instruction-count guard and tolerance are unchanged.

The output loop drains ready frames before sending more packets. A decoder in this process has decoded a packet when it returns, so nothing waits for it. A decoder in a worker process queues packets, and its pending-byte limit ends the command when it falls too far behind. The loop therefore waits for a frame once the packets sent without one hold a quarter of that limit, 256 MiB by default. After five seconds without a frame it sends on, because packets can give no pictures: those before the first keyframe of a cut file, or hidden frames. The number of packets doesn't count: a wait after every 64 of them made a file of 46,080 hidden frames take an hour. The decode limits are those of an encode, because both decode the whole stream: one hour, and decoded bytes for every packet of the stream at 6 bytes a pixel of its declared size, never below 4 GiB per decoder (`docs/design/transcode.md`, "Limits"). A packet can hold several frames, so past 4 GiB the command also ends once the decoder has given more frames than the stream has packets. Timeout scope depends on the decoder backend. On clock-supported targets the native H.264 backend uses a one-hour decoder-session deadline, set when the decoder opens and reused by later calls. The decoder's defaults, 60 seconds and 4 GiB, suit one thumbnail and stop a 1080p video after about 46 seconds at 30 frames a second. The hour starts when the decoder opens. Reading the packet list before that is bounded by the container's limits, not by time. A slow output sink uses the hour up: a write to a pipe that isn't read blocks until it is read or closed, and the next decoder call after the hour then fails. A sandboxed decoder's processor time follows the hour: 3,601 seconds for each processor plus 10, where the default gives 61 seconds for each plus 10. Its address space and open files are unchanged. File outputs use a temporary file; image sequences commit each image independently, and a pipe cannot be rolled back. Binary stdout uses the shared duplicated-descriptor writer and checks its final flush. A closed reader exits with status 141. After any output is emitted, an error can no longer become an FFmpeg fallback.

Frame limits and the exclusive end of a time window stop decoding once reached. Geometry is checked only on selected frames. Image conversion uses `resize_to_rgb` at the coded size with `ChromaUpsampling::FfmpegCompatible`. A quarter-turn of 4:2:2 converts to RGB first, as the thumbnail renderer does. YUV4MPEG2 requires a known constant frame rate, known progressive video and 8-bit planar samples. Autorotation is refused for YUV4MPEG2 rather than declare an incorrect rotated chroma location; `-noautorotate` keeps the stored planes and their original location.

`-r` is limited to a video starting at the input's time zero, with constant presentation spacing. Higher rates than the source's and delayed video starts are refused.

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
- **Damaged times.** In an MP4 or MOV file, once more presentation times than decode times failed to increase, the decode times are used.
- **Large gaps.** A frame that asks for more than 3,240,000 output frames, 36 hours at 25 frames a second, is skipped. A jump of more than 108,000 seconds between two Matroska frames counts as an error of the clock and is closed. When a damaged composition offset puts a frame of an MP4 or MOV file more than 108,000 seconds from its decode time, FFmpeg loses the times of the whole track and drops most of its frames; CoreAV writes each frame once. A small file can still give a very large output, as with FFmpeg; `-frames:v` and `-t` after `-i` limit it. Before `-i`, `-t` only chooses frames, and a chosen frame can still be repeated for as long as it lasts.

The last frame is kept, decoded until it is first written and then as the bytes written, so a repeat costs neither a second decode nor more memory. `-fps_mode` and `-vsync` are not native for these outputs.

Some differences from FFmpeg remain:

- `r_frame_rate` is a guess when times are uneven. For 5 of 4,500 crafted MP4 tracks it differs from `ffprobe`'s, and a different number of frames can follow.
- A Matroska track that states no frame duration also has a guessed rate, and the guess differs from FFmpeg's more often. When such a track is unevenly timed, each frame in the time window is written once instead of being repeated or left out.
- The same holds for a Matroska track that states 5 frames a second or fewer, whose rate FFmpeg guesses all the same. And it holds for a fragmented MP4 or MOV track of fewer than 17 frames. In all three, even times show the rate, and the rules above apply.
- An unevenly timed VP9 track in MP4 or MOV whose rate is its `avg_frame_rate` (the first rule above) is also written once per frame. How long FFmpeg takes such a frame to last changes within the stream.
- In a cut MP4 or MOV track of keyframes only, `ffprobe` guesses the rate of uneven times from the packets it lists, and CoreAV from the whole track.
- When every frame of a file is in fragments, FFmpeg also shows the frames that lie wholly before the start of the edit list, for example the 5 frames before a copy that was cut 5 frames after a keyframe. The edit list leaves them out (ISO/IEC 14496-12 8.6.6), as FFmpeg does itself in a file without fragments, and CoreAV doesn't write them.
- In a damaged file the two decoders can recover different frames.

## Local correctness comparison

The pinned oracle is FFmpeg `n9.0.2-17-g2a571b6068-20260930`. The source is a two-second, 320 by 240, 25-fps `testsrc2` scene encoded with libx264 (`yuv420p`, GOP 25, one encoder thread), with a 440-Hz AAC sine track. Its SHA-256 is `529b0d0802c7a01de1cfd5c81811ffc2b7cec469e91cb11a7d3dff77e6a928e4`.

Nine of 19 selected command shapes execute natively. The raw pipe, raw file and YUV4MPEG2 decode match FFmpeg's samples byte for byte; a PNG packet output whose seek is beyond EOF agrees on an empty file. The other five outputs match sequence names, frame counts and the compared stream fields (codec, width, height, pixel format, sample/display aspect ratio and frame rate), but not exact RGB pixels. The remaining commands require resizing, frame duplication, other encoded containers, audio conversion or multiple inputs. These are refusals, not compatibility passes.

Across all 50 frames (3,840,000 pixels), the maximum absolute RGB differences are `(2, 3, 2)`. At least one channel differs in 3,731,998 pixels (97.1874479%). Per-channel PSNR is `(47.664325, 47.939329, 50.963785)` dB; combined PSNR is 48.621797 dB. PSNR uses `10 log10(255² / MSE)` over unmodified 8-bit samples, without alignment, scaling or quantization. These figures diagnose the existing conversion; they are not an acceptance tolerance.

The source reports left chroma location and no matrix or range tag. CoreAV uses its existing unspecified-matrix fallback (BT.601), limited-to-full range mapping and the unscaled FFmpeg-compatible chroma path (nearest sample replication). FFmpeg's default output is byte-identical to an explicit `scale=iw:ih:in_color_matrix=bt601:in_range=tv:out_range=pc` conversion with each of `flags=neighbor`, `flags=bilinear` and `flags=bicubic`; this establishes observable equivalence on this fixture, not which internal path FFmpeg used. Exact converter parity is separate work. The PNG and BMP encoder tests also pass arbitrary native image samples through the pinned FFmpeg decoder and require bit identity.

AVI, FLV and Matroska encoding, JPEG encoding through this command, audio, bitstream filters, and input raw-video demuxing are outside this change.
