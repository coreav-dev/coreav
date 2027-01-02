# Transcoding to H.264 in MP4

Status: Accepted

This note describes the default H.264 path. [Explicit AV1 output](#explicit-av1-output) uses the separate SVT-AV1 backend contract and version 2 summary.

`coreav transcode IN OUT.mp4` re-encodes one video stream to H.264 and
copies the audio, the shape of the most common `ffmpeg` job:

    ffmpeg -i IN -c:v libx264 -crf 23 -preset medium -c:a copy OUT.mp4

It is the fourth item of the transcoding order, "video transcoding
pipelines", for one encoder: x264, which
that order allows only "as a separately installed program that the
operator provides, run as a separate process like the FFmpeg fallback". This note sets which program that is, how frames reach
it, how its output becomes MP4 samples, and the bars, fixed before any
measured run.

**Support.** With an H.264 source, the command is supported: on the
corpus, H.264 sources met B1 to B4 on both encoder arms in both
configurations and B5 (timed without scaling) on both arms, and the
command met B3, B6 and B7 (Results). Two misses
remain that are not about the H.264 corpus: the fixture `size_inband_sps.mp4`
(H.264 without composition offsets) misses B2, where the oracle's times
follow FFmpeg's decoder delay and the baseline misses as well; and B8's
fixture CI job is not in place. The encoder's memory cap (half the host's
memory, "Limits") applies to every source codec: an 8K output can need
more on a small host, measured on three 8K HEVC files. From this release, its options
and its summary document (`coreav.transcode/1`) are stable and change only
with a deprecation period, or a new schema version for the summary. With
any other source codec (HEVC, AV1, VP9, VP8, ProRes) it is experimental:
those classes missed bars (Results), and what the command does with them
may change, while its options and summary stay the same. The help text
and the README say so, with the measured numbers.

Specifications: ITU-T H.264 (7.3 and 7.4 for the NAL unit, parameter set
and slice header syntax the encoder output is read with, 8.2.1 for picture
order counts, Annex B for the byte stream format), ISO/IEC 14496-15 (the
`avc1` sample entry and `avcC`), ISO/IEC 14496-12 (sample tables, edit
lists, `pasp`, `colr`), ITU-T H.273 (colour code points). x264 and FFmpeg
are used only as programs, through their documented command-line options
and observed as black boxes; no encoder source is read, and no library is
linked.

## Scope

In:
- Inputs: MP4, MOV, Matroska and WebM, read by CoreAV's own demuxers
  (`coreav-isobmff`, `coreav-mkv`).
- Video: the stream `coreav thumbnail` decodes (FFmpeg's default choice:
  the highest resolution, the first on a tie), decoded through the decode
  boundary (`docs/design/decode.md`) with the backends of the build: the
  native H.264 decoder (`native-h264`), dav1d for AV1 (`dav1d`), libvpx
  for VP8 and VP9 (`libvpx`), the sandboxed FFmpeg fallback (`ffmpeg-fallback`) for
  the rest. Encoded to
  H.264 by x264, with `--crf` or `--bitrate`, `--preset`, and `--scale`
  (`coreav-frame`'s resize).
- Audio: every audio stream that MP4 can carry, stream-copied as
  `coreav remux` copies it. Streams it cannot carry (Vorbis, PCM in MOV)
  are dropped and listed in the summary, as `coreav remux` does by
  default; `--audio none` drops all audio. The remux is `coreav remux`'s
  default selection (every stream it can carry), so another stream MP4
  carries (a second video stream, MP4 text) is copied too and listed in
  the summary's `other`; naming the audio streams instead would fail the
  whole transcode, after encoding, on one the writer cannot carry. For
  Matroska sources another video stream MP4 cannot carry is dropped and
  listed rather than failing the remux.
- Audio encoded to Opus instead (`--audio opus`, in builds with the
  `libopus` feature): the first audio stream CoreAV decodes (FLAC, MP3, Opus, or AAC-LC with `aac`,
  mono or stereo) through libopus, in a sandboxed process of its own; the
  other streams are dropped and listed ("Opus audio").
- Audio encoded to AAC-LC instead (`--audio aac`): the first audio stream
  CoreAV decodes (FLAC, MP3, Opus, or AAC-LC with `aac`, mono or stereo, 8 to 64 kHz) through the
  `ffmpeg` program's built-in `aac` encoder, run as a separate process;
  the other streams are dropped and listed ("AAC audio").
- Output: MP4 with the movie box first, written as the other writing
  commands write (a temporary file renamed over `OUT` on success).

Out, each needing its own roadmap item:
- Other audio encoders and AAC profiles (HE-AAC), AAC of more than two
  channels, resampling to an AAC rate, and audio CoreAV does not decode yet.
- Other video encoders (NVENC, `rav1e`): policy record 0042
  allows them as backends; each is an item of its own.
- Smart rendering, the copy-when-possible router, ladders, other
  filters, MKV output, MPEG-TS input,
  trimming with `-to` or an input `-t` (`-ss`, and an output `-t` or
  `-frames:v`, are in "Seeks and output limits"), two-pass rate control.

## Explicit AV1 output

Only `coreav transcode --video av1` selects the built-in sandboxed SVT-AV1 worker. Both `--encoder auto` and `--encoder svt-av1` select that backend, without an external video-encoder fallback. H.264 with copied audio remains the default.

The standalone binary needs the `svt-av1-native` feature, a verified static recipe installation and an input decoder. Supported targets are the two Linux musl and two macOS architectures listed in the [SVT-AV1 design](encoders/svt-av1.md#static-library-build). The release feature sets do not select this native backend yet. Windows, embedded command hosting and AV1 output through the compatibility command are outside this path. Strict-safe still refuses the worker where the launcher cannot enforce its memory limit.

AV1 requires exact integer preset tokens from 0 through 13 and CRF tokens from 0 through 63, with defaults 8 and 32. Fractional and exponent notation are refused before conversion. Bitrate and thread controls are unsupported. The accepted input is planar eight-bit 4:2:0 with SDR transfer metadata and an applied source range. No HDR, bit-depth, range or frame-rate conversion is implicit. Only an explicit scale changes geometry. The original source-clock timeline, including its final duration, remains separate from the settings cadence.

The CLI prepares the typed AV1 job before media I/O and checks its original deadline before source opening and identification. The common engine retains decode pacing, audio handling, MP4 replacement and temporary-output publication. Completed AV1 jobs emit [`coreav.transcode/2`](../schema/transcode-v2.md), with encoder metadata separate from the source codec. H.264 retains its original version 1 document and parser behavior. Source and synthetic receipt tests do not establish native correctness, release packaging or the four-target runtime gates.

## Pipeline

```
CoreAV process                                   separate processes
-------------------------------------------      ------------------------
demux (safe Rust) --packets--> Decoder ----------> worker (fallback, dav1d)
                              (native in-process)
frames <-------------------------------------------- shared memory, copied
  | presentation order, limits checked (decode.md)
  | resize to the output size (coreav-frame)
  v
writer thread --raw planes, pipe--------------> encoder program (x264, or
                                                 ffmpeg -c:v libx264)
reader thread <--H.264 Annex B, pipe-------------'
  | NAL units -> access units -> picture order count -> presentation index
  v
spool file (encoded video, decode order) + sample list
  |
  v
MP4 writer: the source remuxed with the video stream's samples replaced
```

Each stage runs while the others do: the decoder (its own threads or
process), the main thread (demuxing, sending packets, receiving frames,
resizing), the writer thread (the encoder's standard input), the encoder,
and two reader threads, one for its standard output and one for its
standard error, which keeps the last 64 KiB for an error message and
discards the rest (the encoder runs with `--log-level error
--no-progress` or `-loglevel error -nostats`, but nothing depends on it
staying quiet: x264 prints its closing statistics line even then). Queues between them are bounded (two
frames to the writer), so a slow encoder slows decoding instead of growing
memory, and the readers drain both of the encoder's output pipes, so no
pipe can fill and stall it.

Stopping the encoder marks its queue stopped without destroying frames on
the caller's thread. After killing the process group and reaping the
encoder, the keeper publishes its exit and wakes waiters before dropping
queued frames on its own thread, returning any lent decoder slots. A
stopped encoder that has not exited within the 250 ms settling time is
killed. A closed-input kill before the deadline reports that the encoder
stopped reading its input, not a timeout. The stopped queue accepts no
further frames, so an early encoder exit or closed input cannot strand the
decoder's slots in a queue without a writer.

The main thread sends the next packet only after it has handed every frame
the decoder has ready to the writer's queue. Packets in flight therefore
stay near the decoder's reorder depth, far below
`Limits::max_pending_bytes`: the known limit of `docs/design/decode.md` (a
caller that streams packets ahead of a slower decoder fails with `Limit`)
does not arise, because the consumer here paces itself by what the
decoder returns.

Before anything is decoded, an HEVC stream whose first sequence
parameter set has a conformance window that leaves no picture, which
ITU-T H.265 7.4.3.2.1 does not allow, is rejected as an invalid
structure (`invalid_structure`, exit status 1). The check is in
`coreav-thumbnail`'s reading of the video stream, so `coreav transcode`,
`coreav ffmpeg` and `coreav thumbnail` reject it alike: the pinned
FFmpeg 9.0.2 drops such a parameter set and decodes nothing, where 7.0.2
ignored the window (`KD-HEVC-WINDOW`; `size_hevc_window.mp4`,
`size_hevc_mixed_window.mp4`). The writers that copy the stream refuse it
too (`docs/design/remux.md`, "Streams"). The bars set the two fixtures
apart as they set any rejected file apart.

### The encoder program

The roadmap leaves the choice between an `x264` binary and
`ffmpeg -c:v libx264` to the first design note that needs it. Both are
supported behind one boundary, raw frames in and an H.264 Annex B byte
stream out:

    x264 --demuxer raw --input-csp <csp> --output-csp <csp>
         --input-depth <d> --output-depth <d> --input-res WxH
         (--tcfile-in FILE | --fps N/D)
         [--colorprim .. --transfer .. --colormatrix ..]
         [--input-range R --range R] [--sar N:D]
         --preset P (--crf Q | --bitrate K) [--threads T]
         --log-level error --no-progress --muxer raw --output - -

    ffmpeg -nostdin -hide_banner -loglevel error -nostats
         (-f matroska | -f rawvideo -pix_fmt <fmt> -video_size WxH -framerate N/D)
         [-color_primaries .. -color_trc .. -colorspace ..] [-color_range R]
         -i pipe:0 -map 0:v:0 -fps_mode passthrough
         -c:v libx264 -preset P (-crf Q | -b:v Kk) [-vf setsar=N/D:max=65535]
         [-threads T] -f h264 pipe:1

(`coreav-transcode`'s `encoder::x264_args` and `encoder::ffmpeg_args`.)
`coreav transcode` uses the first forms, which give the encoder every
frame's own time ("Rate control and timestamps"); the constant-rate forms
(`encoder::Timing::Constant`) are kept for the encoder's own tests.
The flags were checked on the pinned programs as black boxes
(`crates/coreav-transcode/tests/encoder.rs`), and four differ from a first
reading of the programs' help:

- `--output-csp`: x264 encodes 4:2:0 unless told otherwise, and this build
  (no swscale) refuses 4:2:2 input without it, with nothing on standard
  error under `--quiet`.
- `--log-level error`, not `--quiet`: `--quiet` also silences the errors
  of x264's filters (the refusal above), which the error message needs.
- The range on both sides, `--input-range R --range R`: x264 converts the
  levels when the two differ. With both `pc`, flat frames at 0 and at the
  maximum (8 and 10 bits) decode to 0 and the maximum again, with either
  program; an unknown range is not signalled (`--range auto`, and no
  `-color_range`), which H.264 reads as limited.
- The sample aspect ratio through `-vf setsar=N/D`, not `-aspect` or
  `-x264-params sar=N/D`: `-aspect` takes a display aspect ratio as a number,
  and 4095:4096 at 720x480 came back as 8:9. `-x264-params` gives the encoder
  a ratio that the frames do not state, and then 8-bit encodes with `-crf 0`
  or `-qp 0` can lose samples: 78 to 79 dB on three fixtures, with
  `trellis=1 fast_pskip=1` in the stream's settings where a lossless encode
  has 0. `-qp 0` was measured on the FFmpeg program itself, because
  `coreav ffmpeg` hands it over. With `setsar` the frames state the ratio, the
  stream's VUI has it (10:11, 64:45 and 4095:4096 checked), and 8-bit encodes
  with either option are exact. At 10 bits `-crf 0` is not lossless with
  either way of stating the ratio (60 to 61 dB); `-qp 0` with `setsar` is. Over 224 encodes (5 pixel formats, 12 sets of options, 4
  ratios) only lossless ones differ between the two. `coreav transcode` passes
  no ratio to FFmpeg: the Matroska stream makes FFmpeg take square pixels, so
  the H.264 stream says 1:1 and only the output file states the ratio. For
  `coreav ffmpeg` the Matroska display unit is "unknown", so the stream states
  the ratio, as FFmpeg's does, and none where the source states none. x264's
  `--sar` is exact too. `coreav transcode` refuses a ratio whose reduced terms
  exceed H.264's 16 bits.
- FFmpeg's libx264 states the closest ratio with terms of at most 4096, and
  ignores a shape with which the picture, scaled down to square pixels, would
  have no pixel left in one direction. `coreav ffmpeg` does the same with both
  external encoder programs, by the size and shape of the output. FFmpeg's
  binary was measured on 316 ratios, and on 13 shapes in 7 sizes. The native
  encoder keeps the exact ratio that the file states, as `coreav transcode`
  does, and states no ratio for square pixels.

FFmpeg's colour options work as input options (on the raw video: the
frames carry the description to libx264, as a decoder's frames do) and as
output options alike; they are given as input options. Every H.273 code
point CoreAV passes comes out in the VUI as asked, with both programs:
primaries 1 and 4 to 12, transfer 1 and 4 to 18, matrix 0, 1 and 4 to 14.
Primaries 22 (EBU Tech. 3213) are not passed: x264 has no name for them,
and libx264 drops them when FFmpeg passes them. 10-bit input comes out as
High 10, 4:2:2 as High 4:2:2 and 4:4:4 as High 4:4:4 Predictive, with the
input's depth, from both programs. The chroma location is not passed.

`--encoder x264|ffmpeg` picks one; the default, `auto`, takes an `x264`
program when one is named (`--x264 PATH`, `COREAV_X264`) or on `PATH`, and
otherwise the `ffmpeg` program the fallback uses (`--ffmpeg PATH`,
`COREAV_FFMPEG`, `PATH`), which must have `libx264`. In strict-safe mode
(`coreav --strict-safe`, `COREAV_STRICT_SAFE`; `compat-cli.md`,
"Strict-safe mode") no `ffmpeg` program runs: `--encoder ffmpeg` is
refused, and `auto` takes an `x264` program only, refused when there is
none; both with exit status 4, before the input is read, with a message that
names installing x264 and turning the mode off. The decoder is held to the
same rule (`decode.md`, "The FFmpeg fallback").

- **Why both.** An operator who installs x264 gets the encoder with no
  FFmpeg at all; with a decoder backend of CoreAV's own (native H.264,
  dav1d, libvpx), no FFmpeg C code then runs. An operator who has FFmpeg for the
  fallback already has libx264 in most builds. The pinned oracle FFmpeg
  (7.0.2, static) carries libx264 core 164 r3191 (4613ac3), so CI and the
  measurements have the same encoder in the baseline and in CoreAV.
- **What the encoder sees.** Only raw pixels and the command line CoreAV
  builds: never the input file, its container or its bitstream. The
  untrusted bytes are parsed by CoreAV's demuxers and decoded by the
  decode boundary's backends; FFmpeg as an encoder runs only its raw-video
  reader and libx264.
- **Sandbox.** The encoder runs under the worker's resource limits
  (`docs/design/decode.md`, "Process" and "Exec"): CoreAV starts itself
  again with a hidden argument (`coreav_worker::exec`), which sets the limits on itself through `rustix`'s
  safe `setrlimit` and replaces itself with the encoder through `std`'s
  safe `exec`, so no process sits between the pipes and the encoder. The
  limits: the address-space budget (`Limits::max_memory_bytes`; advisory
  on macOS, `docs/design/decode.md`, "Memory", so strict-safe mode starts
  no encoder there), no core
  files, no regular-file writes (`RLIMIT_FSIZE` 0; the encoder writes only
  to its pipe), a small descriptor count, and CPU seconds bounded by the
  timeout times the CPU count. For the x264 program on input of more than
  8 bits the launcher also turns transparent huge pages off: its conversion
  of that input stalls on them, and without them it takes about 0.84 times
  as long on 4K frames (`docs/measurements/transcode-x264-10bit.md`, "Huge
  pages"). 8-bit input and `ffmpeg` keep them. It runs in its own process group with a
  cleared environment, and is killed with its group at the deadline, on an
  error, or when the transcode is dropped. Its keeper looks every 20 ms
  whether it has exited (`waitid` with `WNOWAIT`, which leaves it
  unreaped); when it has, the keeper kills what is left of its group,
  reaps it and ends the session at once with its status, so neither an
  encoder that fails early nor a process that inherited its pipes holds
  the transcode until the deadline. Killing before reaping keeps the
  group's id from being reused in between. A `waitid` error does not count
  as an exit. So when the host program reaps the encoder itself or ignores
  `SIGCHLD`, the keeper never sees the exit, and the transcode fails at its
  deadline. Systems other than Unix have no
  process groups: there only the encoder itself is waited for and killed.
  Reaching the CPU limit is a `SIGKILL` (the
  limit is both soft and hard), reported as the encoder's failure like any
  other signal. Like the decode worker, this gives crash isolation and
  resource bounds, not confinement (seccomp and namespaces are the stage 5
  server-hardening item): a process the encoder starts in a session or
  group of its own (`setsid`) is outside the group kill, and only the
  `RLIMIT_CPU` it inherited bounds it; the transcode still ends at its
  deadline. Known limitation: on macOS a process that forks constantly can,
  rarely, escape the group kill.
- **Rate control and timestamps.** Frames are written in presentation
  order, each with its source presentation time, as FFmpeg hands libx264
  the decoded frames' own times when it reads the source itself; the
  rate control (x264 is told the input is variable-rate) then sees the
  frames' real spacing. The encoder's own timestamps are still not used
  for the output: each output picture is mapped back to the frame it
  encodes ("From Annex B to samples"), and that frame's source timestamp
  is the sample's.
  - **x264** reads the times from a timecode file (`--tcfile-in`, format
    v2: one time a line in milliseconds from the first frame, six
    decimals, so exact to the nanosecond for any source time base), which
    CoreAV writes next to the spool file before the encoder starts and
    removes with it. The file lists the presented frames' times from the
    packet list (after the edit list, each repeat moved or dropped as in
    "Which frames"), which are the frames sent: a frame the decoder does
    not return, or returns out of order (dropped and counted), shifts the
    later times of the file
    against the frames, which changes only the rate control's view of
    their spacing, never the output's timestamps. x264 takes its time
    base from the file: `--timebase` set to the source's changed the
    encode of `vfr.mp4`, and without it the frames decode exactly as those
    of `ffmpeg -c:v libx264` on the source (only the stream's headers
    differ: x264's own VUI timing and settings string).
  - **FFmpeg** cannot read timestamps with raw video (`-f rawvideo` has a
    constant rate), so its input is a Matroska stream CoreAV writes
    (`coreav-transcode`'s `rawmkv`): one `V_UNCOMPRESSED` track whose
    `ColourSpace` FourCC names the layout (`I420`, `Y42B`, `444P`, and
    `Y3` with the chroma shifts and the depth at 10 bits; each read back
    byte for byte by the pinned FFmpeg, odd sizes included), and each frame
    a SimpleBlock in a Cluster of its own whose timestamp is the frame's
    time from the first. `TimestampScale` is the source time base in
    nanoseconds when that is a whole number (78,125 for 1/12,800), so
    FFmpeg's stream keeps the source's time base, and 1 ns otherwise (the
    times rounded to it; a millisecond time base gave the same encode).
    FFmpeg finds the stream's frame rate from the frames' times and hands
    it to libx264. From one frame's time it finds none and took the
    inverse of the time base, and `codec_h264_one_frame.mp4` came out 7 dB
    below the baseline in PSNR (bar B9's `x11`). So a stream of one frame
    names the rate, the track's `DefaultDuration` at the summary's
    `frame_rate`, and its encode is the baseline's; CoreAV holds the
    first frame until the second or the end of the input says which. A
    stream of more frames names the rate only when the frames are evenly
    spaced and their times are rounded to 1 ns: from the rounded times at
    7.3 frames a second FFmpeg found 175/12, and 17 of 43 pictures differed
    from the baseline's. A rate with a term above 30,000 is not named, as
    FFmpeg does not find it again from the duration (60000/1001 became
    19001/317, and it finds that one from the times). Unevenly spaced
    frames of a Matroska source ("Sources at FFmpeg's rate") name
    the source's rate, whatever its terms: from the times of some sources
    FFmpeg found another one, and the pictures differed with `-crf` and
    `-b:v`. Other streams name none: FFmpeg times the frames by a rate it is
    told, which changed the encode of frames at irregular times. On
    `vfr.mp4` the H.264 stream is then byte for byte the baseline's
    (`ffmpeg -noautorotate -i vfr.mp4 -map 0:0 -c:v libx264 -preset
    veryfast -crf 23 -fps_mode passthrough`), and x264's decodes to the
    same frames.
  - **Minimum GOP length.** x264 chooses its shortest GOP from the rate
    it is told: a second of frames, rounded down, from 1 to a tenth
    of the longest GOP (`--keyint`, 250 by default, so 25). FFmpeg tells
    libx264 the rate it finds for the source stream, its
    `r_frame_rate`: Matroska's `DefaultDuration`
    where the track has one, whatever the frames' times, else a guess
    from the timestamps. x264 with `--tcfile-in` takes 25 frames a second
    and refuses `--fps`, and FFmpeg finds a rate of its own in the raw
    Matroska stream. So CoreAV finds `r_frame_rate` as `coreav ffprobe`
    does and gives either encoder the length it implies (`--min-keyint`,
    `-keyint_min`; `coreav-transcode`'s `encoder::min_keyint`), and
    x264's settings string is the baseline's (checked as a black box on a
    Matroska file whose `DefaultDuration` says 100 ms with frames 50 ms
    apart, and on 5 frames a second in MP4). Where the probe finds no
    rate, the encoders choose. A rate-only probe reuses the rate estimator's
    bounded packet window without building a full report or scanning all
    samples for DTS shifts, chapters or fragment totals. A single-frame
    fragmented source takes its rate from that packet's stored duration.
    This probe consumes the transcode timeout
    budget: reads check the deadline and the pipeline gets only the time
    left. A synchronous read already in progress cannot be interrupted.
  - **VUI timing** is what each encoder derives from those times, as for
    FFmpeg's own output: no constant rate is told, so the earlier problem
    of a told rate below the closest two frames' (`ffmpeg -i OUT -f null
    -` reporting frames on one tick, bar B1) does not arise; `vfr.mp4`
    decodes cleanly from both arms. The summary's `frame_rate` is the
    presented frames' average rate (frames over the first frame's time to
    the last one's plus its packet duration), snapped to `N×1000/1001` or
    an integer rate within 0.1% of one, for information, and the rate
    FFmpeg is told for a stream of one frame.
- **Options.** `--preset` (x264's names), `--crf` (default 23, x264's and
  FFmpeg's default) or `--bitrate` (single pass, ABR), and `--threads`
  (default: the encoder's own choice). Nothing else of x264's option space
  is exposed in this version, except the longest GOP through
  `coreav ffmpeg` (`-g`); profile and level are x264's choice for the
  input format.

### Frames to the encoder

- **Formats.** The decoded format goes to the encoder unchanged, as FFmpeg
  hands libx264 the decoder's format by default: planar Y'CbCr 4:2:0, 4:2:2
  or 4:4:4 at 8 or 10 bits (`i420`/`i422`/`i444`; at 10 bits,
  `--input-depth 10 --output-depth 10` with two little-endian bytes a
  sample, which is `coreav-frame`'s layout, so x264 encodes 10 bits as
  libx264 does for FFmpeg's 10-bit formats), and
  NV12 (NVDEC's output) converted to planar by `Picture::to_planar`
  without loss. Monochrome, GBR, other depths and packed formats are
  refused with `Unsupported` before the encoder starts, and counted apart
  in the measurements.
- **Size.** 4:2:0 and 4:2:2 need an even width (and 4:2:0 an even height);
  an odd source size is refused unless `--scale` gives an even one.
  `--scale W:H` takes FFmpeg's `scale` filter forms: `-1` keeps the aspect
  ratio, `-2` keeps it and rounds to an even number. The resize is
  `Picture::resize_with` with the bicubic filter and
  `ChromaSiting::FfmpegCompatible`: FFmpeg's default scaler at the same
  pixel format, measured as a black box (`docs/design/thumbnails.md`,
  "Y'CbCr to Y'CbCr"), which takes chroma as centred whatever the stream
  signals. With the stream's own siting, `size_vp9_resize.mp4` was 25 to
  28 dB further from FFmpeg's chroma; with this mode every plane is within
  FFmpeg's fixed-point rounding (at least 61 dB). The
  sample aspect ratio is changed so the display aspect ratio is kept, as
  FFmpeg's `scale` does. A frame whose size differs from the first (a
  stream that changes resolution) is resized to the output size, as
  FFmpeg's default `autoscale` does. Measured on the pinned FFmpeg as a
  black box (`coreav-transcode`'s `scale` tests): `-1` is the other side
  times the input's width-to-height ratio (of its pixel grid, not its
  display aspect ratio) rounded to the nearest pixel, halves up; `-2` the
  same rounded to the nearest even number, halves up; both sides negative
  keep the input's size, odd or not; a side that rounds to 0 is refused.
  Without a scale request, a valid source sample-aspect declaration
  (`pasp` or Matroska's display size) reaches the encoder, output `pasp`
  and summary, including a declared square ratio reduced to 1:1. An
  unstated or invalid source ratio stays unstated by the pipeline.
  `coreav ffmpeg` takes the ratio that `coreav ffprobe` reports, so a ratio
  that only the source's video stream states is kept too. Matroska output
  states an unknown ratio with the display unit "unknown", as FFmpeg does,
  except with the native encoder ([mkv-write.md](mkv-write.md)). The header also states a
  ratio so close to 1:1 that it moves the width by less than half a pixel,
  such as 712:711 after 320x180 is scaled to 316x178. FFmpeg rounds that away
  in the header and says square there, although its H.264 stream has 712:711.
  With a scale request, the output ratio is the source's (1:1 when not
  stated) times `(in_w × out_h) / (in_h × out_w)`, reduced; it reaches the
  encoder, `pasp` and the track header's stretched width only when it is
  not 1:1. An identity scale request retains this normalization.
  `coreav ffmpeg` with an external encoder does as FFmpeg does instead: a
  stated ratio that becomes 1:1 is written as 1:1, and an unstated ratio
  stays unstated whatever the scale. It leaves a ratio with a term past 31
  bits, which FFmpeg reads as a negative number, to FFmpeg. The size
  comes from the first presented frame, and the encoder
  starts with it: a format the encoder does not take, an odd size, or a
  `--scale` that gives none is refused then, before the encoder runs; a
  later frame in another pixel format is `Unsupported`.
- **Transfer.** Planes are written to the encoder's standard input packed,
  without row padding, by the writer thread (for FFmpeg inside the
  Matroska blocks of "Rate control and timestamps", a few bytes of
  element headers a frame). The writer takes each frame as the decoder
  gave it and writes from there: a plane whose rows are packed in one
  write, padded rows gathered through a 1 MiB buffer the thread reuses,
  and a frame lent in the sandboxed worker's shared memory
  (`docs/design/decode.md`, "Copy, or lend; never views") copied out
  through the same buffer. So a frame's bytes are copied once on their
  way into the pipe, and no frame-sized buffer is allocated per frame. A
  1080p 8-bit 4:2:0 frame is 3.1 MB, an 8K one 54 MB. The buffer is
  1 MiB because, in a local test of the copy alone, 64 KiB to 256 KiB
  pieces took longer at 4K and 8K, and 2 to 4 MiB gained nothing.
- **Colour.** The colour description the decoder applies (H.273 code
  points, as `coreav thumbnail` reads it) goes to the encoder's VUI
  options, as FFmpeg passes the decoded frames' description to libx264.
  The stream's description (`coreav_thumbnail::VideoStream`) is taken, the
  first frame's filling what it leaves unknown. The `colr` box (`nclx`)
  says the same: written when a code point is known, unknown ones as 2
  (unspecified), without primaries 22, which the VUI cannot carry either.
- **A change of colour.** Where the matrix or range changes within the
  video, every frame is converted to those of the first one, as FFmpeg
  does, by the rules and with the conversion of raw output ("A change of
  matrix or range" in `docs/design/frame-output.md`). The first frame is
  the first one that FFmpeg decodes: with `-ss` after `-i` that of the
  file, also when the seek leaves it out, and with `-ss` before `-i` that
  of the keyframe that the seek starts at
  (`TranscodeOptions::first_decoded`) or, where pictures become right only
  gradually after it, of the next one if that comes before they are.
  The output states that matrix and range, and the primaries and
  transfer of the first frame it holds. Where H.264 starts with the
  matrix of its first packets, it takes their primaries and transfer
  too. What the first keyframe states comes before the configuration
  record, which in a cut from a joined file still names the colours of
  the first part. The record counts where decoding starts at an H.264
  keyframe without a parameter set of its own. A start without a
  stated range counts as limited here; in raw output FFmpeg leaves such
  frames and later full-range ones as they are. Video whose colours
  never change isn't converted. FFmpeg as the decoder converts the
  frames itself, except after a seek to a keyframe that doesn't state
  the colours of the file's first one, or where only the container
  states the first colours or nothing states the first range. FFV1
  output follows the same rules (`docs/design/ffv1-encode.md`), except
  that a VP9 frame without a matrix has the container's there. So where the
  container states BT.709 and the frames state none, then BT.601, FFV1
  output names BT.709 and x264 output names none.
- **Orientation.** `coreav transcode` encodes frames as decoded and keeps
  the source's matrix, the track header's multiplied by the movie header's:
  the rotation stays metadata, as `ffmpeg -noautorotate` does. `coreav
  ffmpeg` turns the frames instead (`TranscodeOptions::rotation`,
  "Autorotation" below). A turn that only a display orientation message in
  H.264 or HEVC video asks for is lost here, because the message isn't
  written again.
- **Which frames.** Every frame the source presents, in presentation
  order: frames the source's edit list does not present are decoded as
  references and not encoded. Edit lists of the simple model (at most one
  empty edit, then one media edit at rate 1) are applied; others
  (`EditList::Multiple`, `docs/design/edit-lists.md`) are refused in this
  version. A frame whose timestamp is below the one before it is dropped
  and counted in the summary (`dropped_frames`), as is a frame without
  one. A frame whose timestamp repeats the one before it (Matroska's
  millisecond block times can give several frames one time: a burst
  of frames from a recording) is kept and sent one tick of the source's time base
  after the frame before, when that is below the source's next time
  (after the last time, always); otherwise it is dropped and counted. An
  MP4 cannot hold two frames at one time (its decode times increase), so a
  repeat takes the nearest time the track can give it, and no frame is
  ever moved onto or past a later frame's own time: the video does not
  drift from the copied audio, and a stream of more frames a second than
  ticks keeps one frame a tick, as before. Rejected: dropping every
  repeat, as the first version did, which lost 4 of 344 and 116 of 1,646
  frames of two corpus WebM files and kept the oldest picture of a burst
  on screen until the next time; moving repeats without a bound, which at
  more frames a second than ticks moves every later frame further (a
  1,500 frames a second stream in milliseconds plays half as long again)
  and puts the video out of step with the audio; spreading a burst over
  the gap that follows it, which moves frames further from the times the
  source states for a spacing nothing in the file gives; a finer output
  time scale where the source repeats a time, which would keep every
  frame within a source tick, but gives those files another time base
  than the source's (B2 is exact only where the output keeps it) and
  another edit list and audio offset arithmetic, for frames that a viewer
  sees for a millisecond either way (a judgment, not measured).
  "Presents" is the demuxer's: an MP4 frame is encoded when the edit
  presents any part of it (`coreav_isobmff::Packet::presented`), a
  Matroska frame unless it is invisible. A frame that starts before the
  media edit and ends inside it (an edit list that `ffmpeg -ss` with
  stream copy writes) is therefore encoded; FFmpeg's demuxer drops such a
  frame when it reads the source, and the output alike, so `ffprobe`
  counts the same frames in both. Packets the source does not present are
  sent with `discard` set, so a sandboxed decoder need not copy their
  frames back.
- **Times in decode order.** An MP4 track whose samples have no
  composition offsets (no `ctts`, or only zeros: what FFmpeg writes when
  it copies raw H.264 with B-frames into MP4) gives every sample its
  decode time as its presentation time, and a decoder that reorders
  pictures returns them with times out of order. The rule above would
  then drop every reordered frame (23 of the 48 of the
  `size_inband_sps.mp4` fixture). For such a track each presented frame
  instead takes the earliest presented time of the packets sent that no
  frame took yet: the presented times in increasing order, in the order
  the decoder returns the frames. This applies to the codecs whose
  pictures can be decoded out of presentation order (H.264, HEVC, MPEG-1,
  -2 and -4 video); AV1, VP8, VP9 and ProRes keep the rule above. On a
  track without reordering whose times increase this is each frame's own
  time; where two samples share a time, both frames take it and the
  later one is moved one tick or dropped, as above. Rejected: FFmpeg's
  `best_effort_timestamp`,
  which takes the packets' decode times shifted by the decoder's delay
  as the decoder finds it, so its times on that fixture skip one frame
  interval where the delay grows; the file states no other times than
  its samples'. A frame the decoder leaves out of such a track moves the
  later frames' times by one frame; with no presentation times in the
  file nothing tells which frame was left out.

### From Annex B to samples

The reader thread splits the encoder's byte stream into NAL units (start
codes, Annex B), groups them into access units (a new one starts at an
access unit delimiter, a sequence or picture parameter set, an SEI, or a
slice whose `first_mb_in_slice` is 0, after a slice; ITU-T H.264
7.4.1.2.3), and reads, in safe Rust and from the specification, what each
needs:

- the sequence and picture parameter sets, as far as the slice header
  needs them, and the slice header through `dec_ref_pic_marking` (the
  picture order count fields, and `memory_management_control_operation`
  5 after the reference list modifications and weights);
- the picture order count (8.2.1, types 0, 1 and 2), per IDR period, and
  from it the presentation index of each picture: within an IDR period,
  pictures are presented in increasing order count, and periods follow
  each other. A picture with `memory_management_control_operation` 5
  starts a new period, as an IDR does: every earlier picture is presented
  before it, and its order count becomes 0 (8.2.1). An IDR with
  `no_output_of_prior_pics_flag` set, whose earlier pictures would never
  be output, fails the transcode.

Because frames went in in presentation order and x264 never drops or adds
frames, the `n`-th picture in presentation order encodes the `n`-th frame
sent. That is checked, not assumed: the encoder must return exactly as
many pictures as frames were sent, with presentation indices that are a
permutation of them; anything else fails the transcode with `Backend`.

Samples: each access unit, in decode order, converted from start codes to
4-byte length prefixes, without its parameter sets when they equal the
ones in `avcC` (x264 repeats them before every IDR; the sample entry has
them, as FFmpeg's MP4 output has). Parameter sets that change within the
stream fail the transcode: x264 writes one of each. The first unit's SEI
(x264's settings string) stays in the first sample, as in FFmpeg's output.
`avcC` is built from the parameter sets (profile, compatibility and level
from the sequence parameter set; `chroma_format`, the bit depths and the
sequence parameter set extensions, which ISO/IEC 14496-15 requires for
every `profile_idc` other than 66, 77 and 88: x264's 8-bit 4:2:0 output is
High, 100, and its 10-bit, 4:2:2 and 4:4:4 outputs 110, 122 and 244; the
record equals the one FFmpeg writes for the same stream, checked in the
reader's tests). IDR access units are the
sync samples (`stss`); other I pictures are not.

Timestamps: picture `k` in decode order presents source frame `r(k)`, at
the source's presentation time `T[r(k)]`, in the source track's time
scale. Decode times are the sorted presentation times shifted back by the
largest reorder lead, `D[k] = T[k] − δ` with
`δ = max(T[k] − T[r(k)])`, so decode times increase and never pass
presentation times (`ctts` offsets are non-negative). In an encode with a
seek or an output limit ("Seeks and output limits") or a maximum GOP length
(`-g`) by the x264 or FFmpeg encoder, whose stream declares
`max_num_reorder_frames` R, `δ` is at least `T[R] − T[0]` once there are
more than R frames: FFmpeg times libx264's output that way even when a
short stream or short GOPs reorder less. The edit list maps
the first presented time to where the source track's presentation started,
so the video keeps its place against the copied audio. The last sample's
duration is the source frame's: the packet duration of the last frame
sent (as in the frame rate above), else the interval before it, else one
tick.

The encoded stream goes to a spool file next to the output (removed on
success and on failure), because the movie box comes first and needs every
sample's size; the encoded video is small next to the frames, and a
sequential write and read of it costs little against encoding. It is
`.{name}.coreav-{pid}.spool` beside the output path (x264's timecode file
beside it as `.{name}.coreav-{pid}.timecodes`, both removed on success and
on failure), created new (never shared with a file already there) with
mode 0600, and kept open: the encoder's reader thread writes the spool
file through a copy of that handle as the Annex B reader finishes each
period's pictures, the timecodes are written through it, and the spool
file is read back as the replacement's data through it too, never by path
again, so a link put in its place in a shared directory cannot redirect a
write or a read (x264 alone opens the timecode file by its path; a swap
there changes only the times it reads, which the output does not take). The output is the command's temporary file renamed
over `OUT`, so `OUT` must be a file: `-` is refused, since the spool file
and the movie box first need a place and a known size.

The reader's picture limit follows the frames sent: the count goes up
before each frame is queued, so the encoder can never return a picture
for a frame it has not been given, and once the encoder has finished the
limit is the frames sent. Encoder failures, a stream that is not one
picture for each frame, the reader's errors and the MP4 writer's are
`coreav.error/1` objects of the existing kind `decode` (`limit`, with
`timeout` at the deadline; `io` for an I/O error), their messages starting
with `encoding:`; the input side's refusals and malformed-input kinds are
never used for them ("Bars"). That includes errors reading the source
again during the final remux: the demuxer read it once already, so they
surface as `decode` and count against the bars.

### The MP4 writer

`coreav-isobmff-write` gains one operation: remux a source with one of its
video streams replaced. The source's other kept streams go through the
existing remux paths unchanged (`remux_mp4` for MP4 and MOV,
`remux_matroska` for Matroska and WebM), so audio is copied exactly as
`coreav remux` copies it, with its edit list, priming and language. The
replaced stream keeps the source track's place, language, matrix and
presentation timeline, and takes the new sample entry (`avc1`, `avcC`;
`pasp` when the pipeline states a sample aspect ratio; `colr` with the colour
code points when they are known), the samples above and an edit list
shifted by the new decode times. The source track's per-sample boxes
(`sdtp`, sample groups) are not copied: they describe the old samples.

The contract between the transcoder and the writer
(`remux_mp4_replacing`, `remux_matroska_replacing`; details in
[`remux.md`](remux.md), "Replaced streams"): the samples' decode
and presentation times are the source stream's own timestamps, in its
units and on its timeline. For MP4 and MOV, media ticks of the track's
media timescale, presentation being the composition time (decode time plus
composition offset) its sample tables give; for Matroska and WebM, Segment
Ticks (`TimestampScale` units), the blocks' timestamps as
`coreav_mkv::Packet::pts` gives them. A frame with presentation time `P`
is then presented where `coreav remux` presents a copied source frame with
that time. The media edit keeps the gap the source's own edit leaves
before its first frame (none when the source has no edit list), the empty
edit growing when leading frames are left out; with `--scale`, a rotation
matrix's translation follows the new size.

## Opus audio

### Decoded audio source correctness bars

Audio encodes accept the codecs the build decodes, including Opus and,
with `aac`, AAC-LC. The decoder owns stream selection and presentation
trimming. Encoder delay is separate from source priming and is removed
only by the output edit list.

Before comparing this extension with the pinned FFmpeg, these bars apply:

- For AAC and Opus sources in MP4 and Matroska, the samples fed to the
  encoder equal the decoder's presented sample count. Source priming,
  decoder delay, discard padding and empty edits are applied once.
- The output's codec, profile, sample rate, channels, start time and
  duration match FFmpeg for the same command. Durations may differ only
  by the source container's timestamp precision, at most one millisecond
  for Matroska. The output edit removes its encoder's delay and padding.
- Default selection uses the first stream the build decodes. Explicit
  selection never silently switches streams. Without `aac`, explicitly
  selected AAC is refused before a video encode starts.

These are lossy re-encodes, so bit-identical round trips do not apply.
This extension makes no size or speed claim.

CI runs the complete transcode fixture target with and without AAC
decoding, rather than filtering the feature build by encoder test names.
This includes the source sample matrix and the AAC command-shape matrix.
The additional feature-enabled cases run in the existing fixture job.

**Decision.** Preserve the source's presentation rather than extend it to
match padding emitted by FFmpeg. The generated two-second mono Opus MP4
fixture presents exactly 96,000 samples at 48 kHz. Its single edit starts
at media time 312 and lasts 96,000 ticks, with movie and media timescales
both 48,000. Its `dOps` pre-skip is 312. The pinned FFmpeg reports that
source duration correctly, but decodes 96,648 samples and preserves that
longer duration when re-encoding to either AAC or Opus.

Only those two fixture pairs have a duration exception: CoreAV must write
96,000 samples and FFmpeg must write 96,648. All other compared fields
remain equal. The source edit, pre-skip and reported duration are checked
before either comparison. Changed counts or FFmpeg agreement fail the
exception, rather than widening a tolerance.

The [Opus-in-ISOBMFF mapping](https://opus-codec.org/docs/opus_in_isobmff.html#4.4),
section 4.4, makes the edit's duration the valid presentation and its
media time the priming count. Section 4.3.2 leaves whole-playback priming
removal to the edit list. The encoder receives that presentation once,
not the source's padded final frame.

The pinned FFmpeg reads no samples at all from an Opus MP4 track whose edit is
no longer than the pre-skip: 312 samples, or 6.5 ms. Its own files that start at
time 0 have such an edit too. CoreAV writes the same edit and `decode-audio`
returns every sample. For audio that starts later FFmpeg writes an edit without
the priming, reads 648 samples from it, and so presents the priming. That
contradicts section 4.4, so CoreAV does not write it.

`coreav transcode --audio opus [--audio-bitrate KBPS]` encodes one audio
stream to Opus (RFC 6716) with libopus, as policy record 0042 allows an
encoder backend: a crate of its own, `coreav-backend-libopus`, built only
with the `libopus` feature, which links the system's libopus (BSD-3-Clause)
through the `opusic-c` crate and its `opusic-sys` binding (both
BSD-3-Clause), with their bundled build of libopus turned off: the library
is found where the loader looks by default, or through a runtime search
path built into the binary, since the encoder process runs with a cleared
environment (`LD_LIBRARY_PATH` does not reach it). The default features
do not link it. The release builds do, with a static libopus 1.6.1 that
`packages/cli/scripts/codecs.sh` builds from a pinned tarball and
`opusic-sys` links from `OPUS_LIB_DIR` (`docs/design/release.md`, "Two
builds"). A build without the feature refuses `--audio opus`
(`unsupported_feature`, exit status 1) before it opens the input; its help
says so. The crate has no `unsafe` of its own: the FFI surface is the
binding's, and the safe API it uses is `Encoder::new` (48 kHz, mono or
stereo, `Application::Audio`), `set_bitrate`, `set_complexity(10)`,
`set_vbr(true)`, `set_vbr_constraint(false)`, `get_look_ahead` and
`encode_float_to_slice`, one 20 ms frame per call. These are libopus's
defaults for the `audio` application (complexity 10, unconstrained
variable bit rate), set explicitly, and the
settings FFmpeg documents for `-c:a libopus`; the default rates are its
too, 64 kbit/s for mono and 96 kbit/s for stereo.

**Pipeline.** The audio is encoded before the video, so that a stream
the encode does not take is refused before the video encoder starts:

1. `coreav-audio`'s `decode` selects the first audio stream it decodes,
   including Opus and, with the opt-in `aac` feature, AAC-LC. It reads
   through the existing demuxers, applies the container's trimming (an MP4 edit list,
   Matroska's `CodecDelay` and `DiscardPadding`; leading empty edits are
   silence) and resamples to 48 kHz 32-bit float
   (`docs/design/audio-decode.md`, "Resampling and downmixing"). Sample 0
   is presentation time 0 of an MP4 stream, except that Opus without an edit
   list, as Chrome records it, starts after the pre-skip the decoder drops
   (80 ms in its files), and so does the output, as with `ffmpeg`. A
   Matroska stream's sample 0 is its first frame's presentation time on the
   segment's timeline (`coreav_mkv::Packet::pts_ns`) plus the `CodecDelay` the decoder drops
   (the first block's timestamp, for a block that is not laced), which the edit
   list keeps as an empty edit (below), where the remux presents a copied
   frame of it ([`mkv-remux.md`](mkv-remux.md), "Edit lists"); a Matroska
   stream that starts before time 0, or whose start is not known, is
   refused. More than two channels, an edit list the
   decoder does not apply exactly, or a source the demuxer stops reading
   early is refused (`unsupported_feature`): the samples would not be the
   stream's presentation.
2. The samples go to the Opus encoder process: the `coreav` program run
   again with the hidden first argument `__coreav_opus_encode`, the
   channels and the bit rate, through the sandbox launcher with the
   encoder program's limits ("Sandbox": no file writes, no core files, an
   address space of 1 GiB, the CPU time of "Limits", its own process
   group, killed at the time limit or on an error). It gets nothing but
   interleaved float samples on its standard input, never the file. The
   last frame is padded with silence, and silent frames follow until the
   packets cover the pre-skip and every sample.
3. Its standard output is untrusted (policy record 0042, point 3):
   `coreav_worker::opus::PacketReader` checks a 6-byte header (`Opus`,
   then the pre-skip, at most 3,840), every record's length (1 to 4,000
   bytes) and every packet's structure against RFC 6716 section 3.4
   (requirements R1 to R7) and its duration (960 samples) before a byte is
   used. While it runs, the packets may not outnumber those the samples
   sent so far make with the largest pre-skip; at the end there must be
   exactly `ceil((pre_skip + samples) / 960)`. The packets go to a spool
   file next to the output, as the video's do, within `max_spool_bytes`.
   The reader has a fuzz target, `coreav-worker/fuzz`'s `opus_packets`.
4. The MP4 writer replaces the source stream with the packets
   ([`remux.md`](remux.md), "One audio stream replaced"): an `Opus`
   sample entry (48 kHz, 16-bit sample size) with a `dOps` box (version 0,
   the output channels, the pre-skip, the source's sample rate as the
   input rate, gain 0, channel mapping family 0), media timescale 48,000,
   every packet a 960-tick sync sample, an edit list that presents the
   decoded samples from movie time 0 (from a Matroska stream's start,
   after an empty edit) and leaves out the pre-skip and the
   padding (the edit's media time is the pre-skip), and a `roll` group
   of distance −4, 80 ms of 20 ms packets. The movie timescale becomes a
   multiple of 48,000 where the edit would round in it and the multiple
   fits 32 bits, so that the edit is exact.

The summary's `encoded_audio` (`docs/schema/transcode-v1.md`) names the
stream, its codec and rate, the channels, the bit rate asked, the samples
presented, the pre-skip and the packets.

**Tests** (policy record 0042, point 6: decoder conformance and a quality
bar, never a hash of the encoded output; libopus's version pinned):
`coreav-worker`'s unit tests of the reader (every requirement, every
record error), `coreav-transcode`'s stand-in encoders (`/bin/sh` scripts
that write a wrong header, an empty or wrong-length packet, a cut record,
nothing, or packets without end: each ends in an error, the last at once),
and `coreav-cli`'s `tests/transcode.rs` with the pinned FFmpeg, on
FLAC in MP4 and Matroska and MP3 in Matroska: the summary validated, two
streams, the Opus stream's `initial_padding` the summary's pre-skip, its
`start_pts` 0 and `duration_ts` the presented samples, a clean decode;
six channels refused first, Opus selected before FLAC, and AAC selected
before FLAC only with `aac` (`ci.yml`, job
`isobmff-transcode`).
`tests/strict_safe.rs` checks that
`--audio opus` runs no `ffmpeg` program in strict-safe mode.

### Opus bars

Fixed before the run, judged by `scripts/opus_encode_check.py` in the
`opus-encode` workflow against the pinned oracle FFmpeg (the build
`scripts/oracle-ffmpeg.env` names, installed by
`scripts/install-oracle-ffmpeg.sh` and checked against the pin by
`scripts/oracle_pin.py --verify-bin`; its libopus is its own, linked
statically), with CoreAV linking the libopus the release links: the
static library `packages/cli/scripts/codecs.sh` builds from the tarball
it pins (`OPUS_VERSION`, `OPUS_SHA256`), the one pin of the release build
and of this workflow. The script reads the version from there and stops
before any run when the CoreAV binary carries another libopus or loads one
at run time, and the report records the libopus version each binary
carries. The oracle FFmpeg's libopus names itself `libopus unknown`, as
libopus does when it is built without a release version, so which
version the FFmpeg arm runs is not known; a version difference can
explain a difference between the arms but excuses no miss. Only a manual run of the workflow judges the bars; a run for a
pull request or a push builds CoreAV, checks its libopus and the oracle,
and judges nothing. Each input runs two arms on the same source:

    coreav transcode SRC OUT.mp4 --audio opus [--audio-bitrate K] --encoder ffmpeg --ffmpeg FFMPEG
    FFMPEG -i SRC -c:v libx264 -c:a libopus [-b:a Kk] OUT.mp4

The set: six sources that the oracle FFmpeg makes from its `lavfi`
sources, 10 s each with 160x120 H.264 video, each at three rates (the
default, 32 and 128 kbit/s), 18 inputs:

| Source | Audio | Container |
|---|---|---|
| S1 | 440 Hz sine, mono, 48 kHz, FLAC | MP4 |
| S2 | 440 Hz left and 660 Hz right, 48 kHz, FLAC | MP4 |
| S3 | logarithmic sweep 50 Hz to 15 kHz, stereo, 48 kHz, FLAC | Matroska |
| S4 | pink noise (seed 1), stereo, 48 kHz, FLAC | MP4 |
| S5 | noise bursts at a syllable rate (4 Hz), mono, 48 kHz, MP3 at 192 kbit/s | Matroska |
| S6 | 1 kHz sine, stereo, 44.1 kHz, FLAC | MP4 |

`ci.yml`'s `check` job makes the six sources with the oracle FFmpeg, a
second each, on every run (`scripts/tests/test_bar_sources.py`), so a
source it cannot make fails there and not in a judged run.

1. **O1, decodes.** The oracle FFmpeg decodes the audio of every CoreAV
   output (`-v error -map 0:a -f null -`) with exit status 0 and no message:
   18 of 18.
2. **O2, the timeline.** For every CoreAV output, the oracle `ffprobe`
   gives the Opus stream `start_pts` 0, `initial_padding` equal to the
   summary's `pre_skip`, and `duration_ts` equal to the summary's
   `samples` and to the FFmpeg arm's `duration_ts`, within 48 samples
   (1 ms; the two resamplers may end a 44.1 kHz source a sample apart):
   18 of 18.
3. **O3, the bit rate.** The ratio of the Opus stream's `bit_rate`
   (`ffprobe`) to the FFmpeg arm's is within 0.85 to 1.15 on every input,
   and its median over the 18 within 0.95 to 1.05. The two libopus builds
   may differ in version, so the bar allows the drift of variable bit rate
   between them, not a different rate control.
4. **O4, quality.** On the tonal sources at 48 kHz (S1 to S3, 9 inputs),
   the SNR against the source, every output decoded by the oracle FFmpeg to
   48 kHz float (the source too) and compared over the presented samples,
   of CoreAV's output is at least the FFmpeg arm's minus 1.0 dB, per input.
   A waveform SNR does not measure a perceptual codec on noise (S4, S5),
   and on S6 the reference would be FFmpeg's own resampler, so those are
   judged on O1 to O3 only.

Speed is reported for information only, from the same shared runner (the
wall time of each arm's whole command, median of three): GitHub-hosted
runners vary in CPU model between jobs, so no claim is made from it.

## AAC audio

`coreav transcode --audio aac [--audio-bitrate KBPS]` encodes one audio
stream to AAC-LC with FFmpeg's built-in `aac` encoder, run as an
operator-provided program under policy record 0042, point 5, as
`ffmpeg -c:v libx264` is: nothing is linked.

The program is the `ffmpeg` that `--ffmpeg` names, else the file
`COREAV_FFMPEG` names, else `ffmpeg` on `PATH` ("The encoder program"),
whatever program encodes the video. None found is refused
(`unsupported_feature`, "no ffmpeg program for AAC audio"), and so is one
whose answer to `-h encoder=aac`, run as the encoder runs, does not
begin `Encoder aac [` ("has no aac encoder"), both before the audio is
decoded. Strict-safe mode refuses `--audio aac` before the input is
read, since the encoder is the `ffmpeg` program. The bit rate is
`--audio-bitrate`, 16 to 512 kbit/s, given to the encoder as `-b:a`;
without it the encoder's own default applies, which the summary gives as
`null` rather than restating it.

**Pipeline.** As for Opus, the audio is encoded before the video:

AAC availability is checked before source decoding with an empty 48 kHz
mono raw-PCM encode through the same argument owner and sandbox as the
real encode. Both starts are encoder-only invocations, never encoder-help
queries. The probe retains at most 64 KiB and requires a successful exit
with an EBML header. A normal nonzero exit naming the missing AAC encoder
is unsupported; malformed output, resource failures and signals remain
terminal errors. The real encode retains its complete Matroska readback.

1. `coreav-audio`'s `decode` reads the stream as it does for Opus (the
   first audio stream this build decodes, with container trimming applied) to
   32-bit float at the stream's own rate: nothing is resampled. More than
   two channels, and a rate other than the AAC rates of 8 to 64 kHz
   (ISO/IEC 14496-3 Table 1.18; an `mp4a` sample entry carries at most
   65,535 Hz), are refused (`unsupported_feature`), as are the edit lists
   and early stops that Opus refuses.
2. The samples go to `ffmpeg -nostdin -hide_banner -loglevel error -f
   f32le -ar RATE -ac CHANNELS -i pipe:0 -map 0:a:0 -c:a aac [-b:a BITS]
   -f matroska pipe:1`, through the sandbox launcher with the encoder
   program's limits ("Sandbox": no file writes, no core files, an address
   space of 2 GiB, the CPU time of "Limits", its own process group,
   killed at the time limit or on an error). It gets the samples on its
   standard input, never the file. A sample more than 72 dB above full scale
   (4096) is sent at that limit: FFmpeg 9.0.2's encoder can loop without end
   from about 30,000. Valid AAC can state such samples, and damaged files do.
   Audio that holds 16-bit integers as floats can exceed the limit too, and
   is then clipped there. The encoder of FFmpeg 9.1 also loops on some
   ordinary audio, for example 0.6 s of silence and then noise at 16 kHz,
   with `ffmpeg` alone too; there the time limit ends the encode. `libmp3lame`
   gets every sample as decoded: it can abort on loud ones, at once and with
   `ffmpeg` alone too. Of the containers FFmpeg writes to a pipe, Matroska is
   the one that keeps the encoder's delay (`CodecDelay`): ADTS has no field
   for it, and FFmpeg's fragmented MP4 leaves the edit list out.
3. Its standard output is untrusted (policy record 0042, point 3). As it
   comes, it goes to a spool file next to the output, within
   `max_spool_bytes` and within what the samples sent so far make (the
   frames that cover the largest delay and the samples, and one more, each
   of 8,184 bytes and 64 bytes of Matroska, and 64 KiB of header):
   an encoder that writes more is stopped at once. Once it has exited,
   `coreav_transcode::aac::read_output` reads the file with CoreAV's
   Matroska parser and takes only one audio track of `A_AAC`, stored as it
   is, at the rate and channels sent, whose `CodecPrivate` is the
   `AudioSpecificConfig` of AAC-LC at that rate and channels (object type
   2, 1,024-sample frames), alone or followed by the explicit signalling
   that the stream has no SBR (ISO/IEC 14496-3 1.6.2.1: `syncExtensionType`
   0x2B7, `sbrPresentFlag` 0), as FFmpeg writes it; a delay of at most two
   frames; frames of 1 to 8,184 bytes, the largest that ADTS carries (the
   decoder's buffer of 6,144 bits a channel bounds the average, and
   FFmpeg's encoder writes larger mono frames at 192 kbit/s); and as many
   frames as cover
   the delay and the samples, or one more. The frames are copied to a
   second spool file. The reader has a fuzz target,
   `coreav-transcode/fuzz`'s `aac_output`.
4. The MP4 writer replaces the source stream with the frames
   ([`remux.md`](remux.md), "One audio stream replaced"): an `mp4a` sample
   entry (the stream's rate, 16-bit sample size) with an `esds` box
   (ISO/IEC 14496-1 7.2.6.5: object type 0x40, an audio stream, the
   `AudioSpecificConfig` as read), media timescale the sample rate, every
   frame a 1,024-tick sync sample by default. The `coreav ffmpeg` adapter
   enables `TranscodeOptions::aac_mp4_tail`: a partially presented final
   frame ends at the delay plus the submitted sample count. Native
   `coreav transcode` retains complete frame durations and its existing
   output bytes; both representations are valid. Wholly padded final
   frames, stored encoder frames and Matroska output stay unchanged. An edit list presents the decoded
   samples from movie time 0 (from a Matroska stream's start, after an
   empty edit, as for Opus) and leaves out the delay and the padding (the
   edit's media time is the delay), and a `roll` group of distance −1,
   since a frame overlaps the one before it (ISO/IEC 14496-3 4.6.11).

The summary's `encoded_audio` (`docs/schema/transcode-v1.md`) names the
stream, its codec and rate, the encoder `aac`, the channels, the bit
rate asked, the samples presented, the delay (`pre_skip`) and the frames
(`packets`).

**Tests** (policy record 0042, point 6: decoder conformance and a quality
bar, never a hash of the encoded output): `coreav-transcode`'s unit tests
of the reader (every refusal) and of stand-in `ffmpeg` programs (`/bin/sh`
scripts without the `aac` encoder, failing, or writing without end, the
last stopped at once); `coreav-isobmff-write`'s `tests/replace.rs` with
an `mp4a` replacement in MP4 and Matroska sources; and `coreav-cli`'s
`tests/transcode.rs` with the pinned FFmpeg as the encoder, on FLAC in MP4
and Matroska and MP3 in Matroska at 44.1, 48 and 32 kHz: the summary
validated, two streams, the AAC stream LC at the source's rate,
`start_pts` 0 and `duration_ts` the presented samples, a clean decode;
six channels, 96 kHz, no `ffmpeg` and an `ffmpeg` without
`aac` refused first. Opus is selected before FLAC, and AAC input needs
the `aac` feature (`ci.yml`, job `isobmff-transcode`).
`tests/strict_safe.rs` checks that `--audio aac` is refused before the
input is read.

### AAC bars

Fixed before the run, judged by `scripts/aac_encode_check.py` in the
`aac-encode` workflow against the pinned oracle FFmpeg (the build
`scripts/oracle-ffmpeg.env` names, checked by `scripts/oracle_pin.py
--verify-bin`), the one the Opus bars use. The same FFmpeg is both arms'
encoder: CoreAV runs it as its AAC encoder program. Only a manual run of
the workflow judges the bars; a run for a pull request or a push builds
CoreAV and checks the oracle, and judges nothing. Each input runs two arms
on the same source:

    coreav transcode SRC OUT.mp4 --audio aac [--audio-bitrate K] --encoder ffmpeg --ffmpeg FFMPEG9
    FFMPEG9 -i SRC -c:v libx264 -c:a aac [-b:a Kk] OUT.mp4

The set: the six sources of the Opus bars (S1 to S6, made the same way),
each at three rates (the encoder's default, 64 and 192 kbit/s), 18 inputs.

1. **A1, decodes.** FFmpeg 9.0.2 decodes the audio of every CoreAV output
   (`-v error -map 0:a -f null -`) with exit status 0 and no message:
   18 of 18.
2. **A2, the timeline.** For every CoreAV output, `ffprobe` 9.0.2 gives
   the audio stream `codec_name` `aac`, `profile` `LC`, the source's
   `sample_rate`, `start_pts` 0, and `duration_ts` equal to the
   summary's `samples` and to the FFmpeg arm's `duration_ts`, exactly:
   neither arm resamples. 18 of 18.
3. **A3, the bit rate.** The ratio of the AAC stream's `bit_rate`
   (`ffprobe`) to the FFmpeg arm's is within 0.95 to 1.05 on every input,
   and its median over the 18 within 0.98 to 1.02. Both arms run the same
   encoder with the same settings; only the samples' way to it differs
   (CoreAV's decoder and a pipe, against FFmpeg's decoder).
4. **A4, quality.** On the tonal sources (S1, S2, S3 and S6, 12 inputs),
   the SNR against the source, every output decoded by FFmpeg 9.0.2 to
   48 kHz float (the source too) and compared over the presented samples,
   of CoreAV's output is at least the FFmpeg arm's minus 0.5 dB, per
   input. Noise (S4, S5) is judged on A1 to A3 only, as for Opus.

Speed is reported for information only, from the same shared runner (the
wall time of each arm's whole command, median of three), as for Opus.

## Audio-only output

Audio-only encoding uses the same decoded samples and checked encoder
output as a video transcode. It does not create or decode a video stream.
The public `audio::encode` returns an opaque `EncodedAudio`; its
`write_mp4` method writes one audio track with the encoder's sample entry,
packets, roll groups and presentation edits. Encoding does not select a
container. This writer supports MP4 and M4A; Ogg ("Ogg Opus output") and
Matroska ("Opus in WebM and Matroska") have their own.

`coreav ffmpeg -i INPUT -vn -c:a aac OUTPUT.mp4` and
`coreav ffmpeg -i INPUT -map a -c:a aac OUTPUT.m4a` use this path.
`-map 0:a:0` selects one audio stream explicitly. Opus uses
`-c:a libopus` and an MP4 output in a `libopus` build. `-b:a` and
encoder defaults are the same as for video transcodes. The standalone
`coreav transcode` command still requires video.

The output starts at the input's start time, the time its first audio or
video stream starts, selected or not, or a subtitle or data stream less than
a second before it, as with `ffmpeg`. Audio that starts later keeps the
rest of its delay as an empty edit in MP4 and M4A, before the edit that
removes the encoder's delay, so the first sample is presented at its own
time. FFmpeg presents the encoder's delay as sound there and states a start
earlier by it. An MP3 file has no start, so its first sample is the audio's.
No silence is encoded for a leading empty edit. Where the edits after it
present nothing, the encode is refused, because the delay can be hours long.
Several empty edits are the exception when the edits after them present none
of the first 64 packets, or begin inside one: their silence is the whole
output.

Audio encoded beside encoded video from an MP4 or MOV source starts late in
the same way, in MP4, Matroska, HLS and FLV (`TranscodeOptions::audio_start`):
the output has FFmpeg's packets at FFmpeg's times, and none for the time
before them. The silence cost 23 packets for half a second, and 168,749 for an
hour. `ffprobe` shows two differences from FFmpeg's file, as for audio alone.
The start in MP4 is later by the encoder's delay. The length follows from it,
and in Matroska and FLV it is where the audio's presentation ends, not its
last packet. Where the edits after the delay present nothing, the silence is
still encoded beside video, except in FLV and as MP3. So is the delay of a
source whose start `ffprobe` does not state. `coreav transcode` keeps the
silence.

Commands selecting other streams beside the encoded audio, multiple audio
streams, video encoder settings, trim options or source dispositions
are refused before encoding, and so are
chapters in another output than MP4, M4A or MP3. M4A accepts
AAC only. `-map_metadata -1` on M4A discards source tags. Encoder-generated
container tags, file sizes and compressed bit rates need not be identical
to FFmpeg's, since CoreAV writes the container and decodes the source.
Missing encoder programs and unsupported sources leave no published output.

MP4 and M4A output keeps the tags of the file and the stream as a copy of a
Matroska file does, with the same limits and warnings
([`mkv-remux.md`](mkv-remux.md), "Tags"). `EncodedAudio::write_mp4` takes them as
`Mp4Tags`, and so does the audio encoded beside a copied video, whose file tags
are those of the first input instead. The tags that describe the source's
encoding, `iTunSMPB` among them, have no item there. Differences from FFmpeg:

- The track keeps its name. FFmpeg writes a stream's `title` as the name of an
  MP4 track and reads it back as `name`, so it loses the name of an MP4 source,
  and it writes none in M4A.
- The language of a Matroska source is an ISO 639-2/T code. That of an MP4 source
  is written as it is stored, or as `und` when it is not three letters.
- The file does not name FFmpeg as its writer.

The warning about tags that are not in the output speaks only of what MP4 has a
place for. The reader lists the items it left unread for their size
(`coreav_isobmff::Metadata::unread`), and Adobe's `XMP_` box, a free-form item or
the name of another track raises no warning.

A source in MP4 whose handler name has 256 bytes or more is refused: the reader
cuts it there, so the rest would be lost without a word.

### Ogg Opus output

`write_ogg` writes the same checked Opus packets as one Ogg stream (RFC
7845, over the pages of RFC 3533). `coreav ffmpeg` selects it with `.ogg`,
`.opus`, `-f ogg` or `-f opus`. The `opus` format takes no video and
defaults to libopus; the `ogg` format's defaults are Theora and Vorbis,
which CoreAV does not encode, so it needs `-c:a libopus` and no video.

RFC 7845 leaves the page size, the comments and the start open. These
follow the pinned FFmpeg, observed as a black box:

- `OpusHead` and `OpusTags` each end their own page. The input sample rate
  field is the rate the encoder is given ("Opus encoder options").
- An audio page ends with the packet that brings it to 48,000 samples, or
  at 255 segments, where a packet can continue on the next page. The last
  packet's page ends the stream; there is no empty page after it. Late
  audio can need one page more (below).
- Granule positions count from the audio's start in the file, so delayed
  audio keeps its delay and needs no silence. The last one is the start,
  the pre-skip and the submitted samples together, which trims the padding
  (RFC 7845 section 4.4).
- Comments are the encoder's name, the source stream's tags, then the
  file's tags whose names the stream does not have. The file's creation time
  and encoder are left out. `track`, `disc`, `album_artist` and `comment`
  are written as `TRACKNUMBER`, `DISCNUMBER`, `ALBUMARTIST` and
  `DESCRIPTION`.

The serial number is random, as in FFmpeg, because files joined into one
chained stream need different ones (RFC 3533 section 4). Two runs therefore
differ in that field and in the page checksums.

Standard output is written only after the whole encode has succeeded, so a
refusal can still go to the fallback. Its spool file is in the system's
temporary directory. Encoded standard input is not taken: it would have to
be read to its end first, which a live source does not have.

Two results differ from FFmpeg's:

- **Late audio that fits on one page.** The start is the first audio page's
  granule position less the samples of the packets that end on it, and a page
  that also ends the stream can state fewer samples than it holds (RFC 7845
  sections 4.4 and 4.5). One page therefore cannot give both a late start and
  a trimmed end: `ffprobe` reads FFmpeg's as starting at 0, with the padding as
  audio. CoreAV puts the last packet on a page of its own. A last page cannot
  trim an earlier page's packet either, so audio that fits in one packet (up
  to 648 samples at 20 ms) is encoded with a packet of silence before it, which
  the pre-skip covers (section 4.2). An empty packet in their place is not enough:
  libopus decodes the next packet as the stream's first, but FFmpeg's own
  decoder does not.
- **The length of an MP4 source.** It is what the sample durations and the
  edit list declare, as in every output ("The length of an MP4 source"
  below).

`ffmpeg_ogg` compares complete files with the pinned FFmpeg: headers,
comments, page flags and granule positions, packet counts and every
`ffprobe` stream and format field except the writer's name and the sizes.
Packet bytes are not compared, because the two builds of libopus can differ.

### Opus encoder options

`coreav ffmpeg` gives libopus the settings FFmpeg's `libopus` encoder
documents and shows as a black box: `-ar`, `-ac`, `-vbr`, `-application`,
`-frame_duration`, `-compression_level`, `-cutoff`, `-fec` and
`-packet_loss`. `coreav_worker::opus::Settings` carries them to the encoder
process as numbers, which checks them again before it opens the encoder.
Values that FFmpeg refuses are refused before the encode and reach the
fallback, whose message is FFmpeg's own. They apply to audio alone and beside
a video encoded with libx264.

- **Numbers.** A value can have a fraction, an exponent or a suffix `k`, `M`
  or `G`. It is compared with the option's range first and then rounded, halves
  to even. A frame duration is instead cut to whole samples at 48 kHz. Only
  the last of a repeated option is read. FFmpeg's expressions (`5*4`, `max`)
  and hexadecimal numbers are left to it.

- **Rate.** The encoder takes 8, 12, 16, 24 or 48 kHz. Without `-ar` it is
  given the rate nearest the source's, the higher of two as near: 11,025 Hz
  becomes 12,000, 32,000 becomes 24,000 and 36,000 becomes 48,000.
  `coreav transcode --audio opus` keeps 48 kHz. Timestamps, the pre-skip and
  sample counts are at 48 kHz whatever the rate (RFC 7845 section 4).
- **Channels.** More than two are coded with channel mapping family 1 in the
  order of RFC 7845 section 5.1.1.2, for the layouts it defines: 3.0, quad,
  5.0, 5.1, 6.1 and 7.1. `-ac` mixes to 1 or 2 with the gains of
  `audio-decode.md`. FFmpeg gives the encoder 16-bit samples for a 16-bit
  source and floats otherwise, and only the first mix is scaled to stay
  within full scale, so `Options::unscaled_mix` leaves that out for the
  others. The encoder is told the 16-bit depth.
- **FLAC's speakers.** A FLAC stream's `WAVEFORMATEXTENSIBLE_CHANNEL_MASK`
  (RFC 9639 section 8.6.2) decides its layout. A stream of more than two
  channels whose mask is none of the layouts above, such as 2.1 or 4.0, is
  refused before the encode, with or without `-ac`. FLAC's default five and
  six channels in Matroska are taken as 5.0 and 5.1, where FFmpeg names them
  5.0(side) and 5.1(side) and encodes them only with `-ac`. Opus in MP4 whose
  mapping family names no speakers (RFC 7845 section 5.1.1.3, RFC 8486) is
  encoded only as mono, from 5, 6 or 8 channels. A mask on a mono or stereo
  stream in Matroska is ignored; FFmpeg refuses most masks that are not the
  default for that count.
- **One encoder.** Mono and stereo also use libopus's multistream encoder,
  with one stream, which gives FFmpeg's packets. The single-stream encoder
  wrote an empty packet for every 2.5 ms below 9,600 bits a second, so the
  file was silent.
- **Depth.** That depth is the encoder's noise floor, so it spends fewer bits
  on a 16-bit source's quiet parts than when it was told 24 bits, and its
  packets differ. Times, trimming and sample counts do not depend on it. With
  the same libopus the packet sizes are then FFmpeg's to within a byte or two
  a file.
- **Packet duration.** 2.5 to 120 ms. Below 10 ms the encoder runs in its
  low-delay mode, because the speech modes need 10 ms (RFC 6716 section
  2.1.4). MP4's roll distance is the packets that cover 80 ms.
- **Checks.** The packet reader takes the settings: every packet must code
  the duration asked, and a surround packet's streams, all but the last
  self-delimited (RFC 6716 Appendix B), must code the same one. The tests and
  the fuzz target judge packets with a second parser, `tests/opus_reference`.

CoreAV follows the specification where the pinned FFmpeg does not:

- In 5.0 and 6.1 FFmpeg gives the encoder some channels in another order
  than the header declares, so the centre plays from a surround speaker.
  CoreAV's channels play where they were.
- Below 48 kHz FFmpeg writes MP4's edit list in samples of the encoder's
  rate, so 156 to 260 samples of the encoder's delay stay in the
  presentation, and its roll distance grows by the same ratio. Its Matroska
  output then starts at 6 to 13 ms. CoreAV's pre-skip is 312 samples and
  the audio starts at 0 in both.

### Opus in WebM and Matroska

`write_matroska` hands the same checked packets to the Matroska packet
writer (`mkv-write.md`) as one track. `coreav ffmpeg` selects it when the
only output stream is audio encoded with libopus into `.webm`, `.mka`,
`.mkv`, `-f webm` or `-f matroska`. A video beside the audio keeps the
transcode path.

RFC 9559 leaves these choices open. They follow the pinned FFmpeg, observed
as a black box:

- A packet's time and CodecDelay are each rounded to a millisecond, halves
  away from zero, and then added. The first two blocks of audio that starts
  at 0 are therefore at 0 and 21 ms.
- The last packet's DiscardPadding is exact to the nanosecond. Its
  BlockDuration is what is left, in milliseconds.
- Segment Duration and the track's `DURATION` tag are the end of the last
  block, with CodecDelay in it: 2.508 s for 2.5 s of audio. The Matroska copy
  path writes the presentation end instead.
- Tag names are written in upper case with `_` for a space, `track` as
  `PART_NUMBER` and `performer` as `LEAD_PERFORMER`. The file's `title` is
  the Segment title and the stream's is the track name. Creation times are
  left out.

FFmpeg reads a language at the end of a tag name (`title-eng`) as the tag's
language, from its own list of languages. Such a name is refused before the
encode, and so is a stream language that is not three lowercase letters. A
source is refused too, unless `-map_metadata -1` drops the tags anyway, when
the readers leave a tag out or place it unlike FFmpeg:

- tags past the limits in "Source tags over 1 MiB" below, or tags that need
  more than 16 MiB once each nested Matroska tag repeats its parents' names;
- a text tag set twice in one MP4 track, which FFmpeg joins too and of which
  the reader keeps the last.

A text tag inside an MP4 track (`ilst` or QuickTime user data) is the stream's,
as in FFmpeg. FFmpeg gives the file every other tag of a track: numbers,
locations and `----` items.

Two results differ from FFmpeg's:

- **Audio that fits in one packet** (fewer than 648 samples) is encoded with
  960 samples of silence before it, which CodecDelay covers, as late audio of
  that length is in Ogg. FFmpeg's Matroska reader leaves out the DiscardPadding
  of a packet that CodecDelay trims, so it plays 648 samples of its own file
  whatever the source's length.
- **A last packet with less than half a millisecond left** has a BlockDuration
  of 0. RFC 9559 section 5.1.3.5.3 requires the element in a track with a
  DefaultDuration. FFmpeg leaves it out, and counts the whole packet in the
  Segment Duration.

Clusters are the packet writer's, so FFmpeg's can start one block earlier.
`ffmpeg_opus_matroska` compares every `ffprobe` format, stream and packet
field with the pinned FFmpeg's, except the writer's name, sizes, positions
and bit rates, and the number of samples the pinned FFmpeg decodes.

### Gaps between the source's packets

A recording that lost packets, or whose clock drifts, has audio packets that
do not start where the one before ends. FFmpeg adds no silence for them. It
gives each encoded packet the time of the source, so that the gap falls between
two packets. MP4, M4A, Matroska and WebM outputs do the same
(`Gaps::Report`), from `coreav ffmpeg` and from `coreav transcode`:

- The decoder says before which sample the time jumps, and by how much. A
  shift no larger than one tick of the source's clock is rounding and is
  ignored. The distance is measured from the first packet, so ignored shifts
  do not add up.
- An encoded packet takes the time of the first sample it plays. FFmpeg takes
  that of the first sample it gave to the encoder for this packet, which comes
  after it by the encoder's delay. The one packet across an edge can therefore
  be on the other side of it.
- Where the source's packets overlap by more than an encoded packet lasts,
  packets start one tick apart in MP4, and at equal times in Matroska, until
  the time has caught up. Both programs decode every sample of such files.
- In MP4 a sample lasts to the start of the next one. A Matroska block states
  what it plays.
- What `CodecDelay` or an edit list leaves out at the start is a number of
  samples. Packets that go back to the start are not left out a second time.
- An MP4 edit list ends by the packets' times. Samples that run into the next
  packet's time do not count towards its end, so packets that overlap keep all
  their samples, up to the last.
- `-ss` and `-t` beside an encode count time, not samples. Where `-ss` falls
  in a gap, the packets have FFmpeg's times, but the edit list leaves out the
  encoder's priming before the first of them and ends the last one at the
  limit. FFmpeg plays both.

**Ogg** cannot hold this. The position of a page must grow by exactly the
samples its packets hold (RFC 7845 section 4.1). There the audio itself is kept
within 20 ms of the source's times (`Gaps::Fill`): a longer gap becomes silence,
and in an overlap the samples whose time has passed are left out. FFmpeg lets
the position jump instead. The section's own repair for lost packets, empty ones
that ask for concealment, covers only multiples of 2.5 ms and no overlaps.

In files joined by FFmpeg, the AAC priming of each file but the first overlaps
the end of the one before it. FFmpeg's Ogg file keeps the priming, with
positions that grow by less than its packets hold. Here only the priming is left
out, so that every part starts with its video.

Only an offset that lasts is corrected. A recording made with FFmpeg's
`-use_wallclock_as_timestamps 1` gives all packets of one read from the network
the same time, and the next read makes up for it. So while packets are off their
place, they are held back until the times return, and are then joined with
neither a cut nor silence. An offset that has not returned after one second of
sound, or 1,024 packets, is corrected where it began. An overlap in the last
second of a file is joined, and a gap there is filled. What is held back is
decoded sound of at most one second and one packet: 384 kB for 48 kHz stereo in
32-bit samples. Packets on their place are not held back.

Where the times of that second grow by less than half of its length, it can
have come in one burst. FFmpeg writes the same times where it joins two files at
a point between key frames, though: it never lets the times of a copy go back,
and gives all packets from the key frame to the point nearly one time. Those
repeat sound and are cut. So such a second counts as a burst only

- in the first fifth of a second of the stream, as the first segments of a live
  HLS stream, for which no later gap makes up, or
- when the corrections of ten seconds cancel out to within a quarter: a longer
  read and the pause after it, or a stall and what it held up.

The file is then encoded again with all packets joined, real gaps and overlaps in
it included. Nothing more is held back for this, but the encode takes up to twice
as long. When less time is left than the first encode took, its result is kept.

A join that repeats sound is joined too when a gap of the same length follows
within ten seconds. Sound is still lost in a live stream that connects again in
the middle of a recording, as its first segments look like a join, and in a first
burst shorter than about half a second. An overlap whose packets keep their pace
is corrected even when a gap makes up for it.

Silence counts toward `max_output_samples`, as decoded samples do. A gap that
would pass the limit is closed. When the encode with silence fails on a limit
that the encode without it keeps, when it has no samples, or when more of the
source's samples would be left out than written, the packets are joined, as they
were before. No time in a file makes an encode fail.

MP3 files, WAV, raw PCM and AVI join the packets, as FFmpeg does.

### Source tags over 1 MiB

The readers hold one box or element of at most 1 MiB, and skip a longer tag.
An encode of audio alone to Ogg, MP3, WebM or Matroska reads the source again
with `max_large_tag_bytes` at 16 MiB when a tag was left out, or when a
Matroska title made the first read fail. A copy to WebM or Matroska, a video
encode to Matroska, and a copy or a video encode of a Matroska source to MP4 do
so for a tag, not for a title, which stays refused over 1 MiB. Every other
output plans without the long tags: it could not keep them,
and would refuse the command for them.
`coreav ffprobe` reads the sections it prints with this limit: see "Long tags" in
[compat-cli.md](compat-cli.md).

- The 16 MiB are for all long tags of a file together, besides the 16 MiB for
  the rest, so a long tag never displaces a short one. FFmpeg's Matroska reader
  leaves out a single tag over 16 MiB.
- Text counts at the size it is held in, where each invalid byte becomes a
  replacement character of three.
- A long Matroska tag is copied for each track it names, as the short ones are.
  The copies have a budget of their own, twice what the long tags count for, so
  they never displace a short tag. Tracks past it miss the tag, which is then
  left out as one past the limit is. A long title counts against it too.
  Rejected: copies without a budget, as a file can name 1,024 tracks.
- An MP4 tag counts by its item list value. A cover picture over 1 MiB is
  still skipped, and so is a user data atom: QuickTime states the size of its
  text in 16 bits.
- A Matroska tag counts by its `Tag` element, which usually holds every tag of
  the file or of a track, and a title by its `Info` or `TrackEntry`.
- The elements in long Matroska tags count towards `max_elements` too. When
  that ends the second read, the first one's report is used, without the long
  tags.
- Past the limit, Ogg and MP3 output, a Matroska copy and a video encode to
  Matroska leave the tag out, and an audio encode to WebM or Matroska is
  refused. For a copy and a video encode the limit counts what the output
  holds: see [mkv-write.md](mkv-write.md).
- The Matroska reader cannot leave out a title. A command that cannot read one
  is refused: past the limit for these four outputs, over 1 MiB for the others.

Peak resident memory of the `coreav` process on macOS, over an encode of half a
second of audio to these outputs:

| Source tags | CoreAV | Pinned FFmpeg |
|---|---|---|
| none | 19 to 21 MiB | 16 to 19 MiB |
| one of 15 MiB | 66 to 96 MiB | 71 to 107 MiB |
| 15 of 1 MiB and one of 15 MiB | 142 to 243 MiB | 141 to 268 MiB |
| 15 of 1 MiB in invalid text and one of 15 MiB, in MP4 | 219 to 380 MiB | 123 to 197 MiB |

The last row is the most measured. Its short tags take 45 MiB once their text is
replaced, as the limit for them counts stored bytes.

### Audio-only output bars

Fixed before the first audio-only comparison: correctness requires the
output codec, profile, sample rate, channel count, start time and
presentation duration to agree with the pinned FFmpeg for the same
supported command. The start of a delayed stream in MP4 or M4A is the
exception: it is the source's own, and FFmpeg's is earlier by the encoder's
delay. The output must decode without errors. Source trimming is applied
once, and output encoder delay and padding are removed once.
AAC sources run only with the `aac` feature. No size or speed claim is
made, and lossy output does not have a bit-identity bar.

The existing generated Opus-in-MP4 presentation fixture also runs through
the audio-only path and must produce the same audio timing as the video
transcode. Its exact source contract and two-pair padding predicate stay
unchanged ("Decoded audio source correctness bars"); no new duration
tolerance is introduced.

`ffmpeg_audio_only_encodes_match_the_oracle_timeline` runs FLAC and AAC in
MP4, and MP3 and Opus in Matroska, through AAC in MP4 and M4A and Opus in
MP4. It also checks channel layouts, time bases, the output stream count
and clean audio decoding. Its source video is MPEG-4 Part 2, which need
not have a decoder in the build. The AAC-disabled build refuses AAC
sources rather than silently decoding them through FFmpeg. The companion
refusal test checks that unsupported options, a missing encoder and
strict-safe AAC encoding publish nothing. Both tests run in CI's whole
transcode fixture target with and without `aac`.

## MP3 audio

MP3 encoding uses the operator's `ffmpeg -c:a libmp3lame` as a separate
resource-limited process under policy record 0042. CoreAV supplies decoded
float PCM, never the input file. The process writes MP3 on standard output
to a bounded spool, using only raw-input and encoder options. CoreAV owns
the ID3 and Xing/Info adaptation and every destination container. The
encoder keeps its existing pipe transport, process limits and sandbox;
allowing it to write a seekable file would weaken the no-file-writes rule.
MP3 checks availability with an empty raw-PCM encode, not an encoder-help
command. Both starts are encoder-only MP3 invocations; an unavailable
encoder is refused before source decoding or output publication.
At EOF, CoreAV adds
an explicit zero guard to finish a complete codec frame: for N presented
samples and a frame size F, G = (F - N mod F) mod F. F is 1,152 at
32, 44.1 and 48 kHz, and 576 at the lower supported rates. The reader
validates all N + G fed samples, and the writer adds G to its final
padding field so that the published file presents only N. CoreAV's reader
checks the bounded ID3v2.4 software identity and every complete Layer III
frame through the exact end of the spool, with no resynchronization or
trailing metadata. Headers must retain the submitted rate and channels,
and constant-rate mode must retain its bit rate. The raw pipe has no
gapless tag: the adapter uses libmp3lame's documented default 576-sample
encoder delay, plus the 529-sample decoder delay. With frame-aligned fed
PCM, the encoder must produce exactly 1,152 additional decoded samples;
CoreAV rejects a different total instead of deriving arbitrary padding
from it. The stored delay is 576 and the stored final padding is 576 + G.
This contract is specific to the external libmp3lame encoder, not a general
MP3 parser or a claim that raw frames describe their presentation.
Readback checks the
encode deadline before and after source reads, including buffered reads;
a single synchronous source operation cannot be interrupted.

These checks add a bounded frame walk and a clock check at each
readback source call. Packet listing retains one codec-state flag; no
throughput or instruction-count improvement is claimed.

The encoded stream's description distinguishes MP4 sample entries from
MP3 gapless metadata. The MP3 writer emits its own ID3v2.4 header and
Xing/Info frame, then copies only checked audio frames. The first frame
contains the frame/byte counts, seek table and encoder delay/padding from
the [MP3 Info Tag specification](http://gabriel.mp3-tech.org/mp3infotag.html).
The decoder delay is the 528-sample filterbank delay plus one sample
documented by the [LAME technical FAQ](https://lame.sourceforge.io/tech-FAQ.txt);
it is not counted twice in the stored encoder-delay field. ID3 text uses
the [ID3v2.4 structure](https://id3.org/id3v2.4.0-structure) and
[frame specification](https://id3.org/id3v2.4.0-frames).
Chapters are `CHAP` frames with their titles, and a `CTOC` frame lists them
([Chapter Frame Addendum](https://id3.org/id3v2-chapters-1.0)). The table
counts its entries in one byte. With more than 255 chapters it is left out,
where FFmpeg writes a wrong count.
The raw output's `Lavf` software identity is retained in ID3. The real
encoding command's bounded standard-error tail supplies its declared
`Lavc` encoder identity for the information tag. Progress statistics are
disabled, and missing or ambiguous identities fail closed. No version is
inferred from a different library's version.
The fixed delay and flush contract is qualified against the pinned
FFmpeg build, not independently signalled by raw MP3 frames. An operator's
custom libmp3lame build with a changed encoder delay is outside this contract.

**Information-frame byte parity.** The TOC describes approximate seek
positions, not an ISO-mandated rounding algorithm. The
[Xing header description](https://teslabs.com/openplayer/docs/docs/specs/mp3_structure.pdf)
defines each entry as a position scaled by 256 over the MPEG audio byte
length; the Info Tag specification retains that layout for CBR.
Compatibility with the pinned FFmpeg requires an additional rounding
choice, established from generated files rather than implementation source.
For `N` audio frames, let `S` be the smallest power of two such that
`floor(N / S) < 400`, and let `K = floor(N / S)`. Entry zero is zero.
For percentiles `p = 1..99`, the chosen byte position is immediately after
audio frame `S * (floor(K * p / 100) + 1)`, counting frames from one.
The position includes the information frame but excludes ID3. Scale it by
256 over the total MPEG audio byte count, truncate, and clamp to 255.
Below 400 frames this differs from ceiling at exact integer percentiles.
At and above 400 frames it also retains the oracle's coarser seek positions.
The information frame uses mono or ordinary stereo, not the audio frame's
joint-stereo mode. Constant-rate output retains its encoded bitrate as a
minimum; quality-selected output uses the smallest frame that holds the
tag. The `Info` versus `Xing` identifier follows observed audio bitrate
variation, so constant-bitrate silence in quality mode still writes `Info`.
Short information frames retain the oracle's 190-byte checksum span with
zero extension, without publishing those extra bytes.
The regression compares complete output files from lossless inputs in CBR
and VBR modes. It checks the reference's actual audio-frame count before
comparing bytes, with counts around integer percentiles and seek-table
resolution changes at 400, 800 and 1,600 frames. The matrix includes mono
and stereo, MPEG-1, MPEG-2 and MPEG-2.5, tonal and silent input, with no change to encoder selection
or native command admission. Existing non-frame-aligned EOF differences
remain outside complete-file equality.

**MP3 while the input arrives.** A program can write raw PCM into
`coreav ffmpeg` and read the MP3 as it is made, for speech or a live stream,
so an encode of `-f s16le` input to `-f mp3` on standard output has a path of
its own (`audio::LiveMp3`) with no spool file:

- *Same encoder and samples.* The encoder's command is the one above, and it
  gets the samples as floats. FFmpeg writes the same bytes for them as for
  the 16-bit samples.
- *Same bytes.* A pipe has no place for an information frame, whose counts are
  known only at the end. FFmpeg leaves it out and writes the ID3 metadata and
  the frames, which is what the encoder process writes too. There is no zero
  guard, because nothing could tell a reader to trim it.
- *Checked in passing.* `mp3::FrameReader` applies the readback's checks to
  each frame and passes it on once it is complete, so that an encoder that
  writes something else is stopped at that frame. The number of frames is
  checked at the end.
- *Same delay.* The PCM goes to the encoder as each read returns it, and every
  frame is flushed. At 8, 16, 24 and 48 kHz the output is as far behind the
  input as FFmpeg's.
- *No refusal after the first read.* The options, the strict-safe mode, the
  encoder program and its libmp3lame are all checked before the input is read,
  so the fallback gets the whole pipe. A failure after that ends the command
  with status 1.
- *A signal ends the input.* After the first SIGINT or SIGTERM the PCM read so
  far is encoded and written whole, and the command exits with 255, as
  FFmpeg does. It stops at once also when the pipe is open and idle, where
  FFmpeg waits for the next bytes or the end. A signal more than half a second
  after the first has its default effect and ends the process.
- *A limit on standing still, not on the time.* Whoever writes the input or
  reads the output sets the pace, and a live stream may never end, so the
  encode has no deadline, like other encodes ("Limits"). An encoder that takes
  no input and gives no output for an hour is killed and the command fails
  (`encoder::Limit::Stall`). The hour runs only while a block waits for the
  encoder or after the input has ended. Waiting for the input does not count,
  nor does the time a reader of the output takes, or time in which `coreav`
  itself is stopped. An encoder that stops while the input is silent is noticed
  once more input waits for it or the input ends.
- *A day of processor time.* The sandbox gives the encoder 24 hours of processor
  time, so that one that loops ends even after `coreav` was killed and nothing
  watches it. On an Apple M5 Pro that is enough for about 100 days of 48 kHz
  stereo or 320 days of 24 kHz mono. A longer stream ends with an error. The
  limits on memory and open files and the rest of the sandbox are those of other
  encodes.
- *Every byte counts as progress.* The samples go into the encoder's pipe in
  writes that a pipe takes whole, and what the pipe still holds is read with
  `FIONREAD` on Linux and `fstat` on macOS, so a single byte the encoder takes
  is seen. The pipe is closed only once it is empty, because nothing says
  afterwards what the encoder still has to take. On other systems each write
  of 4,096 bytes that the pipe takes counts, and the end of the input does.
- *The end of the encoder ends the command.* The input is read on a thread of
  its own, because a read that waits cannot be interrupted. When the encoder
  exits or is killed, the command fails at once, also when whoever writes the
  input keeps it open and sends nothing.

An input that ends inside a sample loses that part, as with FFmpeg; one that
has no whole sample is an error. `-ar` and `-ac` after the input may only
repeat the input's rate and channels. Output to a file, and MP3 on standard
output from other inputs, still go to the fallback.

The compatibility surface is `-c:a` or `-acodec libmp3lame`, default MP3
encoding for `.mp3` or `-f mp3`, `-b:a` and `-q:a`/`-qscale:a`/`-q`, with `-vn`
or one selected audio stream. The source's supported MP3 sampling rate is
kept; channels are mono or stereo. Quality selects VBR, with a finite
value from 0 to 9; absent quality selects the encoder's default or the
requested constant bit rate. No source-rate conversion, sample-format
conversion option, cover-art encoding or AVI/FLV writer is added.

The existing AVI writer takes MP3 frames from this same feeder and audited
reader. Its bounded adapter retains every complete frame, without adding
an ID3 or Xing/Info header or applying a presentation trim. AVI keeps its
existing frame clock and byte-rate calculation. A complete-file regression
compares the result with the former raw-pipe invocation and the unchanged
AVI writer, including the final-frame boundary cases. AVI source decoding
and its limits remain owned by the AVI caller.

**Known boundary difference.** The pinned FFmpeg clamps final discard
padding when r = N mod F is from 1 to 46, presenting N + (47 - r)
samples instead of N. CoreAV preserves the original N samples. This
difference applies to those MP3 boundary lengths only, not to other
timing differences. Both pinned FFmpeg and ffprobe read CoreAV's seekable
file at its original length. The boundary regression covers r = 1, 46
and 47 at 48, 22.05 and 8 kHz, including endpoint quality. The MP3
timeline comparison uses this exact predicate; it does not admit a
duration tolerance or change the existing Opus fixture predicate.

**MP3 in MP4.** `-c:a libmp3lame` also writes MP4 output, alone or beside
the video encoded with libx264, from the same feeder and audited frames,
without ID3 or a Xing/Info frame. The track is `mp4a` with an `esds` whose
object type is 0x6B (ISO/IEC 11172-3) at 32, 44.1 and 48 kHz and 0x69
(ISO/IEC 13818-3) at 16, 22.05 and 24 kHz, and no DecoderSpecificInfo:
every frame carries its own header (ISO/IEC 14496-1 7.2.6.6, Table 5).
8, 11.025 and 12 kHz have no object type and are refused, as FFmpeg refuses
them. Every frame is one sample of 1,152 or 576 ticks at the source's
sample rate, and the last one ends with the presentation when it is only
partly presented. The edit starts at media time 1,105, the encoder's and
the decoder's delay, and presents the N samples encoded. Without video,
audio that starts late keeps its distance as in the other MP4 outputs
("Audio-only output"), and beside encoded video too. There, audio that starts
before time 0 is refused, and so are audio that presents nothing after its
delay, copied audio, `-frames:v` and Matroska output; `-ss` and `-t` are in
"Seeks and output limits".

**Known deviation: every MP3 frame is a sync sample.** The track has no
`stss`, so each frame is marked as one (ISO/IEC 14496-12 8.6.2), and no
sample group says otherwise. That is not what the specification asks for. A
Layer III frame may take part of its data from the frames before it, up to
511 bytes back, or 255 at 24 kHz and below (`main_data_begin`, ISO/IEC
11172-3 2.4.2.7 and 13818-3), and a decoder that starts at such a frame
gets its first samples wrong. Listing only the frames without such data
would be exact, but an encode can have a single one, its first, and every
seek would then decode from the start of the file. FFmpeg marks every frame
too, so a player treats both programs' files alike: after a seek it can
start at any frame, and the sound can be wrong for the first frames.
Playing from the start is not affected.

The `esds` states the decoding buffer and the bit rates ISO/IEC 14496-1
7.2.6.6.2 defines: `maxBitrate` is the most bits of the frames that start
within one second, `avgBitrate` the frames' bit rate, or 0 when they differ,
and `bufferSizeDB` the bytes a buffer filled at `maxBitrate` must hold.
FFmpeg writes a buffer size of 0 and the measured average in both rates.

The boundary difference has another form here. When N is at least a frame
and r is from 1 to 47, the pinned FFmpeg times the last, wholly padded, frame
1,152 - r (or 576 - r) samples after the one before it, and its edit presents
N samples, or up to that frame when that is more: N + 47 - 2r for r up to 23.
A frame decodes to 1,152 or 576 samples, so CoreAV keeps that distance
between samples (ISO/IEC 14496-12 8.6.1.2), and its edit presents the N
samples encoded.

The files therefore read back differently, though both store the same
frames. For r from 24 to 47 FFmpeg's last frame starts inside its edit of N
samples: the pinned `ffprobe` lists one more packet than for CoreAV's file,
and the pinned `ffmpeg` decodes N + r samples from it. For r up to 23 the
packets are as many, and FFmpeg's file decodes to the length of its edit.
CoreAV's decodes to N in every case. From r of 48 on, the files are alike.

An output shorter than a frame has no such early packet. Below 47 samples
FFmpeg's edit presents 47, and its file decodes to 47; CoreAV's edit presents
N and its file decodes to N, from as many packets. From 47 samples on the
files are alike. All of this also holds when a seek or a limit sets N.

### The length of an MP4 source

An audio output of an MP4 source has the samples that the sample durations
and the edit list declare (ISO/IEC 14496-12 8.6.1.2 and 8.6.6). A last packet
that lasts less than it decodes to ends early (`Options::trim_last_packet`),
as the encoder that wrote it asked, whether or not an edit list ends there
too. An encoded output then has no padding in it that was the source's.

- **AAC and MP3.** FFmpeg gives the same length for most files. It encodes the
  last packet whole, up to a packet more, when the file is fragmented and when
  the media edit follows an empty edit. AAC in Matroska has no trimmed end in
  FFmpeg's file; CoreAV writes one.
- **Opus.** The last sample's duration excludes the padding (Opus in ISOBMFF
  section 4.3.4). FFmpeg keeps the padding. So does CoreAV's PCM output of an
  Opus source, raw or in MP4, when no edit list ends earlier: that decode is
  qualified for complete packets
  ([opus-pcm-eligibility.md](opus-pcm-eligibility.md)). PCM in AVI does not
  take that decode, so it ends where the last sample's duration does, up to a
  packet before FFmpeg's.
- **FLAC.** A sample's duration is its frame's block size, and FLAC has no
  padding (FLAC in ISOBMFF section 3.3.4). A shorter one contradicts the
  frame, which stays whole, as in FFmpeg.
- **Several MP3 frames in the last sample.** The duration counts from the
  sample's first frame and can only end the last one. Some files give every
  sample the duration of one frame, whatever it holds. Such a duration does
  not describe the frames, so all of them stay whole when it would leave out a
  whole frame, and when the sample's time is more than a tick from where its
  frames start. They also stay when one of them is damaged. A sample with more
  than `max_decode_errors` damaged frames, such as thousands of bare frame
  headers, fails every encode with exit status 1. FFmpeg can still write a
  file from most of them.
- **Nothing left.** An edit list can start after the last packet's declared
  end but inside its samples, and an Opus file can be declared shorter than
  its pre-skip. To end the packet would leave no audio, so it stays whole, as
  in FFmpeg.
- **An edit that runs past the media.** The media ends where its sample
  durations do (8.6.1.2), so an edit presents nothing after that, wherever it
  starts. FFmpeg does the same when the edit starts in about the first second of
  the media. When it starts later, FFmpeg goes on to the end of the last packet
  or of the edit, up to a packet more.
- **Coarse timescales.** When the media timescale cannot state a whole packet
  (1,024 samples at 48 kHz in milliseconds), a last duration less than a tick
  short of one is taken as a whole packet, rounded. A shorter one counts from
  the samples decoded before it, not from its rounded time, so the output can
  end a fraction of a tick from the declared end. FFmpeg does the same.
- **A last duration of 0.** The packet stays whole, as in FFmpeg. Writers that
  do not know the last duration write 0, and to follow it would drop audio.

`coreav decode-audio` writes every sample of the last packet, unless an edit
list ends inside it.

### PCM in MP4

`-c:a pcm_s16le` writes the one selected audio stream as signed 16-bit
little-endian PCM beside the video encoded with libx264. The raw-audio owner
of `coreav ffmpeg` ([pcm-in-mp4.md](pcm-in-mp4.md)) resolves the decoder,
decodes the stream to a spool file and checks it against the source's
packets, all before the video encoder starts, so the samples are the ones
audio-only output holds. `AudioMode::Pcm` takes the spool file; no encoder
runs for the audio.

The track is `ipcm` with `pcmC` (ISO/IEC 23003-5), `chnl` with the defined
layout 2 for stereo (ISO/IEC 14496-12 12.2.4), and `btrt`, as the pinned
FFmpeg writes them. Its timescale is the sample rate, every frame (one value
of each channel) is a sample of one tick, and one edit at media time 0
presents them all. The entry holds the rate in 16 bits, so a rate above
65,535 Hz, which FFmpeg writes in an `srat` box, is refused.

A reader takes several PCM samples of a chunk at once: FFmpeg's takes 1,024,
or what is left of the chunk. The writer therefore closes a chunk only after
a multiple of 1,024 frames, and every packet FFmpeg lists but the last holds
1,024. FFmpeg's own chunks end where its decoded frames do. From a source
whose frames are not 1,024 samples, or whose start is trimmed, it lists
other packet boundaries for the same samples at the same times.

FFmpeg also writes the decoded samples after the end of an Opus source's
edit. The edit list states the presentation (ISO/IEC 14496-12 8.6.6), so
CoreAV's output ends with it.

Refused: a stream that does not start at time 0, a changed rate or channel
count, more than two channels, copied audio beside it, `-frames:v`, a trim
and Matroska output.

### MP3 correctness bars

Committed before the MP3 correctness matrix runs:

1. The reader accepts only complete Layer III frames at the requested
   rate and channels, with bounded packet sizes/counts and a delay/padding
   pair that accounts for exactly the submitted samples. Wrong codecs,
   truncation, changed headers, excess output and inconsistent timing are
   errors, and the reader has a fuzz target in per-change CI.
2. The MP3 file decodes without errors with the pinned oracle. Its decoded
   sample count is exactly the submitted count after gapless trimming.
   Source presentation trimming is applied once. The writer's Xing/Info
   frame is not counted as an audio frame.
3. For the same supported command, pinned `ffprobe` agrees on codec,
   sample format, rate, channels/layout, time base, start time, duration
   and packet count. ID3 text and Xing/Info counts, lengths and delay/
   padding are checked independently. Full probe differences are retained;
   encoded bytes are not required to be identical.
4. On generated tonal fixtures the output SNR against the source is at
   least the oracle's minus 0.5 dB. At a requested constant rate, output
   stream bit rate is within 5% of the oracle's. No speed or size claim is
   made. The matrix covers mono/stereo, MPEG-1 and lower sampling rates,
   default/explicit bit rates and VBR quality, and both AAC source builds.
5. A missing FFmpeg program or libmp3lame encoder, unsupported source or
   settings, strict-safe mode and failed readback leave no published
   output. Every command in the requested MP3 command set is reported as
   passed or blocked, with a reason; unsupported containers stay blocked.

The worker-protocol regression uses generated lossless sources at all nine
rates, mono and stereo, with default rate control, an explicit constant
rate and variable-rate quality. It records every actual encoder start
through the existing sandbox-safe FIFO logger and passes them to the
unchanged compatibility classifier. The frozen output comparator checks
complete decoded samples and exact frame timing against FFmpeg 9.0.2.
This is development evidence, not a new command-set measurement or a claim
that AAC source decoding is byte-identical to the oracle.

## Through `coreav ffmpeg`

The optional `native-h264-encoder` CLI feature and outer `--native-h264-encoder` flag prefer CoreAV's native H.264 encoder for eligible commands. The [native CLI design](cli-native-h264.md) defines its integer CRF and fixed-QP mapping, exact constant rational clocks, declared sample aspects, input limits, transactional retry, and unchanged default and release feature sets. The external encoder rules below remain the default and the fallback.

The optional `native-opus-encoder` feature and outer `--native-opus-encoder` flag do the same for Opus at a constant bit rate. The [native Opus encoder design](opus-encoder.md) defines its scope and its choices; libopus remains the default and takes everything else.

`coreav ffmpeg` ([`compat-cli.md`](compat-cli.md)) runs the common
`ffmpeg` command lines of this job through this pipeline: one input, the
video re-encoded with libx264, the audio copied, dropped, or one audio
stream encoded with libopus (in builds with the `libopus` feature, "Opus
audio") or with FFmpeg's `aac` ("AAC audio"), one MP4 output. The command line is read by the compatibility parser and its
stream selection, the same as for `-c copy`; a command that selects a
video stream for `libx264` is routed here before the refusal of encoder
values, and every option this section does not list is still refused,
naming it (exit status 4). The encoder is `--encoder auto`'s ("The encoder
program"); in strict-safe mode that is an `x264` program only, and a
command without one, or with a video only the FFmpeg decoder would decode,
is refused (exit status 4) and never handed to FFmpeg, as is every
`-c:a aac` command, whose encoder is the `ffmpeg` program.

When no codec option covers a selected video or audio stream, MP4 and M4A
use libx264 and AAC respectively, as the pinned FFmpeg's muxer defaults do.
Explicit codec options still win in their original order. For example,
`-i in.mp4 -an out.mp4` encodes the video, while `-c copy` copies every
selected stream. Defaults do not add an encoder, widen audio-source
support or enable audio-only encoding. An M4A output with selected video
is still refused, not silently reduced to audio. Segment output still
requires explicit codecs. MP4 crop, CRF, preset, pixel-format and passthrough
options also apply to default libx264 selection. Output `-s` is admitted
only when it repeats the selected source dimensions and is then a no-op,
preserving the source aspect ratio. Where the container and an H.264 or
H.265 stream state different sizes, the output keeps the size of the decoded
picture. The container's size counts as the source's, or for H.264 in Matroska
the stream's. The other size that `coreav ffprobe` reports counts only if the
first frame decodes to it, and so does the size before cropping, such as
1440x1088 for a stream shown at 1440x1080. Otherwise the command reaches fallback
before anything is encoded. HLS output still takes the size before cropping and
keeps the frames' own, and so does every encode for a larger size that only the
sample entry states. Implicit
`-vf scale`, `-filter:v scale`, resizing `-s` and `-b:v` still refuse and reach
fallback. The existing scaler does not produce frame-identical output to the
pinned FFmpeg. Explicit libx264 commands keep their previous behavior.
An ignored `-q:v` needs no explicit encoder name when the effective video
encoder is libx264.

The H.264 decoder cuts a picture to the container's size only where FFmpeg does
(h264.md, "The container may trim the picture"). In two cases `coreav ffmpeg`
and `coreav transcode` then cut each picture to that size themselves
(`VideoStream::cut`), and FFmpeg scales pictures instead:

- **`-s` asks an encode for the container's size.** This holds for every pixel
  format. An odd size is not cut from the frames of another decoder than the
  native one, because the encoder may not take it. Raw video and images are not
  cut for `-s`: the command goes to FFmpeg, which scales them.
- **The headers of the stream state several sizes**, those in the decoder's
  configuration and those at the start of each sync sample, and the native
  decoder decodes it. A 720x486 stream joined to a 720x480 one is an example.
  FFmpeg's rule keeps the first pictures whole, and without a scaler the encode
  could not go on where the size changes.

Each direction is cut on its own, by up to 15 pixels and less than half of the
picture. A larger difference stays. FFV1 encodes, raw video and image pipes
follow the same rule; image files are scaled to one size (frame-output.md). A thumbnail and `coreav ffprobe -show_frames` show single
pictures, so they keep the decoder's. A size that only another picture than a
sync sample states, or one past the first 4,096 bytes of it, is not seen.
Explicit copy selection still refuses encoder options,
and audio-only encoding still refuses video encoder options, except `-q:v`
beside libmp3lame, which changes nothing. See [FFmpeg's stream handling documentation](https://ffmpeg.org/ffmpeg.html#Stream-handling).

Audio bitrate `-b:a` also accepts the default AAC encoder for MP4 and M4A
only when selected audio is actually encoded as AAC. Commands with an explicit
audio encoder option retain their earlier admission, including overridden or
unmatched choices. This does not add bitrate metadata overrides for copied
audio; those declarations can differ from the pinned FFmpeg. Other encoder
options retain their existing gates.

### The rates as FFmpeg gives them to libx264

Two things differ between an FFmpeg encode to a file and the encoder commands of
"The encoder program":

- **The frame rate.** x264 takes 25 frames a second when it reads times from a
  file (`--tcfile-in`), whatever the times are. It weighs a frame's quality by
  how long the frame lasts, and finds the level from the rate. So the level, the
  timing fields of the SPS and some pictures differed, most of all in clips of
  one frame. With `-b:v 80k`, a 4-second source at 7.3 frames a second got a
  third of FFmpeg's bytes.
- **The parameter sets.** With `-b:v`, x264 chooses each frame's quality from the
  bits spent so far, so a small difference at the start changes every picture.
  FFmpeg's MP4, Matroska, FLV and HLS outputs count no parameter sets as spent.
  In a raw stream they are part of the first picture and are counted.

`Constraints::ffmpeg_rates`, which every libx264 encode of `coreav ffmpeg`
sets, changes the commands:

- x264 writes Matroska (`--muxer mkv`), where the parameter sets stand in the
  track's `CodecPrivate`. `x264mkv::Reader` turns the output into the Annex B
  stream that the rest of the pipeline reads. It keeps one element at a time,
  of at most twice a raw frame and 1 MiB. x264's FLV output is no choice: it
  is broken, without an error, when a picture passes 16 MiB.
- x264 gets the source's rate (`--fps`) in place of the times when every frame
  is less than half a frame from its place at that rate, as times rounded to
  milliseconds are.
- With `--fps`, x264 sets `fixed_frame_rate_flag` in the SPS, also where the
  written times are not even, which H.264 E.2.1 does not allow. FFmpeg's
  libx264 never sets it. The reader clears the bit and keeps every other one;
  an SPS that cannot be read is an encoder error.
- FFmpeg gets the same rate (`-r` before the input), as for HLS.
- Without `-b:v`, some sources keep their times, because the rate would get
  the encode further from FFmpeg's. HLS follows the same rules with x264; FFmpeg
  as the encoder always gets the rate there:
  - a clip of which one frame is a tick or more from its place, if it has fewer
    than eight frames or more than 60 frames a second. FFmpeg can find another
    rate for it than `coreav ffprobe`, up to 90,000 a second for one late
    frame. With 75 frames a second as the rate, half of the pictures of such a
    clip were no longer FFmpeg's;
  - with the x264 program, a source whose first frame lies before the start.
    FFmpeg leaves that frame out and CoreAV encodes it, and with the rate the
    size of uneven frames then got further from FFmpeg's;
  - with the x264 program, a source above 210 frames a second whose average
    rate is 70 or less, as with a long last frame. FFmpeg states the average
    for it. Up to 210, or with a higher average, it states the rate that its
    `ffprobe` prints as `r_frame_rate` (black box).
- With `-b:v`, FFmpeg gets `-flags:v +global_header`, and `-bsf:v
  dump_extra=freq=keyframe` puts the parameter sets back into its raw stream.

The pictures and the fields of the SPS and PPS are then FFmpeg's for evenly
spaced frames with either encoder program. The stream of the x264 program is 14
or 15 bytes longer, by its settings text. With FFmpeg as the encoder the
pictures also are for frames left out of an even grid. An evenly spaced source
differs in two cases: where `coreav ffprobe` states another rate than FFmpeg
finds, as for some MP4 files that count 7.3 frames a second in milliseconds, and
above 210 frames a second where FFmpeg states the average rate.

**Known limit:** the rate can still get the size of an uneven encode further
from FFmpeg's. With FFmpeg as the encoder this was so for 54 of 1,477 encodes
of eight frames or more whose first frame lies before the start, by 116 bytes
in the median and at most 1.5% of the file. FFmpeg leaves that frame out. The
header is FFmpeg's more often. With the x264 program it was one of 1,494
encodes of mostly uneven frames: 16 frames at 30 a second with one late frame, for which FFmpeg states
120. It has 10,133 bytes where FFmpeg writes 10,025, and 10,029 without the
rate.

**Known limit:** at 60 frames a second or less, a clip of eight frames or more
with one or two frames off their places can lose every picture that equals
FFmpeg's, or state another level, a lower one too. `coreav ffprobe` states
another `r_frame_rate` for such a clip than FFmpeg finds. It was seen at 7.5,
12.5, 20, 33.3 and 56.25 frames a second, in random clips of 5 to 60.5 frames a
second:

| | FFmpeg as the encoder | x264 program |
|---|---:|---:|
| Encodes | 1,686 | 1,669 |
| Every picture is FFmpeg's, without the rate | 1,107 | 507 |
| Every picture is FFmpeg's, with it | 1,158 | 1,147 |
| Lost all of FFmpeg's pictures by the rate | 6 | 0 |
| Fewer pictures of FFmpeg's | 6 | 3 |
| Level further from FFmpeg's | 4 | 5 |

**Known limit:** with FFmpeg as the encoder, frames whose times jitter or have
random gaps mostly get other pictures than FFmpeg's. Of 70 such encodes from
MP4 with `-fps_mode passthrough`, 12 are equal. The sizes differ by 9.5% to
24% on average; before this section's changes it was 15% to 44%.

**Known limit:** with the x264 program, unevenly spaced frames still differ in
most files whose rate is not 25. The program has no option that states a rate
beside a file of times, and it takes only whole kilobits, so scaling the times
is no way around it. Such frames come from `-fps_mode passthrough`, or from a
source with gaps and no `-r`; an even one can also get a gap after
its first frame from `-ss`. Another case is a clip of two frames 0.011 ms
apart, whose rate is 90,000: 791 bytes where FFmpeg writes 2,287.

**Known limit:** the SPS of uneven frames can state another level than
FFmpeg's, and from a Matroska source or with `-fps_mode passthrough` another
`num_units_in_tick` and `time_scale`, and with the level
other motion vector limits and another `constraint_set3_flag`. Without `-b:v`,
84 of 165 such encodes with the x264 program have FFmpeg's parameter sets, and
162 with FFmpeg as the encoder.

The x264 program and the libx264 inside FFmpeg can also code a short stream
differently from each other on some machines, although both are one version and
get the same settings. This was seen with MB-tree, which the presets
`ultrafast` and `superfast` leave out, so the test of the x264 program uses
these two.

`coreav transcode --bitrate` and the native H.264 encoder are unchanged.

### Sources at FFmpeg's rate

Matroska files usually store times in milliseconds, so the frames of a 24, 30 or
30000/1001 frames a second film are not evenly spaced. FFmpeg finds the
stream's rate and gives every frame of the output a number at that rate.
`coreav ffmpeg` does the same for a libx264 encode of one Matroska or WebM
file to MP4 or Matroska, with the rate of frame output ("Constant output
rate" in [`frame-output.md`](frame-output.md)). With `-r` every MP4 or MOV
source is numbered too, an evenly spaced one included. The rate is then known,
so the source's own does not have to be clear ("Uneven times" above).
Fragmented files with uneven frames, or whose video starts later than 0, are
left to FFmpeg, because their start is not always known. So is a file whose video
starts later than its sound, if the sound has no edit list and FFmpeg stops before
it reads any: it then starts the file at the video. It stops once it has three or
more packets of the video whose number less one, times the average duration of the
track, comes to five seconds. That told apart all 1,500 files tried, 184 of which
start at the video. Without `-r` such a file still starts at its sound:

- The rate is `-r`, or the one the source's times, frame duration and H.264
  headers give.
- FFmpeg takes `-r` for the nearest rate whose terms are both at most
  1,001,000: 899130/30001 for 29.970001, 90000/1 for 90000.001. That held for
  all 700 decimals and ratios tried, from 0.001 to 1,100,000. The output's clock
  shows which rate it is, rounded seconds do not.
- A frame takes the free number nearest its time, counted from the start of
  the file or from `-ss`. Numbers no frame comes near stay free, so a gap in
  the source stays a gap. A frame that ends more than 0.6 frames before the
  next free number is left out. Only with `-r`, with
  `-fps_mode cfr` and for HLS output is a frame written again to fill numbers.
- With `-fps_mode cfr` the first frame also fills the numbers before it, which
  `-r` alone leaves free. `vfr` is the default of MP4, Matroska and FLV. With
  either, every MP4 or MOV source is numbered at its listed rate, so an evenly
  spaced one needs a clear rate too ("Uneven times" above). HLS output with `vfr` is left
  to FFmpeg, whose playlist then states other lengths, and so is `-r` with
  `vfr`, which FFmpeg refuses. `-fps_mode auto` gives FFmpeg's clock in the same
  way, where a command without the option keeps the clock of evenly spaced MP4
  frames. More than 1,000,000 repeated frames go to FFmpeg, before anything is
  written. Only HLS from Matroska without the option leaves such a gap open.
- With a mode, a file whose rate or start is not known well enough goes to
  FFmpeg, because `cfr` turns either into another number of frames. In MP4
  these are unevenly spaced frames that an edit list hides in part: FFmpeg gives
  one slow-motion file 30 or 46.2 frames a second, depending on where
  `-ss -c copy` cut it. An MP4 edit that ends in the same tick in which a
  frame starts is another: FFmpeg rounds the end and can leave that frame out.
  A third, without `-r`, is a pause of more than 5 seconds anywhere in the
  file: FFmpeg can then take another rate for all of it, also where the pause
  comes after the first 100 frames. Files that are evenly spaced apart from the
  pauses go to FFmpeg too, because a few of them differed in tests. The longest
  pause in the recordings compared is 4.1 seconds.
  In Matroska they are videos other than H.264 of up to
  three frames, and H.265 with frames stored behind a keyframe and shown before
  it, which FFmpeg leaves out.
- `cfr` with a limit that ends before the first frame goes to FFmpeg too. It
  repeats the first frame up to the limit, but it can write no sound beside it.
  So does a mode with sound and a `-ss` before `-i` that lies before the first
  frame: FFmpeg then reads the sound from near that frame on. Without a mode
  such a command is encoded, and keeps the sound from the sought time on.
- The last of several modes counts. `passthrough` after another mode goes to
  FFmpeg, and so does `-vsync` beside `auto`, `cfr` or `vfr`: FFmpeg 9 does not
  know that option and fails.
- An H.265 track cut into Matroska can begin with pictures that reference others
  from before the cut (RASL pictures, ITU-T H.265 7.4.2.2). They cannot be
  decoded, so they get no number, as in FFmpeg's output. Pictures that can be
  decoded from that keyframe alone (RADL pictures) keep theirs.
  Their times can lie before 0, mostly in cuts without sound. The output then
  starts at the keyframe. A file with any other frame before 0 goes to FFmpeg,
  which works out another time for that frame.
- A frame lasts as many numbers as its duration comes to, less what it was
  too early for its number.
- The output's clock is the rate itself. In MP4 the rate's numerator is
  doubled until it reaches 10,000. The Matroska output counts in milliseconds,
  the format's default, and each time is rounded to one once, so times do not
  drift from the sound.
- With B-frames, a gap comes later in the decode times by as many frames as
  the encoder reorders.

An MP4 or MOV source gets the same numbers where its frames are not evenly
spaced or its video starts late, for MP4, Matroska, HLS and FLV output:

- The rate is the average one where the file lists more than 210 frames a
  second and the average is below 70. Phones write such files: their clock
  counts 90,000 ticks a second and no two frames are equally far apart. In 108
  made files with listed rates from 180 to 90,000 and averages from 30 to 90,
  FFmpeg changed at just these two limits.
- A frame that ends within 0.6 frames after the last one takes the next number,
  even where a later one is nearer.
- A frame that lasts a whole number of output frames and a half gets the whole
  number that FFmpeg's floating-point product comes closer to. At 30 frames a
  second, 4.5 frames become 4 with a clock of 90,000 and 5 with one of 600.
- The parameter sets state the rate. Told each frame's time, x264 and FFmpeg's
  libx264 state a clock of their own, so CoreAV puts the rate into the clock
  fields of the `avcC` record.
- With reordered frames, an MP4 presentation ends with the frame that lasts
  longest, which need not be the last one.
- HLS output is refused where filling the gaps would need more frames than one
  output may repeat or more than the 90,000 a second that MPEG-TS can tell
  apart, and so is `-frames:v` beside encoded sound, which FFmpeg
  can end up to 0.1 seconds earlier than the video.
- An encode that takes streams of several inputs refuses such a video.

`TranscodeOptions::numbered` carries the numbers, and `FrameClock` gives the
rate and the frames' durations to the writers.

The length of a Matroska output is the end of its last packet. Where a copied
AAC, Opus, Vorbis or FLAC packet states no duration, its first bytes and the
track's configuration tell it. The opt-in native H.264 encoder gets the same
numbers, and leaves `-r` to the external one.

With `-frames:v`, encoded AAC ends with a whole encoder frame. Such frames
count the samples the encoder gets, so behind a pause in the sound they start
at other times than whole frames from the start would, and a frame begun
before the pause goes on after it. This holds for MP4 sources too. Copied audio
with a seek or limit is refused, as for MP4 sources.

A copied sound track can state a delay (`CodecDelay`) that is longer than its
first packet, as a copy with `-ss` to MP4 and then to Matroska does. The MP4
output presents the sound from its first packet, or from time 0 where that
packet starts earlier, as FFmpeg's does, and not from the end of the delay.

A sound track without packets tells nothing of where the file starts. The last
file of `-f segment` can have one.

Some sources keep the rules for MP4 sources: `-fps_mode passthrough`, a file
whose rate is not known, two frames with one time, and an H.264 stream whose
headers state another rate than the one found. So does a file with video
frames before time 0, as `-avoid_negative_ts disabled` writes: FFmpeg loses
their times and works out others. A video of unknown rate that does not start at
time 0 is refused.

FFmpeg declares a Matroska sound track that gets no packet, because the sound
is shorter than one encoder frame or its source track is empty. The writer has
no such track, so these commands are refused too.

A failed libx264 encode of one Matroska file goes to the fallback, because
frames that were refused before are now decoded. An output to Matroska of more
packets than the writer's index holds (1,048,573, video and sound together) goes
there before the video is encoded.

Differences from the pinned FFmpeg that remain:

- FFmpeg drops the only frame of some one-frame files whose times are far from
  the file's start. CoreAV keeps it.
- Where a file has only one or two frames and its sound starts after them,
  FFmpeg can take the start of the sound for the start of the file and write
  no video. CoreAV writes the frames.
- A Matroska output of one or two frames can be read back with another rate, and
  so with another duration of its first frame. The sources found state 5 frames
  a second.
- FFmpeg writes the length of each stream of a Matroska output as a `DURATION`
  tag. CoreAV doesn't. The packets, their times and the length of the file are
  the same.
- Copied AAC keeps its last frame whole in MP4. FFmpeg cuts the frame to the
  time that Matroska states, so its file can be up to one frame shorter.
- Where a file ends in the middle of a copied sound packet, FFmpeg's Matroska
  output can count the whole packet into its length. Where a file ends as the
  sound pauses, FFmpeg's MP4 output can count the pause.
- After `-ss` before `-i`, FFmpeg can lose the first second or so of the sound,
  in files cut by stream copy and in whole files. CoreAV keeps it.
- With B-frames and a gap among the first four frames, an MP4 edit can be
  1 ms longer or shorter.

### Raw RGB input

`-f rawvideo -pix_fmt rgb24 -s WxH [-r RATE] -i INPUT -c:v libx264
-pix_fmt yuv420p OUT.mp4` encodes packed 8-bit R'G'B' frames from standard
input or a file (`encode_raw` in `coreav-transcode`). No container holds
them, so there is no probe and no decoder: each frame is read, converted and
sent to the encoder, whose queue holds up to two more. One thread per CPU, and
at most 16, convert the frames, which reach the encoder in their order
(`pipeline/in_order.rs`). The files and frames being read, converted or
waiting take at most 512 MiB together, or one frame's needs if those are more.
A thread keeps nothing between frames, and no more threads are started than
frames fit. With one CPU no thread is started, nor for standard input: a
program can still be writing it, and frames taken ahead would hold back
finished ones. The encoder program, its options, its sandbox and the spool
are those of every other H.264 encode; the MP4 file is written by `coreav_isobmff_write::mux`.

**Conversion.** `Picture::to_yuv420p` computes limited-range BT.601, which
FFmpeg takes for R'G'B' input too, in whole numbers. Luma is
`16 + 219 Y' / 255`. Chroma is the mean of two pixels across and an
eight-row cubic down, the Keys kernel with a = -0.6 stretched over two rows:
`-9, -27, 77, 279, 279, 77, -27, -9`, each over 640. Rows past an edge
repeat the edge. Every sample is the exact value rounded to the nearest
integer, halves up, so the encoder gets the same frames on every machine.
Against the pinned FFmpeg, converted samples of pictures at least 12 rows
high differ by at most 1, on eight sources at 320x240, one at 1920x1080 and
noise at other sizes. In lower pictures FFmpeg's vertical filter differs:
chroma is off by up to 4 at 10 rows, 7 at 8, 22 at 6, 27 at 4 and 112 at 2.
The width makes no difference.
The conversion of a 1080p frame took 4 to 6 ms of one CPU on GitHub
Actions runners.

x264 turns such a difference into other decisions, so the decoded pictures
are not FFmpeg's exactly. With the eight sources at CRF 18 and 23, single
decoded samples differ by up to 78, and those of FFmpeg's Linux and macOS
builds by up to 80 from each other. In a sweep of other options it is up to
87 at CRF 51 and up to 167 for noise with `-b:v 300k`. x264 can also choose
other picture types. Given CoreAV's converted frames, the pinned FFmpeg
gives the same packets and pictures.

**Clocks.** The media clock is the rate's numerator, doubled until it is at
least 10,000, and the movie clock is the numerator, but at least 1,000, as
in FFmpeg's files. The track lasts as long as the frames, rounded up to the
movie clock. The edit can be one tick shorter, as in FFmpeg's files, so that
the last frame ends early: five frames at 30 a second can last 0.166016
seconds. FFmpeg rounds up both ends of the edit, but moved later. When two
or more pictures are decoded before the second one shown, they move by that
picture's delay from decoding to display in a file whose decode times start
at 0. Otherwise they don't move. This gave FFmpeg's length for 334
different picture orders at 7, 11, 13 and 14 frames a second and for all 157
encodes of a sweep of rates, sizes and options. The file states no pixel
shape and no colour, as FFmpeg's does not.

**The input's end.** Bytes after the last whole frame are left out with a
warning. An input of less than one frame goes to the fallback, with the
bytes already read, because FFmpeg writes a file without video then.

**Refusals.** What CoreAV does not take is refused before the first byte is
read, so the fallback gets the whole pipe and does not wait for its end. The
parser has a list of the options that this path carries out (`RAW_VIDEO` and
`RAW_VIDEO_OUTPUT` in `ffmpeg/args.rs`) and refuses every other one. Also
refused are other pixel formats, an odd size, an output other than an MP4
file, no `-pix_fmt yuv420p` (FFmpeg would encode 4:4:4), several inputs, and
a CRF below 1 with a profile: x264 encodes that without loss, which none of
the profiles allows.

**After the first frame.** A failure ends the command with exit status 1,
because the fallback would find the pipe already read. Reads wait for the
pipe for 100 ms at a time and look in between whether the encoder has
exited, so its failure is reported also while the writer is idle. Time spent waiting for the
writer doesn't count toward the time limit ("Limits"), because a program can
write to a pipe for as long as it runs.

**Signals.** `interrupt::arm` is called just before the first read. The
first SIGINT or SIGTERM then ends the input like the end of the pipe: whole
frames are encoded, a part of one is left out, and the exit status is 255,
as FFmpeg's. FFmpeg does this only when the writer writes or closes the
pipe, CoreAV at once. A signal more than half a second later has its default
effect: it ends the process, and the temporary files `.NAME.coreav-PID.part`
and `.NAME.coreav-PID.spool` can stay beside the output. One within that time
counts as the same request, because `timeout` of GNU coreutils sends two.
Without a whole frame no file is written, where FFmpeg writes one without
video. Once the command has returned, signals have their default effect, and
the next one in the same process starts anew. The handler comes from the
`signal-hook` crate, because this crate forbids `unsafe`. Other signals keep
their effect.

Outside Unix the launcher starts no encoder program, so raw input goes to the
fallback there before the first byte is read.

### Numbered PNG files

`[-framerate RATE] [-start_number N] -i NAME-%d.png -c:v libx264
-pix_fmt yuv420p OUT.mp4` encodes PNG files with 8-bit R'G'B' samples
(`write_files` in `ffmpeg/raw_video.rs`). Their samples go the way of raw
R'G'B' frames, so conversion, clocks, options, refusals and signals are those
of the section above. `png_read.rs` in `coreav-thumbnail` reads the files
after ISO/IEC 15948. The threads that convert the frames also read the files,
each a whole file at a time. Files after the first may take no more memory than
a picture of its size. Like the pinned FFmpeg the reader doesn't compare the
checksums of chunks.

**Which files.** The name holds one `%d` or `%0Nd`; a longer number takes as
many digits as it needs. The first file has the lowest number that exists from
0 to 4, or from N to N + 4 with `-start_number N`. The first number without a
file ends the video. It is settled before the first file is read, so files
that appear later are left out. `-r` before `-i` wins over `-framerate`, and without
either it is 25 frames a second. All of this is as in the pinned FFmpeg.
A file that itself has the pattern as its name is read as a video if it isn't
a PNG file, so a video named like that stays native. FFmpeg takes such a name
only as a pattern.

**What a file can hold.** Native are 8-bit RGB and RGBA without interlacing,
of one even size and at least 12 rows, with square pixels or none stated.
Alpha is left out, not blended, as in FFmpeg. The first file's `pHYs` chunk
decides whether the MP4 file states square pixels. Text and time chunks are
passed over.

**Refusals.** Everything else goes to the fallback:

- grey, palette, 16-bit and interlaced files, and files of different sizes;
- pictures of less than 12 rows, whose chroma FFmpeg filters with other
  weights than CoreAV ("Conversion" above);
- a `-framerate` value that isn't understood, also when `-r` replaces it,
  because FFmpeg then stops with an error;
- colour, HDR and profile chunks (`cICP`, `gAMA`, `cHRM`, `sRGB`, `iCCP`,
  `mDCV`, `cLLI`), which FFmpeg passes on to the output;
- an orientation, as an `eXIf` chunk or as `Raw profile type` text, by which
  FFmpeg turns the picture;
- pixels stated not to be square: FFmpeg takes the shape for its inverse;
- damaged files, unknown chunks and data after the end of a file.

A file that is refused after others have been encoded still leaves the command
to the fallback, because files can be read again. The output is placed only
after the last frame, so nothing of the first try stays.

### Seeks and output limits

`-ss S`, before or after `-i`, starts an MP4 encode where the pinned FFmpeg
starts it:

- S is taken to whole microseconds, as FFmpeg reads a time. The video starts
  with the first frame that starts at S or later, S rounded to the nearest
  tick of the video's time base.
- That frame's distance from S is rounded to the nearest whole number of
  frame intervals, halves up, and an empty edit of that length precedes it:
  at 10 frames a second, `-ss 0.26` presents the frame at 0.3 s at time 0
  and `-ss 0.24` presents it at 0.1 s. Before `-i` the distance is taken
  from S rounded to a tick, after it from S itself, so the two can differ
  when S is within a tick of halfway between frames. Video whose frames are
  not evenly spaced has no such interval. Its frames, and those of a Matroska
  source, are numbered instead ("Sources at FFmpeg's rate", below).
- The audio starts at the sample nearest S, at time 0.

`Replacement::own_timeline` writes the edit list from these times instead of
the source's, and writes it when the source has none, as FFmpeg does with
any seek or limit.

After a seek, `VideoStream::decode_start` picks the packet that decoding the
video starts at: the last one that no kept frame precedes and that needs
nothing decoded before it. A sync sample alone does not show that. An open
GOP starts with an I picture that is marked as one, and pictures decoded
after it and shown before it reference the GOP before. H.264 and HEVC
decoding therefore starts at an IDR picture whose earlier parameter sets are
all in the configuration record or repeated in its packet, AV1 at a sequence
header with a shown key frame, VP9 at a key frame, and ProRes and Motion JPEG
at any packet; without such a packet it starts at the first one. Without a
seek it always starts at the first packet. A seek with more than 3,000
packets to decode before its first kept frame is refused, because FFmpeg
starts at any keyframe and is far faster there.

Before an I picture that starts an open GOP come its leading pictures, which
reference the GOP before. When S is among them, FFmpeg can start at that I
picture and drop them, so its video starts late: with an I picture at 0.6 s
and a leading picture at 0.5 s, `-ss 0.5` gives a first frame at 0.1 s.
CoreAV decodes from the GOP before and presents the source's frame at 0.5 s
at time 0. An output `-ss` drops nothing in either program.

FFmpeg leaves out the frames before the recovery point of a stream coded with
intra refresh and no later IDR picture. CoreAV decodes them from the pictures
before and keeps them.

Of AAC audio, only the packets the output's samples depend on are decoded;
audio of the other codecs is decoded from its start. AAC, FLAC and Opus stop
at the last sample the output needs, and MP3 is decoded to its end. The
samples are the ones a decode of the whole stream has
([`audio-decode.md`](audio-decode.md), "Part of a stream").

With an output limit, no video packet after the last one that the kept frames
need is sent to the decoder, so damage there never fails the encode and the
result does not depend on how far the decoder has come. That packet is the last
in decode order that holds a kept frame.

In an MP4 track without composition offsets the times are only the decode
times, and with B-pictures a packet after the limit may hold a frame shown
before it. The picture order counts in the slice headers tell. As many packets
are kept as frames. When the frames in them are shown one after another without
a gap, no later packet holds one of the first frames and none is sent. When
there is a gap, as many packets more are sent as the stream can reorder, and
damage in one of them fails the encode on every run, because it may be a
reference of the missing frame or the frame itself. A stream can reorder the
`max_num_reorder_frames` of the only sequence parameter set in `avcC`. When it
states none, H.264 E.2.1 infers the number of frames its level can hold
(`MaxDpbFrames`), 5 for 1280x720 at level 3.1. It is 16, the most H.264
allows, when the level or the set is not usable, and for small pictures, such
as 64x48 at level 1.2.

The start of every packet up to the limit is read, because a P-picture decoded
before a long run of B-pictures is shown after them all, and up to 16 after it.

Frames are 2 counts apart (H.264 8.2.1), or 1 in some streams, and nothing fits
between frames 1 apart. Between frames 2 apart, the headers of the packets
after the limit, up to the next keyframe, show whether one does. A header that
cannot be read, or whose frame number does not follow (7.4.3), may be the
damage itself, and then the spacing decides. Where frames are 1 apart, each
distance of 2 is the place of a picture, so the unreadable one may belong
there: a distance of 2 is a gap. So it is when the readable headers do not have
more than twice as many distances of 2 as there are unreadable ones, which is
too few to tell. Otherwise frames are 2 apart, no frame is missing, and the
encode ends at the limit whatever the damage.

An encode that keeps video is a refusal (exit status 4) that reaches fallback
when a damaged or cut source stops it, while it is read, decoded or encoded:
FFmpeg conceals a frame it cannot decode, reads a cut file as far as it goes,
and writes the output. With a seek or an output limit, any other decoding or
encoding failure is one too. An I/O error always fails, and so does a time limit
reached. Without a seek or a limit, so does an encoder that fails. With `-g`,
`-re` or FLV output every failure but a time limit reached is a refusal instead
([flv-output.md](flv-output.md), "What is refused"). Encodes to AVI or
with FFV1 and lists of files fail on a damaged source, and so do stream copies
and audio-only encodes, except of some cut files (below) and of files with
chapters. For these, any failure of an encode to MP4, M4A or MP3 except a time
limit reached is a refusal, and so is one of an MP4 copy that selects the
chapter track, has several inputs or moves a late file to 0. An output that is
also an input is the usual usage error (exit status 2): FFmpeg would write over a
source that it does not recognize through another name or a link.

The streams the command would write decide which of these it is, as `-map` and
the last codec option for each stream choose them. A cut file whose streams
cannot be listed is taken to have one video and one audio stream. Their order
is unknown, so the command is refused only if it would be with either one
first: `-an -c:0 copy` fails, because stream 0 may be the audio. A cut file with
only one of the two is taken to have both, so a copy or an audio-only encode of
it can be refused too: `-c:v copy` of a file without audio, or
`-c:a libmp3lame` of one without video. None of these commands can finish
natively, and nothing is written before the refusal.

An output `-frames:v N` (or `-vframes N`) or a `-t D` ends an MP4 encode
early, where the pinned FFmpeg ends it:

- `-frames:v N` keeps the first N presented video frames. FFmpeg closes
  the output where the video ends, even when N is at or past the source's
  frame count: encoded AAC keeps its own end when that comes by the end of
  the last kept video frame, and otherwise ends with the last whole
  1024-sample encoder frame that ends by it.
- `-t D` takes D to whole microseconds, as FFmpeg reads a time, and keeps
  the video frames that start before D rounded to the nearest tick of the
  video's time base, and the first D seconds of audio, rounded to the
  nearest sample. After a seek, both count from S, with the frames at their
  rounded times; when the first of them is not at time 0, D is not rounded
  for the video.
- `-t D` before `-i` limits what is read, so the video counts from the start
  of its first kept frame instead: it keeps the frames that start before D
  after that, D rounded to the nearest tick. At 10 frames a second,
  `-ss 0.24 -t 0.3` keeps three frames before `-i` and two after it. The
  audio counts from its first sample too, but only without a seek: with Opus
  that starts after a pre-skip of 80 ms, `-t 1` before `-i` ends the audio at
  1.08 s. With one, `-ss 0` included, it counts from S, as after `-i`.

The video track's edit ends with its last kept frame or, without a seek,
where the source's edit list ends the video, when that is sooner: a source
whose edit ends inside its last frame keeps that end, as an encode of the
whole source does. FFmpeg presents the whole frame. The source must be
MP4 whose first presented video frame starts where its presentation
starts, and whose audio, when selected, is encoded as AAC or MP3 from a
presentation that starts at zero with no empty edits, or from Opus without an
edit list, which starts after its pre-skip. Where the source's packets overlap
or leave a gap inside the encoder's last frame, the audio ends off the limit
by that much, as FFmpeg's does. More than one limit,
`-ss` in both places, an input `-t` with an output `-ss`, `-frames:v` with
MP3, `-to`, copied audio or another audio encoder, `-fps_mode passthrough`,
and a seek or limit that leaves no video frame still refuse (exit status 4)
and reach fallback. When it leaves no audio, by a seek past the audio's end or
by one video frame shorter than an AAC frame, the output has no audio track,
as from FFmpeg.

On audio encode routes, output `-ar` and `-ac` may explicitly repeat the
selected source audio's sample rate and channel count. Validation uses the
effective codec after mapping and ordered codec overrides. With libopus they
may also change them ("Opus encoder options"). Copy-only audio, absent
audio, and rate conversion and channel mixing for the other encoders remain
unsupported here.
The separate PCM output admission and multiple-input copy paths are unchanged.

An Opus source can use default AAC encoding. Its current verification uses
the separately registered [composed Opus-to-AAC check](composed-opus-aac-v2.md):
existing decoder conformance, exact AAC output from the PCM actually written
to the encoder, and an independent exact presentation check. There is no
encoder tolerance or alignment correction. Legacy B9 results are not
reinterpreted. FLAC, MP3 and, with the `aac` feature, AAC sources retain their
existing eligibility and exact end-to-end checks. Explicit audio choices,
copying and strict-safe mode keep their existing behavior.

Explicit encoder names are checked before the input is read. Default
encoders are checked after CoreAV probes and selects the streams, before
decoding. Strict-safe mode refuses default AAC just as it refuses
explicit AAC, and default libx264 can use only the x264 program.

| Option | Taken as |
|---|---|
| `-c:v`, `-vcodec` (and `-c`/`-codec` with a specifier naming the video) `libx264` | the encoder; the selected video stream must be the one this pipeline encodes (FFmpeg's default choice, "Scope"), and only one |
| `-c:a`, `-acodec` `copy`, or `-c copy` for the other streams | the selected audio streams copied (`AudioMode::Streams`) |
| `-c:v:N copy`, or `-c copy`, for a selected MP4/MOV cover picture | the cover picture kept in the output's item list, unchanged; a cover picture the selection leaves out (the default selection does) is left out (`TranscodeOptions::left_out_covers`, [`compat-cli.md`](compat-cli.md), "Cover pictures"), and one the command would encode with libx264 is refused (`ffmpeg` fails on it) |
| `-c:a`, `-acodec` `libopus` | `--audio opus` for the one selected audio stream ("Opus audio"), beside a video encoded with libx264; refused when other audio is selected beside it, for audio this build does not decode (FLAC, MP3, Opus, or AAC-LC with `aac`), for a channel layout Opus does not define, and without `-c:v libx264`. In a build without the `libopus` feature every `-c:a libopus` line is not native: FFmpeg runs it, or strict-safe mode refuses it and nothing runs |
| `-c:a`, `-acodec` `aac` | `--audio aac` for the one selected audio stream ("AAC audio"), beside a video encoded with libx264, by FFmpeg's built-in `aac` encoder: the `ffmpeg` program `--audio aac` finds without `--ffmpeg` (`COREAV_FFMPEG`, else `PATH`), run as a process of its own. Every build has it. Refused when other audio is selected beside it, for audio this build does not decode (FLAC, MP3, Opus, or AAC-LC with `aac`), for more than two channels (`ffmpeg` writes a surround AAC stream), for a sample rate outside 8 to 64 kHz (nothing is resampled; `ffmpeg` encodes 88.2 and 96 kHz as they are), without `-c:v libx264`, when no `ffmpeg` program is found or it has no `aac` encoder (`--audio aac`'s refusals), and always in strict-safe mode. Output `-ar` and `-ac` may repeat the selected source values as described above. Its other options (`-profile:a`, `-aac_coder`, `-q:a`, `-af`) and other AAC encoders (`libfdk_aac`) are refused as unlisted |
| `-c:a`, `-acodec` `libmp3lame` | the one selected audio stream encoded to MP3 ("MP3 audio", "MP3 in MP4"), in MP4 output, by the same `ffmpeg` program as `aac`; at 16, 22.05, 24, 32, 44.1 or 48 kHz, mono or stereo. `-q:a`/`-qscale:a`/`-q` Q selects VBR quality from 0 to 9, the last one given |
| `-c:a`, `-acodec` `pcm_s16le` | the one selected audio stream written as 16-bit PCM ("PCM in MP4"), in MP4 output; `-b:a` changes nothing, as in FFmpeg |
| `-b:a RATE` | `--audio-bitrate`: FFmpeg's number syntax, in bits a second, 6k to 256k for each channel (510k for mono) with `-c:a libopus`, 16k to 512k with explicit or default AAC, 8k to 320k with `-c:a libmp3lame`; without it, the encoder's default; audio encoding only |
| `-an` | no audio |
| `-crf Q` | `--crf`, 0 to 51, fractions as given |
| `-q:v Q` | ignored on the effective libx264 video encode route, including MP4's default codec, as in the pinned FFmpeg; only finite decimal numbers, optionally with an exponent, are admitted, not expressions or nonfinite values. Other encoders, copy and audio-only outputs still refuse it, except audio-only libmp3lame |
| `-q Q` | `-q:v Q` and `-q:a Q` together, so only with libmp3lame: with aac it changes FFmpeg's output, and with libopus FFmpeg fails |
| `-b:v RATE` | `--bitrate`: FFmpeg's number syntax (`k`, `M`, a fraction), in bits a second, divided by 1,000 with the remainder dropped as libx264 receives it (`1M` 1,000, `1234567` 1,234 kbit/s, checked on the pinned FFmpeg as a black box); a rate below 1,000 is refused |
| `-preset P` | `--preset` |
| `-g N` | the longest GOP, in frames: x264's `--keyint N`, or `-g N` of the FFmpeg encoder, with the minimum GOP length x264 would choose beside it. A whole number from 0 to 2147483647, written in digits, the last one given; 0 is 1, as in FFmpeg. Other spellings that FFmpeg takes (`+10`, `10.5`, `1e2`, `10k`) and negative numbers, which mean the default, are refused, and so are `-keyint_min`, a concat list, and `-fps_mode passthrough`, where FFmpeg takes each decode time from an earlier frame and CoreAV's MP4 writer moves all of them by one delay |
| `-profile:v P` | the H.264 profile, `baseline`, `main` or `high`, passed to the encoder program (`Constraints::profile`); others are refused, and so is 10-bit, 4:2:2 or 4:4:4 video with one |
| `-level L`, `-level:v L` | the H.264 level, as `4`, `4.1` or `41`, passed to the encoder program (`Constraints::level`); 1b and unknown levels are refused |
| `-threads N` after the input | `--threads`; `0` is the encoder's own choice |
| `-vf`, `-filter:v` `scale=W:H` | `--scale W:H`, the forms it takes; filter chains are refused |
| `-vf`, `-filter:v` `crop=W:H:X:Y` | one literal even-aligned rectangle on planar 8-bit 4:2:0 frames, preserving source SAR; no scale beside it ([plan](transcode-literal-crop.md)) |
| `-s WxH` after the input | `--scale W:H` |
| `-pix_fmt yuv420p` | the encoder's input must be 8-bit 4:2:0 (`TranscodeOptions::pixel_format`); frames are not converted, so a source decoded to another format is refused before the encoder starts (FFmpeg converts it) |
| `-strict -2`, `-strict experimental` after the input | nothing, when every selected stream is encoded with libx264, aac, libmp3lame or libopus: the pinned FFmpeg writes the same file without it. Refused where FFmpeg's output changes or is not known to stay the same: a copied stream, another encoder, and a video that is or may be stereo or spherical, whose layout FFmpeg then writes to MP4. That is a source with stream side data or a clean aperture; an MP4 file with the name of an `st3d`, `sv3d`, `uuid`, `vexu`, `hfov` or `cmov` box anywhere outside its media data, or with more than 16 MiB there (FFmpeg reads the first five at any level of the file); an H.264 stream with a frame packing SEI message, a unit type outside 1 to 13, a start code inside a unit (FFmpeg reads another unit after it), another unit than parameter sets in its configuration, or packets that add up to more than the file; and a codec other than H.264, VP8, VP9 and AV1. Copied H.264 video beside encoded AAC has its own rule ([copied-video-aac-fallback.md](copied-video-aac-fallback.md)). Other levels are refused |
| `-movflags +faststart`, `faststart` | nothing: the movie box is always first |
| `-f mp4`, an output named `.mp4` | the output container |
| `-f hls`, an output named `.m3u8` | the MP4 output, cut into MPEG-TS segments ([hls-output.md](hls-output.md)) |
| `-noautorotate` before the input | rotation kept as metadata, not applied to the frames (`TranscodeOptions::rotation`) |
| `-fps_mode passthrough`, `-vsync passthrough`, `-vsync 0` | the frames' own times, which this pipeline always keeps, counted from the start of the file ("Passthrough", below) |
| `-fps_mode cfr`, `vfr`, `auto` | the numbering of "Sources at FFmpeg's rate" (below): `cfr` fills gaps, `vfr` leaves them open, `auto` is the default. `cfr` also fills the time before a late first frame, after `-ss` for example, and `-r` alone does not |

FFmpeg's defaults, where the command leaves them, are this pipeline's:
CRF 23 and `medium`. Where FFmpeg's behaviour differs from this
pipeline's, the command is refused where the difference would change the
output, before the encoder starts:

- **Autorotation.** Without `-noautorotate`, FFmpeg turns and mirrors the
  frames as the source asks and writes no rotation, and so does this
  pipeline (`Orientation` in [frame-output.md](frame-output.md)). The turn
  comes before a crop or a scale, `-s` names the size of the turned frames,
  and a quarter turn also swaps the two terms of the pixel shape. 4:2:2 on
  its side is widened to 4:4:4 before the turn and encoded as that. FFmpeg
  applies any other angle with its `rotate` filter: a track that states one
  is refused, and one stated by the movie header alone is left out, frames
  and matrix. A turned track beside a movie matrix of zeros is refused too.
  A display orientation message in H.264 or HEVC video turns the frames as
  it does images, once whichever decoder runs; with `-noautorotate`, FFmpeg writes its turn as the
  output's matrix, and this pipeline doesn't.
  After `-ss` before a Matroska input with reordered frames, FFmpeg can start
  at an earlier keyframe than this pipeline and follow the message there.
  With `-noautorotate` both write the source's matrix, translation and
  projection included and whatever the output's size, or its Matroska projection. A Matroska source with a
  pose other than zero is then refused, and one with a projection other than
  a rectangle always is.
- **Uneven times.** Without `-fps_mode passthrough`, FFmpeg gives each frame
  a number at the source's rate. It drops frames that come too close
  together, and only HLS output repeats frames to fill gaps (`vfr.mp4`: 33
  frames in, 33 out in MP4). Where the presented frames of an MP4 or MOV
  source are evenly spaced (one interval above zero between every two, in the
  track's time base) and start at time 0, the two give the same frames without
  that (B9's Q2 pairs every frame with FFmpeg's output of the same command, and
  fails when the counts differ). The others, and the frames of a Matroska
  source, are numbered as FFmpeg does ("Sources at FFmpeg's rate", below). A
  source whose rate or times are not known is refused. So is, without `-r`, an
  MP4 or MOV source whose listed rate is a close call: a wrong rate would give every frame
  another time. It counts as one where the file has a second video, or where
  the listed rate changes when the limits that choose it move a little (0.03
  and 0.08 in place of 0.04, 0.014 in place of 0.01, "`r_frame_rate`" in
  [compat-cli.md](compat-cli.md)) or when three packets more or fewer come
  before the last track (`rate_is_clear` in `ffprobe/iso.rs`). It also counts
  as one where the listed rate is below one frame a second, where two rates
  fit equally badly, and in every file with fragments: no rule that is known
  gives FFmpeg's rate for all of those, above all with a pause. That holds for
  evenly spaced frames that start later than time 0 too. A file that announces
  fragments (`mvex`) and has none counts as one with fragments, because FFmpeg
  can start it at another time. Pauses count too, where the first 99 packets fit
  no standard rate (`pauses_leave_rate`): FFmpeg seems to stop reading for the
  rate about 5 seconds after the third packet. The packets that the rate is then
  taken from may reach 1.8 seconds past the third, or 3.2 where the clock is
  listed, and one to three fewer must give the same rate. An encode takes the
  average where no standard rate fits, or only one above 210. If two packets
  at the usual distance would then share a frame, no slower standard rate may
  fit the first eight or more packets, also where the first 99 fit one above
  210. That does not count where no two of the first 99 frames are shown more
  than 1/20 second apart, because FFmpeg has then read all 99: a phone's slow
  motion is at 30 frames a second in one part and 240 in the next. Decode
  times do not decide that, as reordering can move them farther apart. Of
  32,680 made files with pauses that pass all this, 64 differ from FFmpeg's
  output: 55 in frame times, by up to 50 ms, 8 keep more frames (in the worst,
  100 where FFmpeg keeps 32) and one keeps 196 where FFmpeg keeps 199. Of
  5,588 made slow-motion files, 50 differ: 19 in frame times, 23 keep more
  frames, and 8 at a clock of 600 keep up to 5% fewer. The limits leave every
  recording that matches FFmpeg on this path.
  This also refuses some sources whose rate is right. A rate that is far off
  can stay the same through all of that. So a source is also refused where
  fewer than a fifth of its frames would have a number of their own, or where
  the usual distance between two is more than 20 frames at a standard rate
  (`rate_is_likely` in `ffmpeg/frames.rs`): of 80 uneven recordings, the one
  that loses the most keeps a quarter and the largest distance is 6 frames,
  while a wrong rate for a clip with a long pause left 4 of 60 frames. And it
  is refused where the rate it would be encoded at is below one frame a second,
  whichever rate is listed, or where that distance is more than a second: FFmpeg
  often takes another rate there (23 of 51 made files below that rate, and 2 of
  about 300 with that distance). Where the average is taken because the clock is
  listed, the limit is a quarter of a second: FFmpeg can find a standard rate for
  a few slow frames that this estimate does not find. In the 68 recordings that
  are encoded, that distance is at most 0.05 seconds. Three more kinds are
  refused. The first is a video that starts later than its file and whose edit
  list starts inside a frame: FFmpeg leaves that frame out and starts the next
  one at the edit's start. The second is encoded
  sound of a source that a chapter, subtitle or data track starts before its
  sound and video: FFmpeg starts that sound earlier, by the encoder's
  priming. Copied sound and the video keep their distance to such a track.
  The third is H.265 with frames that are shown before a keyframe and stored
  behind it, where the output can start at that keyframe: FFmpeg leaves some
  of them out (`may_start_before_a_keyframe` in `ffmpeg/frames.rs`). An
  encode of numbered frames that fails goes to the fallback: the x264 program
  works out one time base for all the times, and stops where it is past 32
  bits.
- **Passthrough.** With `-fps_mode passthrough` the output counts from the
  start of the file, as FFmpeg's does: the start time `coreav ffprobe`
  prints, which streams that are not selected set as well. A subtitle sets
  it only where it starts less than a second before the audio and video. A
  file whose streams all start at 0.7 s gives an output that starts at 0, and a video
  that starts after its sound stays that much later. Copied and encoded
  sound moves with the video. Encoded sound that starts late keeps the rest of
  its delay, the distance to the first stream ("Audio-only output"). FFmpeg
  also moves each frame to the nearest place at the stream's `r_frame_rate`,
  where two can share a time; this pipeline keeps the distances between the
  frames, so that the first frame can be off FFmpeg's by up to half a frame. Two kinds of source keep
  their times: one that starts before 0, and one in fragments whose sound is
  copied to MP4, because the writer moves copied streams of unfragmented
  files only. `coreav transcode` has no start to count from and keeps the
  source's times.
- **Times in decode order.** A source whose frames are reordered
  (`has_b_frames` above 0) but whose container gives no composition
  offsets: FFmpeg derives other times for its frames ("Times in decode
  order" above, `size_inband_sps.mp4`). Refused without
  `-fps_mode passthrough`.
- **Left crops.** By default the pinned FFmpeg decodes an H.264 left crop
  that is not aligned uncropped (`size_left_crop.mp4`, the B4 baseline
  above), where CoreAV's native decoder crops as specified. An H.264
  picture cropped at its left or top edge (its sequence parameter set in
  the stored configuration) is refused.
- **Size changes.** Where the frame size changes within the stream,
  FFmpeg resizes the later frames to the first size with its own scaler,
  and this pipeline with its own (`size_vp9_resize.mp4` at `-crf 0`:
  0.77 dB below FFmpeg against the source). `TranscodeOptions::one_size`
  refuses such a stream when the first other size comes, before anything
  is written.
- **Chapters.** MP4 output has them as FFmpeg writes them, in a text track
  and a Nero list ([remux.md](remux.md#chapter-tracks)). The track's clock is
  the least common multiple of the encoders' clocks: the numerator of the
  video's frame rate and the audio's sample rate, or the source's clock for a
  copied stream. A source with chapters is refused for other outputs, and so
  is one whose chapters `coreav ffprobe` lists only in part. With
  `-fps_mode passthrough` a source with chapters that does not start at 0 is
  refused too: FFmpeg moves them with the start, and this pipeline does not.
- **Timecodes.** FFmpeg writes a source's timecode as a `tmcd` track; this
  pipeline does not. A stream with a `timecode` tag is refused.
- **Stream order.** FFmpeg writes the selected video first, then the
  audio; this pipeline keeps the source's order. A source whose selected
  audio comes before its video is refused.
- **Audio.** Selected audio follows the default AAC rules above unless a
  matching codec option selects another behavior. Explicit codec options
  keep their precedence; unsupported source, layout or rate combinations
  remain refused.
  Copied audio the MP4 writer does not take (PCM; anything but AAC or MP3
  in an `mp4a` sample entry and Opus in an `Opus` one from MP4/MOV, AAC
  and Opus from Matroska) is refused before the encode, where the writer
  would fail after it.

A refusal found once the input is read (the four above, a pixel format,
an edit list, anything this pipeline refuses as `Unsupported`, a video
no decoder of the build takes or allows, such as HEVC in a build with the
native H.264 decoder alone) goes
through the same refusal point as an option, so a script sees exit
status 4, and nothing is written.

## Crates

| Crate | What it gets | `unsafe` |
|---|---|---|
| `coreav-transcode` (new) | Options, the pipeline, the encoder process, the Annex B reader, the AAC encoder's output reader | forbidden |
| `coreav-isobmff-write` | Remux with one video stream, one audio stream, or one of each replaced | forbidden |
| `coreav-backend-libopus` (new) | The libopus encoder, behind the `libopus` feature | forbidden: the `opusic-c` crate's `unsafe` is a dependency's |
| `coreav-audio` | Used as it is: the audio decoded to float, at 48 kHz for the Opus encoder and at its own rate for the AAC encoder | forbidden |
| `coreav-thumbnail` | The video stream's packets as a stream, for a whole file | forbidden |
| `coreav-worker` | The hidden sandbox entry that sets limits and `exec`s; the Opus encoder process and its reader (`opus`, the `libopus` feature) | crate `deny`, these modules `forbid` |
| `coreav-cli` | `coreav transcode`, in builds with a decoder backend (the `transcode` feature, which `ffmpeg-fallback`, `native-h264`, `dav1d` and `libvpx` turn on, and which brings in `coreav-worker` for the sandbox launcher, so a `native-h264`-only build has it too) | forbidden |

x264 and FFmpeg are programs: nothing GPL is linked or bundled, and the
operator installs the video encoder and the AAC encoder. libopus is the one library an
encoder crate links, opt-in (policy record 0042).

## Rejected alternatives

- **Linking libx264.** GPL: CoreAV never bundles it, and FFmpeg's
  libraries are never linked.
- **An encoder crate in this item** (OpenH264, NVENC, or an AV1 encoder
  for AV1 output). Each needs a recorded encoder policy
  first; OpenH264 adds a patent question of its own.
- **libopus in the `coreav` process.** Policy record 0042 runs software
  encoders sandboxed by default: the samples come from untrusted files,
  and a crash or a runaway allocation in the encoder would take the
  transcode with it. The process costs one copy of the samples through a
  pipe, small beside the video's frames.
- **The `opus` crate.** Its 0.3 binding, `audiopus_sys`, is unmaintained
  (RUSTSEC-2026-0150), and 0.4 always builds the libopus that
  `opusic-sys` bundles. `opusic-c` without its default features links the
  system's libopus, as the dav1d and libvpx backends link theirs, and its
  safe API sets the complexity too, which the bars compare at FFmpeg's
  documented default of 10.
- **Downmixing more than two channels to stereo.** FFmpeg's `-c:a
  libopus` writes such a stream as surround Opus (channel mapping family
  1), so a downmix would be another output than the command's; it is
  refused instead, and family 1 is a follow-up.
- **Encoder output in a container** (x264's `--muxer mkv` or `flv`,
  `ffmpeg -f matroska`) for its timestamps. The two programs would need
  different readers, FLV keeps milliseconds only, and the timestamps the
  encoder knows are the constant-rate ones it was given; the source's are
  better, and Annex B is the one format both programs write.
- **A constant rate for the encoder**, the source's average snapped to a
  common rate, as this note first had it: simpler (raw video to both
  programs, no timecode file), and the output's timestamps are the
  source's either way. Measured by the harness on `vfr.mp4`: ΔPSNR −0.98
  dB and a size ratio of 0.88 against FFmpeg's baseline (which hands
  libx264 the real times), failing Q1; and a told rate below the closest
  two frames' made `ffmpeg -f null` report colliding frames (B1), which
  needed a rate rule of its own. With the frames' own times both programs
  encode as the baseline does.
- **Other carriers of the times for FFmpeg.** NUT carries raw video with
  timestamps too, but needs more of a format (frame codes, checksums,
  syncpoints) for no gain; `setpts` expressions or a concat list of
  per-frame durations grow with the stream and are fragile; Y4M has a
  constant rate.
- **Y4M instead of raw video.** Self-describing, but fixed to one size and
  rate for the stream just as raw video is, and the size is known anyway.
- **Shared memory to the encoder.** Both programs read pipes or files.
- **Decoding and encoding in one FFmpeg** (the fallback's FFmpeg also
  running libx264). Fewer copies for the codecs the fallback decodes, but
  a second pipeline to verify, frames that never cross the decode
  boundary (its limits and checks), and no CoreAV frame operations. It can
  be measured later against the same bars.
- **The encoder inside the decode worker.** A compromised decoder would
  reach the encoder's output; and the native and dav1d paths decode in
  this process anyway.
- **Writing `mdat` first and the movie box last** (FFmpeg's default
  without `+faststart`): no spool file, but the output would not start
  playing before it is fully read, which web delivery needs.

## Limits

The decode limits of `docs/design/decode.md` apply to the decoder, and the
container limits to the demuxers and the MP4 writer, with one
change: `max_decoded_bytes` (4 GiB of frames a decoder outputs, the work
of one thumbnail request) is raised, where that is larger, to the stream's
packets times a frame of its declared size at 6 bytes a pixel (4:4:4 at two
bytes a sample, the widest a decoder outputs; four times an 8-bit 4:2:0
frame, room for a stream that grows within it), or of `max_frame_bytes`
where the container declares no size. A transcode decodes the whole stream
and each packet decodes to at most one frame, so the decoded bytes of a
request stay bounded by its input, as the limits policy asks; at 4 GiB, any 1080p
video longer than about 55 s failed (46 of the corpus files of the first
correctness run, with every backend). The configured value stays the
floor, so a caller cannot set a lower cap for a transcode than for a
thumbnail; a stream that grows past four times its declared area (a
recording that starts small and ramps up) can still reach the cap once
past the configured 4 GiB, and a stream that declares a huge size gets
room for frames of that size. Rejected: no cap, with the time limit as the
only bound, which the limits policy rejects; and packets times `max_frame_bytes`
(512 MiB), which never trips. Added:

| Limit | Default | Why |
|---|---|---|
| Output size | 16,384 × 16,384 | The frame model's limit; x264's own levels are lower. x264 encodes up to it (16,384 × 1,024 checked; 16,400 wide refused), within the sandbox's address-space budget. |
| Frame to FFmpeg | 2^28 − 32 bytes | FFmpeg's Matroska reader refuses an element over 2^28 bytes (a black box: a frame 32,772 bytes over was refused, one 16,380 under read), and each frame is one block: a larger output (16,384 × 5,462 at 4:4:4, 8 bits) is refused before the encoder starts with `--encoder ffmpeg`. |
| Encoder access unit | `max_packet_bytes` (128 MiB) | The container limit; a coded 8K frame is far below. |
| NAL unit | 128 MiB | As an access unit. |
| NAL units per access unit | 1,024 | x264 writes one slice a frame by default; a few headers. |
| Pictures held in one open period | 65,536 | A period's pictures wait until the next IDR picture (or the end) fixes their order; x264 writes one at least every `--keyint` (250) frames. |
| Bytes held in one open period | 1 GiB | The same, in sample bytes. The period is held in memory: an open-GOP stream (x264's `--open-gop`, which CoreAV does not pass) is one period, so its whole encoded video must fit these two. |
| Parameter set | 65,535 bytes | The `avcC` length field. The 32 + 256 stored sets are outside the access unit and period caps; this bounds them at 18 MiB. |
| Parameter sets | 32 SPS, 256 PPS | The id ranges of H.264. |
| Pictures from the encoder | frames sent | More is a protocol error. |
| Spool file | 64 GiB | Far above any CRF 23 output of a file within the decode limits. |
| Encoder messages kept | 64 KiB of standard error | For the error message. |
| Time without progress | 3,600 s | See "Time" below. `--timeout` replaces it by a limit on the whole transcode. |
| Processor time of an encoder or a sandboxed decoder | 604,800 s for each CPU | See "Time" below. With `--timeout`, that time for each CPU. |
| Encoder address space | `max_memory_bytes` (8 GiB), or more for large frames: the bytes of an output frame times 128 + 16 per encoder thread (x264's default is 1.5 a CPU), plus 1 GiB; at most 4 × `max_memory_bytes` and half the memory the process may use (`MemTotal`, or a container's cgroup limit at `/sys/fs/cgroup` where lower; 2 × `max_memory_bytes` where neither is known), never below `max_memory_bytes`, so in a container of less than twice that the encoder still gets `max_memory_bytes` | x264 holds a frame per frame thread and lookahead position, and its references: 8K 8-bit at `medium` on 8 CPUs reaches about 8.1 GB resident (measured with the pinned x264), so 8 GiB failed 8K sources in `malloc`. The caps keep a hostile stream of large frames (the hostile suite declares 16,384 × 8,192) from taking the host's memory: on a 16 GB host the budget stays 8 GiB. The thread count is `available_parallelism`, which follows a container's CPU quota where x264 counts the host's CPUs, so in such a container the budget can be lower than x264 needs; `--threads` sets both. |

**Time.** A long video on a slow machine can take many hours, so an encode has
no limit on its whole time. It ends once none of its steps has finished
anything for an hour (`progress::TimeLimit`). The outputs of a command are made
one after another, and each has its own clock. These things start the hour
again:

- a frame that comes out of the video decoder, up to eight for each packet it
  got, which is as many as a VP9 superframe holds; one more ends the encode;
- a raw RGB frame that was read, or a picture made from a PNG file;
- a packet that the decoder took and whose frame isn't wanted, as before the
  start of a cut;
- a read of the source by an audio encode, whose number the file bounds;
- a keyframe whose header was read to tell whether the pictures change size
  (`VideoStream::cut`), whose number the file bounds too; a failed read doesn't
  count;
- a packet looked at for a display orientation message before the encode,
  whose number the file bounds too;
- for an encoder process, a whole video frame or block of samples that its pipe
  took, or output that starts a picture or completes a packet; x264 gives many
  pictures only after its last frame, and no more count than it got frames; AAC
  and MP3 frames are read only after the encoder has ended, so there each 8 KiB
  count, which is more than a frame;
- for an encoder in this process, a finished picture or packet;
- a write to the output.

Only `coreav` itself measures, and only work that it gave out counts. A process
that sends frames of no packet, or bytes that complete nothing, gets no more
time.

Every wait asks the same clock (`coreav_decode::Progress`): encoder processes,
sandboxed decoders, and FFV1 at each row. The clock adds up the
time every tenth of a second and whenever something asks it, at most a second at
once. So at most a second counts of the time in which `coreav` was stopped, its
container frozen or the machine asleep. Time that a decoder waits for whoever
reads a pipe doesn't count, however short the wait (`Decoder::hold`). A write of
audio to a pipe is progress once it has ended, however long it took
(`progress::Piped`).

The clock runs until the output is complete, also while the encoded streams are
put together (`TimeLimit::while_writing`). Each write looks at it before it
starts. When a write took longer than the hour, the next one fails. If it was the
last, the output is complete and the command succeeds.

A time limit reached always ends the command with exit status 1. FFmpeg never
gets the command then, because it would start again after all that time
(`ffmpeg::handed_over`). The first cause decides (`encoder::Shared::record`):
what an encoder or its output does after the limit has ended it changes nothing,
and an error that came before stays that error. An encoder that the system ends
at its limit on processor time, days later, isn't told apart from one that fails.

An encoder or a sandboxed decoder that hangs is killed after the hour. A decoder
in this process has a deadline that moves with the clock between its calls
(`progress::followed`, through `Decoder::hold`) and is a fixed time while it
works on a packet. So an encode still fails when `coreav` is stopped in the
middle of a packet for longer than the hour. A machine that sleeps isn't such a
case on macOS and Linux, where that time isn't in the system clock that the
deadline uses. A picture can't be interrupted.

A sandboxed decoder reports frames, not packets. So a packet whose frame isn't
wanted counts when it is queued for the decoder's process, and nothing counts
while that process works through the queue. When a cut starts so far behind its
keyframe that decoding up to it takes more than an hour, the command ends with
an error. That needs more than an hour of decoding without one wanted frame, and
only a decoder in a process of its own (dav1d, libvpx, FFmpeg) is concerned.

A file made to give a frame every 59 minutes goes on. The number of frames, the
decoded bytes and the spool file still bound it. A decoder or an encoder in a
process of its own also has a limit on processor time, which stops it even after
`coreav` was killed: seven days for each CPU it may use. An encoder that keeps
all of them busy reaches it after a week. Codecs in this process have no such
limit.

`coreav transcode --timeout` stays a limit on the whole time, with the processor
time that it allows on all CPUs.

**Pacing.** The decode boundary's `send_packet` never blocks, and the
fallback's packets wait in the worker up to `max_pending_bytes` (1 GiB)
before the decoder fails with `Limit` (`docs/design/decode.md`, "Threads
and backpressure"); a transcode sends every packet of the stream, faster
than FFmpeg decodes a high-bit-rate one. So it keeps the presented packets
sent whose frames have not come (each frame received retires the oldest),
and past 64 of them and a quarter of `max_pending_bytes`, it waits for a
frame (polling every millisecond) before it sends the next packet. Only
frames of presented packets retire one. After 5 s without any frame,
nothing that will come is in flight (the decoder dropped those frames, or
holds them until it has more), so every packet counted is retired and the
transcode goes on: a decoder that holds frames back, or drops corrupt
ones, cannot stall it, while a slow one (8K ProRes at a few frames a
second) is waited for. The wait needs the worker to hand on frames while
no packet comes (`docs/design/decode.md`, "Threads and backpressure"); in
round 2 it did not, so each wait ended only at the 5 s stall, which
retired every packet counted while FFmpeg had not read them, and a
5472x3078 HEVC stream at 155 Mb/s passed the worker's limit after a few
such waits. Packets the source does not present are not
counted: the sandboxed decoder returns no frame for them, so nothing would
retire them; a
trimmed prefix of more than `max_pending_bytes` sent faster than the
fallback decodes it still fails with `Limit`. Rejected: blocking in the
trait, which `docs/design/decode.md` leaves to frame extraction; and a
fixed packet count, which does not bound bytes.

## Bars

Fixed before any measured run, and judged on the commit that adds the
measurement. Inputs: the fixtures (`scripts/gen-fixtures.sh`,
`scripts/gen-fixtures-mkv.sh` and the decode fixtures), and corpus v1
`real` files in MP4, MOV, Matroska or WebM whose video stream's codec is on
the default decode allowlist. Classes are that codec: H.264, HEVC, AV1,
VP9, VP8, ProRes. A file CoreAV refuses (a pixel format outside the
accepted ones, an edit list outside the simple model, a refusal of the
demuxer: a `coreav.error/1` of kind `unsupported_feature`,
`unsupported_container`, `truncated_structure` or `invalid_structure`)
is counted apart by reason, never dropped silently; any other failure
counts against the bars. Only the input side (the demuxers, the decoder
and the format and edit-list checks before the encoder starts) reports
those kinds: errors of the encoder program, the Annex B reader and the MP4
writer are reported with the kind of a failed backend (`decode` in
`coreav.error/1`, with a message naming the encoding side), never with
those, so a defect there cannot pass as a refusal.
Refusals of files whose baseline succeeds are listed by file. The corpus
shares of B2 and B3 are judged over all classes together and reported
per class, and every class must also reach **95%**. The A/V offset of B2 is
taken against the first audio stream written. Where `coreav remux IN`
cannot write the source (a video codec MP4 cannot carry), B3's
timestamps are compared with `coreav remux --streams <audio> IN`, and
where that refuses an audio codec MP4 does not carry, with each audio
stream remuxed alone: the streams it writes are the ones B3 expects, and a
file where it writes none is not one with audio.

Arms: CoreAV with `--encoder ffmpeg` (the pinned FFmpeg 7.0.2) and with
`--encoder x264` (an x264 program built from 4613ac3, the commit of that
FFmpeg's libx264, without its own demuxers or muxers; the binary's
SHA-256 is recorded with the results). Both are judged. The baseline is
the pinned FFmpeg:

    ffmpeg -nostdin -noautorotate -flags +unaligned -i IN -map 0:<video> [-map 0:<audio>]... \
           -c:v libx264 -preset P -crf Q -c:a copy -fps_mode passthrough OUT.mp4

with the `-map` options naming the streams CoreAV's summary lists as
written. Section
8.8's baseline is the fastest `ffmpeg` command whose output passes the
same oracle. `-fps_mode passthrough` is needed for B2: without it, FFmpeg
writes MP4 at a constant rate and duplicates frames (the `vfr.mp4` fixture:
33 frames in, 50 out). `-noautorotate` keeps the matrix instead of turning
every frame (checked on `rotate_ccw90.mp4`), which is the cheaper output
and the one B4 compares. `-flags +unaligned` makes the pinned FFmpeg apply an H.264 left crop
exactly (ITU-T H.264 7.4.2.1.1): by default FFmpeg 7.0.2 ignores a left
crop that is not aligned and outputs the uncropped picture (the
`size_left_crop.mp4` fixture: 1280 columns instead of columns 48 to 1279),
where CoreAV's native decoder crops as specified. Every FFmpeg decode of a
source in these bars (the baseline, the Q1 reference, the PSNR inputs)
takes it; on every other fixture it changes no decoded frame. B9's
FFmpeg command does not: it is the command line a user runs, and
`coreav ffmpeg` refuses an H.264 picture cropped at its left or top edge.

The baseline is timed on every file, though its own output does not pass
B2 or B3 on every file (FFmpeg moves the audio against the video on some edit
lists and fragmented files, by up to 20 ms on the fixtures); those files
are counted and reported, and no other FFmpeg command is searched for:
choosing a command per file would make the baseline depend on the results,
and the commands that could pass those files differ from this one only in
how they mux, so their time is about the same. A
file whose baseline fails to run is counted apart for B4 and B5 only.
The command most often used
(`ffmpeg -i IN -c:v libx264 -crf Q -preset P -c:a copy OUT.mp4`) is timed
beside it for information, never for a claim.

Correctness runs use `--preset veryfast --crf 23` (B-frames and
B-pyramid, as `medium`), on the fixtures and on corpus files whose video
is at most 120 s long, taken per class in the order of
`sha256("coreav-transcode-v1:" + sha256)`: at most 200 files a class, and
a file is skipped (counted apart as "over budget") when it would take the
class past 1.2 × 10^11 pixel-frames (width × height × the video
stream's packets, from `ffprobe` before any run; packets stand for frames
so that selection needs no decoding). A second configuration, `--scale -2:360`,
runs on the first 100 selected files, over all classes in the order of
that hash, whose video is taller than 360 rows, against
FFmpeg's `-vf scale=-2:360`. The correctness runs may run on any host;
they are not timed.

Size of the runs, estimated before them: at `veryfast` an 8-vCPU host
encodes roughly 3 × 10^8 pixels a second and decodes several times that,
so one pixel-frame costs about 2 × 10^-8 s across the three encodes and
the PSNR passes: at most about 40 minutes a class for correctness. For
speed, `medium` encodes about 10^8 pixels a second, and each file is
encoded ten times (three commands, three rounds each, and the
information command once).

1. **B1, the output decodes cleanly.** `ffprobe -v error -select_streams
   v:0 -show_frames OUT`, which decodes every video frame and reports the
   decoder's errors without a muxer in between, exits 0 and prints nothing
   on standard error, and `ffprobe` reads every stream: 100% of outputs. (The copied audio is judged by B3; its own
   defects are the source's. A cover image in the movie metadata, copied
   as `coreav remux` copies it (`docs/design/remux.md`),
   which `ffprobe` lists as a video stream with the attached-picture
   disposition, has to be read but is not a written track.) Where the build has the native decoder, it
   also decodes the output's video, and its frames equal FFmpeg's
   `framemd5` of it (decoder conformance): 100% of the
   outputs within that decoder's scope (`docs/design/h264.md`: 8-bit
   4:2:0); the others are counted apart by profile.
2. **B2, frames and timestamps exact.** The output's video frames
   (`ffprobe -show_frames`, presentation order, `best_effort_timestamp`
   as an exact rational) equal the source's presented frames of the same
   stream in count, and in time relative to the first frame within half a
   tick of the source's time base (exact when the output keeps it), a
   source time that repeats the one before expected one tick after the
   frame before while that is below the next source time, and not
   expected otherwise ("Which frames"; for the rounds after round 2);
   the
   first video frame's time minus the first audio packet's equals the
   source's within 1 ms. In B9, a command with `-fps_mode passthrough`
   counts from the start of the source file ("Passthrough"), which
   `ffprobe` gives for the source: its first frame is at the source's time
   less that start, as the output's clocks hold it. An empty edit states
   that delay at the nearest tick of the movie clock (ISO/IEC 14496-12
   8.6.6), and the frame is at the tick of the video's time base nearest to
   that. An output without an empty edit has only the video's time base. A
   time halfway between two ticks may be at either. The source's
   time counts from the delay that an MP4 source's own edit list states,
   which `ffprobe` prints on the stream's clock.
   Every other command of B9 counts from the start of the source file too
   where the video starts after 0 ("Sources at FFmpeg's rate"): the first
   frame is at the whole number of frames of the rate named there nearest to
   its time less that start, and the distance to the audio follows
   from it. In that case, and where the source's times are not at whole
   numbers of frames after the first, FFmpeg moves the frames, so the times
   are not compared with the source's: every frame is at the number that it
   has in the output of FFmpeg's same command.
   Fixtures 100%; corpus at least 99% of files.
3. **B3, audio copied exactly.** For every audio stream written, its
   packets (`ffprobe -show_packets -show_data_hash MD5`) equal the source
   stream's in count and data, and the same stream of `coreav remux` of
   the same input in timestamps and durations. In B9, a command with
   `-fps_mode passthrough`, or of a video that starts after 0, has every
   timestamp earlier by one amount, the start of the source file, and the
   same durations. The amount is the one the clocks of the source and the
   output hold: a Matroska source that
   counts in milliseconds starts its sound at 477 ms, which a clock of
   44,100 Hz has no tick for, and the output still starts at 0. A distance
   halfway between two ticks of either clock may be at either: Opus with
   its usual 312 samples (6.5 ms) before the start, copied from a source in
   milliseconds, has two such places 1 ms apart where it starts after the
   file. Fixtures 100%; corpus at least 99% of files with audio.
4. **B4, quality.** PSNR is the `average` of FFmpeg's `psnr` filter, over
   all planes, pairing the `n`-th presented frame of each input: both
   inputs read with `-noautorotate` and `-reinit_filter 0`, each through
   `scale=W:H` at the output's size (so a source that changes size reaches
   `psnr` at one geometry; on CoreAV's and the baseline's outputs it does
   nothing) and then `settb=1,setpts=N` before `psnr` (the filter pairs
   frames by timestamp, and `setpts=N` alone pairs wrongly when the two
   time bases differ). The comparison fails when the frame counts differ,
   and a comparison that crashes or reports no value fails that file's
   B4.
   - **Q1, against the source.** The reference is the source decoded by
     FFmpeg with `-noautorotate`, through the `scale=W:H` above (which
     is FFmpeg's `scale` filter to the output size in the scaled
     configuration). Per file, `ΔPSNR` is CoreAV's PSNR minus the
     baseline's, both against that reference. Per class and arm: median
     `ΔPSNR` at least **−0.10 dB**, and at least **98% of files** at
     least **−0.50 dB**; and the median of the video streams' size ratio
     (CoreAV / baseline) between **0.98 and 1.02**, so neither side buys
     quality with bits.
   - **Q2, against FFmpeg's output.** CoreAV's output against the
     baseline's: per class and arm, median at least **35 dB** and at least
     **98% of files** at least **30 dB**. The same encoder with the same
     settings on the same frames differs only through rate-control inputs;
     a wrong frame, order, colour range or shifted line costs far more.
   - Fixtures: Q1 and Q2 for every fixture; `--bitrate 1M` on the
     fixtures of at least 5 s has the video bit rate within 10% of the
     baseline's with `-b:v 1M`.
5. **B5, speed.** Held-out files (`holdout: true`) of the
   classes above, video 1 to 120 s long, taken per class in the order of
   `sha256("coreav-transcode-speed-v1:" + sha256)`: at most 25 files a
   class, and a file is skipped (counted apart as "over budget") when it
   would take the class past 4.8 × 10^10 pixel-frames, about 80 minutes a
   class at the estimate above, so the whole run stays near 8 hours of a
   `c4-standard-8` (under 5 USD at the script's 0.60 USD an hour bound).
   Refused files are counted apart. When the budget leaves a class with
   fewer than 5 timed files, its remaining eligible files are taken in
   ascending order of pixel-frames, past the budget, until 5 are timed or
   none is left (at most about 2 more hours over all classes, so the run
   stays under 10 hours and 6 USD). Every class with at least one timed
   file is judged, and its file count and interval are reported. `--preset medium --crf 23`, no scaling. Each command is
   a process timed from outside, the source in the page cache and the
   output on tmpfs; 3 rounds a file in alternating order, a file's time the
   median of its rounds, its ratio CoreAV / baseline. Bar: the median of
   the per-file ratios at most **1.05**, overall and in every class, for
   each arm, with a bootstrap 95% confidence interval (10,000 resamples).
   Backends: a build with `native-h264`, `dav1d` and `ffmpeg-fallback`,
   under the default policy; the results say which ran per class. Host: a
   Compute Engine `c4-standard-8` (`scripts/gcp_vm_job.py`), with a gate
   file's baseline time before and after the run; the run is void when
   they differ by more than 5% (the gate command is the baseline
   without audio, `-an`: it measures the host, not the job).
   - **Why above 1.00.** The encoder is the same libx264 with the same
     settings, and its time is most of the job; the roadmap says "with the
     same encoder and settings, encoding itself is no faster than
     FFmpeg's". What CoreAV adds is set by policy: the encoder must run as
     a separate program (GPL), and third-party decoders in a sandboxed
     worker, so each frame crosses a process boundary on its way in and
     out (a copy from the worker's shared memory and a pipe to the
     encoder), and each run starts two or three processes where FFmpeg
     starts one. FFmpeg passes frames by reference in one process. 1.05
     bounds that cost at 5% of the median file's time. A "faster" claim
     still needs the upper bound of its interval below 1.00, and none is
     expected from this item: the roadmap expects CoreAV's transcoding
     wins from encoding fewer frames (smart rendering, the
     copy-when-possible router and ladders).
6. **B6, hostile input.** Every file of the hostile-input suite
   (`tools/hostile/generate.py`) through `coreav transcode`:
   exit 0, or 1 with a `coreav.error/1` object; no crash, signal, hang
   past the timeout, leftover spool file or out-of-memory. A test encoder
   that writes garbage, more or fewer pictures than frames, an oversized
   unit, changing parameter sets, nothing, or that exits early or hangs:
   every case ends with an error, never a panic or a hang past the
   deadline.
7. **B7, fuzz targets**: the Annex B reader (units, access
   units, parameter sets, slice headers, picture order counts, `avcC`),
   the reader of x264's Matroska output (`x264mkv`) and the sample
   timing from presentation indices (`coreav-transcode/fuzz`), the replaced-stream remux with arbitrary
   samples (`coreav-isobmff-write/fuzz`), and the `--scale` parser. The
   input files are parsed only by the existing demuxers and decoders,
   which keep their own targets.
8. **B8, regression guard.** `coreav transcode` joins the CI guard
   (`docs/design/benchmarks.md`) on the fallback build, as `thumbnail`
   does: instructions of the `coreav` process (demux, frames from the
   worker, writes to the encoder, the Annex B reader, the MP4 writer) on
   the guard's H.264 fixture with `--encoder ffmpeg --preset ultrafast`,
   under the guard's tolerance, with `--scale` to a smaller size so the
   resize (`Picture::resize_with`) is counted. The worker, the decoder's
   FFmpeg and the encoder are other processes and not counted; their time
   is in B5. A CI job also runs B1 to B4 on the fixtures
   (`scripts/transcode_check.py`).
9. **B9, through `coreav ffmpeg`.** On the fixtures, both encoder arms,
   each of these command lines (`IN` and `OUT.mp4` substituted), the
   first nine as they appear in the command-coverage set
   (`commands-v1`), the rest covering each accepted option once:

       -i IN -c:v libx264 OUT.mp4
       -i IN -c:v libx264 -crf 19 OUT.mp4
       -i IN -crf 0 -c:v libx264 OUT.mp4
       -y -i IN -c:v libx264 -crf 24 OUT.mp4
       -i IN -c:v libx264 -crf 23 -preset medium -pix_fmt yuv420p OUT.mp4
       -i IN -vcodec libx264 -f mp4 OUT.mp4
       -i IN -vf scale=1920:-2 -vcodec libx264 -crf 20 OUT.mp4
       -y -i IN -c:a copy -c:v libx264 -pix_fmt yuv420p OUT.mp4
       -i IN -c:v libx264 -crf 1 OUT.mp4
       -noautorotate -i IN -c:v libx264 -preset veryfast -b:v 1M -c:a copy -movflags +faststart OUT.mp4
       -i IN -c copy -c:v libx264 -preset veryfast -s 320x240 -threads 2 -fps_mode passthrough OUT.mp4
       -i IN -an -c:v libx264 -preset veryfast OUT.mp4

   - Each command either runs, or is refused with exit status 4 for a
     reason this section names, writing nothing. A file CoreAV rejects
     (exit status 1 naming a truncated or invalid structure, which
     `compat-cli.md` keeps as CoreAV's verdict) is set apart and listed,
     as B1 to B4 set a rejected file apart. Any other failure counts
     against the bar.
   - A command that runs passes B1, B3 and B4 against FFmpeg running the
     same command line (Q1 at least −0.50 dB, Q2 at least 30 dB), and B2,
     on 100% of the fixtures it runs on, except the fixtures that miss B2
     with `coreav transcode` too (listed in Results); its output lists
     the same streams, by kind and codec, in the same order, as FFmpeg's.
   - FFmpeg itself running a command that CoreAV refused is listed by
     fixture and reason, for information.
   - Speed: the job is `coreav transcode`'s, with the same encoder and
     settings, so B5 is its speed and no other run is made; the
     compatibility command's own bar (`compat-cli.md`, B4, at most 1.00
     against the same FFmpeg command) is B5's 1.05 for these commands, for
     B5's reason. What the command adds of its own is reading the command
     line and the source's video index once more before the transcode.

   Changed 2026-10-29, after a local run on the fixtures and before the
   GitHub Actions run that decides B9 (the first run at the commit that
   makes this change; earlier runs do not count). The criterion first
   committed was "refused with exit status 4 for a reason this section
   names, writing nothing; any other failure counts against the bar".
   Two things changed:

   - A file CoreAV rejects with exit status 1 naming a truncated or
     invalid structure is set apart. `truncated.mp4` is rejected so, as
     `-c copy` rejects it (`compat-cli.md`) and as B1 to B4 set it
     apart; under the first criterion it would count against the bar for a
     defect of the input, which no encoder change can pass.
   - The refusals this section names grew: a late start, reordered frames
     without composition offsets, size changes, and chapters and
     timecodes were added where the local run showed FFmpeg's output
     differing from this pipeline's, and autorotation was widened from a
     quarter turn to any matrix other than the identity.

   Changed again 2026-10-29, after the run that decides B9, from review
   of the pull request. Three refusals were added, each for sources where
   the command ran with another output than FFmpeg's or failed only after
   the encode: copied audio the MP4 writer does not take (PCM, which
   failed with exit status 1 after the encode), repeated frame times
   without `-fps_mode passthrough` (FFmpeg cannot keep both frames at a
   constant rate), and an H.264 picture cropped at its left or top edge.
   B9's FFmpeg command no longer takes `-flags +unaligned`: with it,
   FFmpeg decoded `size_left_crop.mp4` as CoreAV does, where the command
   line a user runs does not. On the fixtures the only change is that
   `size_left_crop.mp4` is refused on every line, where it ran and passed
   in the deciding run. That run stands for the code it ran on; the CI job
   checks the changed code.

   A CI job runs B9 on every change (`scripts/transcode_check.py
   --compat`), with `COREAV_FALLBACK` naming no program, so that a refusal
   stands and is not handed to FFmpeg (`compat-cli.md`, "Fallback to
   FFmpeg"). Until 2026-10-30 it ran in strict-safe mode for that; strict-safe
   mode now also refuses the FFmpeg decoder and the `ffmpeg` encoder that
   B9's build and its `ffmpeg` arm use (`compat-cli.md`, "Strict-safe
   mode"). The bar, its commands and its arms are unchanged.

Spend: the correctness and speed runs together are capped at 10 USD in
the scripts that run them, and the actual spend is reported with the
results.

## PCM audio output

`coreav ffmpeg` writes `pcm_s16le` to WAV and raw `-f s16le` independently of the video transcode pipeline. It needs no video backend or external encoder. [PCM output](pcm-output.md) defines its container defaults, stream selection, refusals and correctness bars.

## Results

[`docs/measurements/transcode.md`](../measurements/transcode.md), with its
evidence. Two rounds; each is final for the code it ran on, and the bars
above are unchanged. Round 2 (`e4b215ed`):

| Bar | Result |
|---|---|
| B1 | Missed: fixtures 71/71; corpus 239/245 (`ffmpeg` arm) and 240/245 (`x264`), scaled configuration 90/92 (HEVC 14/16); H.264 125/125 and 57/57. Native decoder 65/65 and 209/209 (one 8K output past the decode oracle's own budget on the `x264` arm). |
| B2 | Missed: fixtures 70/71 (`size_inband_sps.mp4`, "Times in decode order"); corpus 97.6% and 98.0% (bar 99%), HEVC 78% (bar 95%); scaled configuration 96.7% (89/92), HEVC 15/16, VP9 7/8 and VP8 6/7; H.264 125/125 and 57/57. |
| B3 | Met: fixtures 38/38, corpus 99/99 (VP8 and ProRes have no file whose audio MP4 carries, so no B3 share). |
| B4 | Missed: the share of files within −0.50 dB and at 30 dB is 0.976 and 0.980 over all classes, 0.78 in HEVC, 0.97 in VP8, 0.96 in AV1 on the `ffmpeg` arm, and 0.94, 0.88 and 0.86 in the scaled configuration's HEVC, VP9 and VP8 (the files that failed or lost frames); every median ΔPSNR within ±0.02 dB and size ratio within 0.997 to 1.002; H.264 1.00. |
| B5 | Missed on both arms: the bar holds overall and in every class, and some classes are above it. At most 1.05: H.264 on both arms (`ffmpeg` 1.038 [1.031, 1.050], `x264` 1.024 [1.019, 1.034]); VP8 (1.046) and all classes (1.046 [1.034, 1.063]) on the `x264` arm. Above: HEVC, AV1, VP9 and ProRes on both arms, VP8 and all classes (1.058) on the `ffmpeg` arm. VP9 through libvpx, a later run on the same files: 1.075 and 1.074, missed (`docs/measurements/vp9-libvpx.md`). |
| B6 | Met: the hostile suite (321 files) and 276 mutated copies through the command, no failure (`scripts/cli_hostile_check.py --transcode`, in CI and in the evidence); the hostile encoders (`hostile_encoders_end_in_an_error_and_leave_nothing`). |
| B7 | Met: the fuzz targets `coreav-transcode/fuzz` (`annexb`, which also takes the sample timing, and `scale`) and `coreav-isobmff-write/fuzz` (`replace`). |
| B8 | Missed: the guard counts `transcode` (`bench/guard/baseline.json`), but the CI job that runs B1 to B4 on the fixtures is not in place: it would fail on B2's fixture miss above. |

What the misses are, in the measurement: a 16 GB host's memory cap at
8K, the pacing on one HEVC stream, repeated millisecond times in WebM,
one 8K AV1 stream through `--encoder ffmpeg`, and, for speed, the cost of
the sandboxed decoders above the 5% that B5 allows. On the `x264` arm, 10-bit
sources add the x264 program's own conversion of 10-bit input, which no input
CoreAV can stream avoids. With transparent huge pages off for that program its
median over the `ffmpeg` arm on 10-bit sources went from 1.428 to 1.172, still
above B5
([`docs/measurements/transcode-x264-10bit.md`](../measurements/transcode-x264-10bit.md)).
