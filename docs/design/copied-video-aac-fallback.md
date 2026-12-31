# Video beside encoded AAC

## Scope

A command that copies one video stream and encodes one audio stream with FFmpeg's `aac` into MP4, such as `-c:v copy -c:a aac`, runs natively in a build with the `transcode` feature. The streams are selected as in any other command, mapped or automatic, and can come from different MP4 or MOV inputs.

The video can also be encoded with libx264, as in `-i video.mp4 -i audio.mp4 -map 0:v -map 1:a out.mp4`. When both streams come from the first input, the ordinary encode writes them ([transcode.md](transcode.md)). Any other choice of one video and one audio stream takes the path below.

## How it is written

The audio is decoded and encoded as in an audio-only encode ([transcode.md](transcode.md), "Audio-only output"), with its delay from the start of its own input. The encoded track is then read as one more MP4 input: its boxes are made in memory, and its packets stay in the encoder's spool file, so nothing is copied twice. The several-input copy writes both streams.

The output keeps the first input's movie timescale when that holds the start and end of the audio exactly. Otherwise it takes the least common multiple of that and the audio's sample rate, so that the edit list starts and ends the audio at its own samples, however coarse the first input's clock is.

The video therefore keeps what a plain `-c copy` keeps: packets, times, edit list, rotation, language and timecode, with the movie's tags from the first input, the name, handler name and language of the encoded audio's source, and the packet order of the pinned FFmpeg. Replacing the source's audio track instead would need an audio track in the video's file, and that writer has neither FFmpeg's packet order nor a moved origin.

Tags that measure the source are false once its sound is encoded again, so the output has none of `iTunSMPB`, `BPS`, `DURATION`, `NUMBER_OF_FRAMES`, `NUMBER_OF_BYTES` and the `_STATISTICS_` tags, with or without a language (`RemuxInputsOptions::encoded_sound`). The copied video's own track loses only `iTunSMPB`, which can describe nothing but sound. FFmpeg writes none of them to MP4.

A first input whose tags take more than 16 MiB leaves none of them in the output, as in a plain copy. The command then prints a warning, as it does for an audio name that is too long to be read back.

The video copy is checked before the audio is encoded, so a file the copy refuses costs no encode.

An encoded video is first written to a temporary file next to the output, by the encode of its input alone with the command's video options. That encode decides what is accepted, so a video it refuses is refused here too. The temporary file then takes the place of the copied video's input and is removed when the command ends. It needs space for one more copy of the encoded video. An encode into the output itself would avoid that, but it would need a second writer that joins an encoded video with another input's audio.

The movie clock of the output starts from the least common multiple of the clocks of the first input and the video's file, because every input's clock must divide the output's. The encode keeps its input's clock, so this multiple is checked against 2^31 - 1 before anything is encoded, and the multiple that the encoded audio needs before the video is encoded.

The temporary file keeps the durations its encode declares. When an edit of the source ends in the middle of a frame, the output's edit ends there too, as in the encode of that input alone.

## What stays on the fallback

- Containers other than MP4 and MOV on either side, and a fragmented first input or video source. Audio from a later fragmented input is encoded.
- More than one video or audio stream, cover pictures and subtitles in any input.
- Seeking and trimming, an output frame limit, and video encoder options while the video is copied.
- An encoded video that the encode of its input alone refuses, such as one that starts later than its input without `-fps_mode passthrough`, and one whose input has a timecode.
- Audio with another disposition or with a handler name of 256 bytes or more, which the reader may have cut; audio the AAC encode does not take ([transcode.md](transcode.md)).
- A command whose output would need a movie timescale above 2^31 - 1, which FFmpeg reads as negative. Audio that starts or ends between two ticks of the first input's timescale raises it to the least common multiple with the audio's sample rate. A copied video that is moved to start at 0, or that starts later than its input, can raise it again to a multiple of its media timescale. The final value is checked before the output is written. A smaller timescale might hold every time, but is not looked for. Plain copies have the limit only when the movie timescales of their inputs differ.
- A source found damaged while its audio is decoded or its video is read, and a stream on which its encoder fails, because FFmpeg may still convert them. The destination is unchanged until then. Damage that stops the first read of a file ends the command with exit status 1, as for every other command, and a damaged audio packet inside a readable file is concealed ([audio-decode.md](audio-decode.md)).

## `-strict -2`

The option after the inputs changes the copy of an H.264 stream only when the file has a stereo, spherical or Dolby Vision configuration, which the pinned FFmpeg then writes to the output. The command is native when no `st3d`, `sv3d`, `uuid`, `vexu`, `hfov`, `cmov`, `dvcC`, `dvvC`, `dvwC`, `hvcE` or `avcE` stands anywhere outside the video file's media data, and at most 16 MiB does. This refuses some files FFmpeg copies unchanged. Frame packing messages inside the stream do not matter, because the packets are copied. Copied video of other codecs stays on the fallback with this option.

## Differences from FFmpeg

There are none beyond those of the two parts. An encoded video differs as when its input is encoded alone ([transcode.md](transcode.md)): x264 gets other options, and `-fps_mode passthrough` keeps the frames' own times. A plain copy keeps the source's media timescale and names handlers by their type. An audio-only encode keeps the source's presentation: late audio starts at its own time, where FFmpeg's starts earlier by the encoder's delay, and Opus sources and audio edited inside a packet are encoded from the samples the source presents.

## Strict-safe mode

The AAC encoder is an external FFmpeg program, which strict-safe mode forbids. The command then exits with status 4 and empty stdout, preserves an absent or existing destination and leaves neighboring files unchanged.

Input options that CoreAV does not take, such as `-threads:a 1`, keep the whole command on the fallback, which replays the original arguments and returns the child's exit status, stdout and output bytes.

## Verification

- `ffmpeg_copied_video.rs` compares complete listings with the pinned FFmpeg 9.0.2: one and several inputs, automatic selection and explicit maps in both orders, late video, streams that both start late, a timecode, tags, bit rates and faststart. For encoded video it leaves out the parameter sets and the first packet's bytes, where x264 names its options, and with `-b:v` it compares the video with the encode of its input alone.
- `ffmpeg_strict.rs` runs FFmpeg with and without `-strict -2` on copies: where its output changes, CoreAV must refuse; where CoreAV is native, both outputs must stay the same.
- The first target also covers the late-audio start with movie timescales from 1 to 1000, each step that raises the output's movie timescale on both sides of its limit, damaged audio that reaches the fallback, copies of inputs with unequal movie timescales, every refusal above that a generated file can show, strict-safe mode and an output that names an input.
- `copied_video_aac_encoding_preserves_destinations_and_exact_fallback` covers strict-safe mode with a program that records any call, and the exact fallback.
