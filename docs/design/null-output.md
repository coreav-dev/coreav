# `-f null` in `coreav ffmpeg`

`coreav ffmpeg -i in.mp4 -f null -` decodes the video and the audio and writes nothing. It is the usual check of whether a file is whole, most often with `-xerror`, which makes FFmpeg stop at the first error. The answer is the exit code and what stands on the standard error output.

## Only success is native

An input that decodes without a fault ends with exit code 0 and no output, as in the pinned FFmpeg 9.0.2. Everything else goes to FFmpeg as a whole: its messages and its exit code are the result that the user asked for, and nothing has been written before. With the fallback off, the command ends with exit code 4.

So the check must be at least as strict as FFmpeg's. A file that FFmpeg ends with an error must never pass here. The opposite costs only time: FFmpeg then decodes the file again and may find nothing.

## What is decoded natively

| Property | Native | Left to FFmpeg |
|---|---|---|
| Input | One regular MP4 or MOV file | Other containers, pipes, several inputs |
| Streams | H.264 that CoreAV decodes, and AAC-LC | Other codecs, 10-bit H.264, 4:2:2 and 4:4:4 |
| Selection | All video and audio streams | A selection that leaves one out: FFmpeg reads the start of those too, and may fail there |
| Options | `-map`, `-threads`, `-xerror`, `-y`, `-n`, `-v` | Filters, seeks, limits, rates, codecs, `-re` |

The output name is not used, and no file of that name is made. `-xerror` is native only with `-f null`. Without it, FFmpeg goes on after an error and may still end with 0, but it prints a message, so such an input is left to it as well.

## What counts as a fault

The decoders and readers of CoreAV go on after much damage, as FFmpeg does without `-xerror`. For this command they are told not to:

- **H.264** (`NativeOptions::strict` of `coreav-backend-h264`): every warning of the decoder is an error. Four are there for this. `Warning::MissingMacroblocks` says that the slices of a picture leave out macroblocks. `Warning::IntraPrediction` says that an intra macroblock predicts from samples that are not available (ITU-T H.264, 8.3.1.2, 8.3.2.2, 8.3.3 and 8.3.4). `Warning::SliceEnd` says that the last macroblock of a slice does not end where the slice's data does (clause 7.3.2.11), which most damage in slice data leads to. With CABAC any bit of the last byte is accepted, because x264 leaves other bits after the stop bit. `Warning::UsabilityInformation` says that the usability information of a sequence parameter set does not follow its syntax (Annex E). An empty NAL unit and a configuration record of another version than 1 are errors too.
- **AAC** (`Options::strict` of `coreav-audio`): a packet with whole bytes after its last element is damaged. Damage often makes the decoder find the end of a frame too early, and nothing else shows it. A TNS filter of a higher order than AAC-LC allows (ISO/IEC 14496-3, Table 4.156) is damage too. Other commands apply the highest allowed order.
- **The index** (`null.rs`, `index`): the sample tables of every track must count the same samples and chunks, the first chunk is 1, and the media header has a known version (ISO/IEC 14496-12, 8.4.2, 8.6.1.2, 8.7.3 to 8.7.5). The reader uses what it can of tables that disagree.
- Every packet gives one picture, the pictures come in the order of their times, and no stream is empty.

None of this changes other commands: they decode the same files as before.

## Known difference

FFmpeg prints a message for some inputs and still ends with 0. In some of these, nothing is wrong that is checked here, and the native command prints nothing: a reference picture that is marked unused but is not there, direct prediction from a picture that is no longer kept, a clock of zero in the parameter sets, an SEI message that is cut, and times that the null muxer finds out of order. The exit code is the same.
