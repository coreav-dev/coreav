# `-f null` in `coreav ffmpeg`

`coreav ffmpeg -i in.mp4 -f null -` decodes the video and the audio and writes nothing. It is the usual check of whether a file is whole, most often with `-xerror`, which makes FFmpeg stop at the first error. The answer is the exit code and what stands on the standard error output.

## Only success is native

An input that decodes without a fault ends with exit code 0, as in the pinned FFmpeg 9.0.2. Nothing is printed, at any log level, as in the other native commands. FFmpeg prints nothing either with `-v error`. From `-v info` on, its default, it lists the streams and ends with the count of frames, which `coreav ffmpeg` leaves out. A script that reads these can ask for them with `-stats` or `-progress`, and FFmpeg then runs. A decode that gives nothing for an hour ends with exit code 1. Everything else goes to FFmpeg as a whole: its messages and its exit code are the result that the user asked for, and nothing has been written before. With the fallback off, the command ends with exit code 4.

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

- **Boxes** (`null/structure.rs`): every box of the file has to be one that common writers put in that place, in their order, as often as ISO/IEC 14496-12, 14496-14 and 14496-15 allow it there. Every field is read, or listed under [Every field](#every-field) with the reason why its value cannot matter. The sample tables of a track have to count the same samples and chunks. A file in fragments is left to FFmpeg as a whole: its `moof` boxes are a second index with fields of their own. The reader of other commands takes what it can use of such files.
- **H.264 headers** (`HeaderCheck` in `coreav-h264`): the configuration record, parameter sets, SEI messages and slice headers have to follow their syntax to the last bit and hold values in the ranges of ITU-T H.264, and the parameter sets have to keep to their profile. The check follows the marking of reference frames (clause 8.2.5) to know whether an operation names a frame that is there. It refuses rare but valid streams too: field pictures, several sequence parameter sets, gaps in `frame_num`, rare NAL units and SEI messages, and a stream that starts with another picture than an IDR picture.
- **H.264 slice data** (`NativeOptions::strict` in `coreav-backend-h264`): every warning of the decoder is an error. `Warning::MissingMacroblocks` says that the slices of a picture leave out macroblocks. `Warning::IntraPrediction` says that an intra macroblock predicts from samples that are not available (clauses 8.3.1.2, 8.3.2.2, 8.3.3 and 8.3.4). `Warning::SliceEnd` says that the last macroblock of a slice does not end where the slice's data does (clause 7.3.2.11), which most damage in slice data leads to. With CABAC any bit of the last byte is accepted, because x264 leaves other bits after the stop bit.
- **AAC** (`Config::is_plain` and `Frame::irregular` in `coreav-aac`): the configuration is plain AAC-LC with a rate and a channel configuration from their tables and frames of 1,024 samples. Its channel count is the one that counts: Apple's encoder leaves the default of 2 (ISO/IEC 14496-12 12.2.3) in the sample entry of a mono stream, and FFmpeg decodes it as mono without a message. HE-AAC looks the same there when only its packets signal it, and stays with FFmpeg because of those packets. FFmpeg fails for a rate that is written out and for some program configurations, although ISO/IEC 14496-3 allows both. A packet holds the elements of its configuration, in their order and with their tags, and besides them only data and padding. Bytes after the last element are a fault, because damage often makes the decoder find the end of a frame too early, and so is a TNS filter of a higher order than AAC-LC allows (Table 4.156).
- Every packet gives one picture, the pictures come in the order of their times, and no stream is empty.

A new kind of box, NAL unit or element is thus left to FFmpeg until it is added here. None of this changes other commands: they decode the same files as before.

## Every field

"Any" means that the field is not read, because no value of it changes whether the streams decode.

### Boxes

A version is 0, or 1 with times of 64 bits where the box has them. Flags, reserved fields and fields with a fixed value in the specification have to hold that value. Times are at most 2^48 units, and time scales are 1 to 2^31 - 1, because FFmpeg takes a larger one for a negative number. A count has to fit the length of its box exactly. No box may be left over, apart from `free`, and a QuickTime container may end with four zeros.

| Box | Place and count | Checked | Any |
|---|---|---|---|
| `ftyp` | first | the major brand is one of 16 of MP4, QuickTime, 3GPP and Flash, whole brands | minor version, and the compatible brands: they only repeat what the major one says |
| `mdat`, `free`, `skip`, `wide` | after `ftyp`, at least one `mdat` | length | the content of `free`, `skip` and `wide`. What an `mdat` holds is decoded |
| `moov` | one | `mvhd`, `trak`..., `udta` in this order | |
| `mvhd` | one | time scale, duration, rate 1.0, volume 1.0, matrix | dates, the position in the matrix, the number of the next track: used only to edit the file |
| `trak` | at least one | `tkhd`, `edts`, `mdia`, `udta` in this order, and `tapt` before `edts` or after `mdia` | |
| `tkhd` | one | enabled, a track number that no other track has, duration, layer 0, volume 0 or 1.0, matrix | dates, the alternate group, the position in the matrix, and the size: they only say how to show or choose a track |
| `clef`, `prof`, `enof` in `tapt` | one each | length | the size, as in `tkhd` |
| `elst` in `edts` | at most one | at least one row, duration, start of -1 or at least 0, rate 1.0 | |
| `mdhd` | one | time scale, duration, language of 15 bits | dates, and which language it is |
| `hdlr` | one in `mdia`, one in `minf` of QuickTime, one in `meta` | component type, handler type, manufacturer, flags | the mask of the flags, which is reserved, and the name: text |
| `vmhd`, `smhd` | one | copy or QuickTime's dither with its fixed colour, balance 0 | |
| `dref` in `dinf` | one | one `url ` or `alis` that names this file | |
| `stsd` | first in `stbl` | one entry, `avc1` or `avc3` for video and `mp4a` for sound | |
| `avc1`, `avc3` | | data reference 1, sides of 1 to 8,192, 72 dpi, one frame per sample, depth 24 without a palette | the vendor and the two qualities, and the text of the name: descriptions of the encoder. The size that counts is in the parameter sets |
| `avcC` | one in `avc1` | see H.264 below | |
| `btrt` | at most one | length | the buffer size and two bit rates: hints for a player |
| `colr` | at most one | `nclx` or `nclc`, with primaries, transfer and matrix that common writers use, and the reserved bits | |
| `pasp` | at most one | both terms 1 to 65,535 | |
| `fiel`, `chrm` | at most one | one progressive field, chroma position 0 | |
| `uuid` in `avc1` | at most one | all 20 bytes: the mark for iPods that FFmpeg writes to `.m4v` | |
| `mp4a` | | version 0 or 1, 1 to 8 channels, 16 bits, compression 0 or -2, 1,024 samples in a packet, the other three sizes of version 1 below 65,536 | the rate: the one that counts is in the configuration |
| `wave` | one in `mp4a` of version 1 | `frma` of `mp4a`, `mp4a` of 0, `esds`, the empty end box | |
| `chan`, `sbtd` | at most one | mono or stereo without a map, `I16` | |
| `esds` | one | the four descriptors and their lengths, no other stream named, MPEG-4 audio, an audio stream, the fixed `SLConfigDescriptor`, and the configuration below | the stream's number and priority, buffer size and bit rates: hints for a multiplexer |
| `stts` | one | counts of at least 1 that add up to the samples, durations below 2^31 | |
| `ctts` | at most one | counts as in `stts` | the shifts: the times that result have to put the decoded pictures in order |
| `cslg` | at most one | length | the bounds of the shifts, which are read themselves |
| `stss` | at most one | numbers that rise, up to the last sample | |
| `sdtp` | at most one | a byte for each sample | which samples depend on each other: a hint for skipping |
| `stsc` | one | runs from chunk 1 that rise and add up to the samples, description 1 | |
| `stsz` | one | at least one sample | the sizes: every sample is read and has to decode to its last byte |
| `stco`, `co64` | one of them | | the offsets, as the sizes |
| `sgpd`, `sbgp` | both or neither | type `roll`, groups that exist, no more samples than there are | the distance: how early to start after a seek |
| `udta` | at most one in `moov` and in each `trak` | `meta`, `name`, or QuickTime's strings with their lengths | the text and its language |
| `meta` | | `hdlr` of `mdir`, then `ilst` | |
| `ilst` | one | 16 names of items, `----` and those that start with 0xa9, one `data` each, type 0, 1 or 21 as the item needs, and the length of numbers | the text or number |
| `mean`, `name` | one each in `----` | version and flags | the text |

### H.264

Every header has to end with its stop bit, in its last byte. The ranges are those of the clause in the left column.

| Header | Checked | Any |
|---|---|---|
| Configuration record (ISO/IEC 14496-15 5.3.3.1) | version, reserved bits, NAL unit lengths of 1, 2 or 4 bytes, one sequence parameter set and at least one picture parameter set, profile, constraints and level as in the former, and the end for High profiles, if it is there | |
| NAL unit (7.4.1) | `forbidden_zero_bit`, types 1, 5, 6, 7, 8 and 9, `nal_ref_idc` that is 0 or not as the type needs, no start code inside, parameter sets and SEI messages before the slices | the size of a `nal_ref_idc` that is not 0: only that matters |
| Sequence parameter set (7.4.2.1.1) | `profile_idc` 66, 77, 100, 110, 122 or 244, the two reserved bits, a level of Table A-1, one number for the whole stream, chroma format, bit depths, scaling lists, both `log2` lengths, order count type and offsets, up to 16 reference frames, size, cropping within the picture, frames alone in Baseline | the constraint flags, which promise that other decoders can take the stream. Every other flag selects syntax or a tool, and the decoder follows it |
| VUI (E.2.1) | aspect ratio, video format, colour description, chroma position, time scale and tick above 0, HRD with 1 to 32 buffers and rates that rise, the limits of the last part, reordering not above buffering, buffering between the reference frames and the level's limit | the two terms of a written aspect ratio, overscan, range, fixed rate, low delay, the sizes and delays of the HRD: for display and transport |
| Picture parameter set (7.4.2.2) | number, a sequence parameter set that is there, one slice group, no redundant pictures, up to 32 references, weighting type, QP, QS and chroma offsets, scaling lists. No CABAC or weighting in Baseline, and nothing after `redundant_pic_cnt_present_flag` in Baseline and Main | |
| SEI (D.2) | types 0, 1, 5 and 6 with their lengths, the set they name, delays above 0, picture structure, clock values, recovery count | the content of user data, the other delays and recovery flags: the decoder does not use them |
| Access unit delimiter (7.4.2.4) | length | `primary_pic_type`: all eight values are allowed |
| Slice header (7.4.3) | first macroblock in the picture and rising, type I, P or B and no B in Baseline, a picture parameter set that is there, frames alone, `frame_num` without a gap and 0 in an IDR picture, `idr_pic_id`, up to 16 references, list changes in range, weights, CABAC start and alignment, QP, deblocking, marking of pictures that are there (8.2.5). All slices of a picture agree | order counts: the decoded pictures have to be in the order of their times. `no_output_of_prior_pics_flag`: about display |

### AAC

| Element | Checked | Any |
|---|---|---|
| `AudioSpecificConfig` (ISO/IEC 14496-3 1.6.2.1) | object type 2, a rate from the table, channel configurations 1 to 7, the three flags 0, no extension but the one that says that there is no SBR, zeros to the end | |

A packet is decoded as a whole, by the rules above.

## Known difference

FFmpeg prints a message for some inputs and still ends with 0. In some of these, nothing is wrong that is checked here, and the native command prints nothing: a reference list that is longer than the frames that are there, direct prediction from a picture that is no longer kept, times that the null muxer finds out of order, chunks of a QuickTime file that changed durations in `stts` leave unaligned (`error unaligned chunk`), an edit list that starts late in a file with open groups of pictures or extreme order counts (`mmco: unref short failure`), and marking operations that no known encoder writes (`illegal short term buffer state detected`). The exit code is the same.
