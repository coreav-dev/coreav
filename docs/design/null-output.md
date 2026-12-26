# `-f null` in `coreav ffmpeg`

`coreav ffmpeg -i in.mp4 -f null -` decodes the video and the audio and writes nothing. It is the usual check of whether a file is whole, most often with `-xerror`, which makes FFmpeg stop at the first error. The answer is the exit code and what stands on the standard error output.

## Only success is native

An input that decodes without a fault ends with exit code 0, as in the pinned FFmpeg 9.0.2. Nothing is printed, at any log level, as in the other native commands. FFmpeg prints nothing either with `-v error`. From `-v info` on, its default, it lists the streams and ends with the count of frames, which `coreav ffmpeg` leaves out. A script that reads these can ask for them with `-stats` or `-progress`, and FFmpeg then runs. Everything else goes to FFmpeg as a whole: its messages and its exit code are the result that the user asked for, and nothing has been written before. With the fallback off, the command ends with exit code 4.

So the check must be at least as strict as FFmpeg's. A file that FFmpeg ends with an error must never pass here. The opposite costs only time: FFmpeg then decodes the file again and may find nothing.

## What is decoded natively

| Property | Native | Left to FFmpeg |
|---|---|---|
| Input | One regular MP4 or MOV file | Other containers, pipes, several inputs |
| Streams | H.264 that CoreAV decodes, and AAC-LC | Other codecs, 10-bit H.264, 4:2:2 and 4:4:4 |
| Selection | All video and audio streams | A selection that leaves one out: FFmpeg reads the start of those too, and may fail there |
| Options | `-map`, `-threads` up to 64, `-xerror`, `-y` or `-n`, `-v`, `-hide_banner`, `-nostdin`, each before the output's name | Every other option or value, `-stats` and `-progress` among them, options after the output, and several outputs |

`args::null` takes a command only when every part of it is in this table. Any other command is parsed as if neither `-f null` nor `-xerror` were known, so it is refused, or named as a usage error, as before. A new option is thus left to FFmpeg until it is added here. FFmpeg cannot start very many threads, and how many depends on the machine, so the limit is far below that.

The output name is not used, and no file of that name is made. `-xerror` is native only with `-f null`. Without it, FFmpeg goes on after an error and may still end with 0, but it prints a message, so such an input is left to it as well.

## What counts as a fault

The rule is not a list of faults. A file ends natively only if everything in it is a structure that is known here, in its place, with values that the specifications allow. Damage can turn any structure into another, so whatever is left over, unknown or merely unusual goes to FFmpeg.

- **Boxes** (`null/structure.rs`): every box of the file has to be one that common writers put in that place, as often as ISO/IEC 14496-12, 14496-14 and 14496-15 allow it there. Versions, flags, lengths and entry counts are checked, and so is every reference: track numbers, sample descriptions, data references, groups, segments and fragments. The sample tables of a track have to count the same samples and chunks. The reader of other commands takes what it can use of such a file.
- **H.264 headers** (`HeaderCheck` in `coreav-h264`): the configuration record, parameter sets, SEI messages and slice headers have to follow their syntax to the last bit and hold values in the ranges of ITU-T H.264. The check follows the marking of reference frames (clause 8.2.5) to know whether an operation names a frame that is there. It refuses rare but valid streams too: field pictures, several sequence parameter sets, gaps in `frame_num`, rare NAL units and SEI messages, and a stream that starts with another picture than an IDR picture.
- **H.264 slice data** (`NativeOptions::strict` in `coreav-backend-h264`): every warning of the decoder is an error. `Warning::MissingMacroblocks` says that the slices of a picture leave out macroblocks. `Warning::IntraPrediction` says that an intra macroblock predicts from samples that are not available (clauses 8.3.1.2, 8.3.2.2, 8.3.3 and 8.3.4). `Warning::SliceEnd` says that the last macroblock of a slice does not end where the slice's data does (clause 7.3.2.11), which most damage in slice data leads to. With CABAC any bit of the last byte is accepted, because x264 leaves other bits after the stop bit.
- **AAC** (`Config::is_plain` and `Frame::irregular` in `coreav-aac`): the configuration is plain AAC-LC with a rate from the table and frames of 1,024 samples. FFmpeg fails for a rate that is written out, although ISO/IEC 14496-3 allows it. A packet holds the elements of its configuration, in their order and with their tags, and besides them only data and padding. Bytes after the last element are a fault, because damage often makes the decoder find the end of a frame too early, and so is a TNS filter of a higher order than AAC-LC allows (Table 4.156).
- Every packet gives one picture, the pictures come in the order of their times, and no stream is empty.

A new kind of box, NAL unit or element is thus left to FFmpeg until it is added here. None of this changes other commands: they decode the same files as before.

## Known difference

FFmpeg prints a message for some inputs and still ends with 0. In some of these, nothing is wrong that is checked here, and the native command prints nothing: a reference list that is longer than the frames that are there, direct prediction from a picture that is no longer kept, and times that the null muxer finds out of order. The exit code is the same.
