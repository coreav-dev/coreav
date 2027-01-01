# Full-file remux to MP4: faststart and MOV-to-MP4 normalization

Design note for `remux_mp4` and the `mux` module of
`crates/coreav-isobmff-write`, and the `coreav remux` command. Scope:
use case 7, which "moves the movie header to the front, rewrites a MOV as
MP4", and the stage 3 stream-copy
primitives. Written from ISO/IEC 14496-12 (boxes, sample tables, edit
lists, sample groups), ISO/IEC 14496-14 (MP4), ISO/IEC 14496-15 (AVC and
HEVC sample entries), the AV1 and VP codec ISO media file format bindings,
the Opus in ISOBMFF encapsulation, ISO/IEC 14496-3 (AAC), the FLAC in
ISOBMFF mapping (RFC 9639 10.3), Apple's ALAC magic cookie description,
ETSI TS 102 366 Annex F (AC-3 and E-AC-3) and the QuickTime
File Format (sound sample entry versions, Macintosh language codes). No
multimedia implementation source is read, with one exception: the layout
of the Apple Lossless packet header ("Apple Lossless packets from
Matroska", below). `ffmpeg`, `ffprobe` and MediaInfo are black-box
oracles only.

## What it does

`remux_mp4(source, limits, allowlist, options, out)` rewrites a whole
MP4/MOV/M4A/3GP file as an MP4 file by stream copy: every stream MP4 can
carry, every sample of it unchanged, and the movie box (`moov`) before the
media data (`mdat`), written front to back to any `std::io::Write`. It
returns a summary: the kept streams, the dropped streams with a reason, the
dropped boxes (path, offset, size, reason) and whether the source was
already `moov`-first. `coreav remux INPUT OUTPUT` runs it with the library
defaults and prints the summary as `coreav.remux/1`
([`schema/remux-v1.md`](../schema/remux-v1.md)). It writes the file as
the other writing commands do (`coreav_cli::output`): `OUTPUT` must not be
the input, nor exist unless `--force` is given, and a temporary file next
to it is renamed over it only on success, so a failure never leaves a
partial file or touches an existing one.

It is the shared full-file path: metadata sanitization builds on
`remux_mp4`, and the Matroska/WebM remux (and any other demuxer) on the
`mux` module below.

Ordinary ISO compatibility video copy opts into `RemuxOptions::interleave_packets`
when several streams are kept. It stores one sample per chunk and orders the
chunks by edited rational DTS, with output track order breaking ties. The same
schedule supplies header offsets and copied payloads; existing table limits
charge the extra chunks. Native remux, single-stream copy and other consumers
retain their existing layout. See [the packet-order plan](copy-packet-order.md).

`RemuxOptions::origin` is an explicit exception to timeline preservation for unfragmented sources. It subtracts a positive origin from the start of every kept stream, by shortening the empty edit in front of it or, without an edit list, by writing one, without removing samples or changing their stored clocks. A stream that starts before the origin refuses before output. The compatibility command uses this to start an ordinary copy at 0; the native remux, Python and WASM entry points leave it unset. See [the origin plan](copy-video-origin.md) for the exact edit mapping and bounds.

`RemuxOptions::rebuild_durations` independently opts single-source copy into sample-derived media durations and track durations computed from the validated edits or media. It ignores declared header overrides without changing packet clocks or sample selection. Simple edits must cover the complete presentation, except for a partial final AAC or Opus sample, and cannot extend beyond the sample end's ceiling in source movie ticks. An overlong AAC edit is shortened only when the complete end is exactly representable in that clock; other out-of-range endpoints refuse before output. Ordinary ISO compatibility copy enables this policy, and an origin also implies it; native remux and replacement defaults leave it disabled. See [the copied-header plan](copy-header-durations.md).

### Mapped streams from several MP4 inputs

`remux_mp4_inputs(inputs, streams, left_out_covers, limits, allowlist, out)`
copies each `InputStream { input, stream }` in the requested output order,
including repetitions. It accepts one to sixteen unfragmented sources whose
movie timescales divide input zero's, or the output's when
`RemuxInputsOptions::movie_timescale` names one. When the inputs' movie
timescales differ or the option is set, an output timescale above 2^31 - 1,
which FFmpeg reads as negative, is refused before output. Movie metadata comes from input zero and track
metadata follows each selected track. Replacements and sanitization remain
single-input operations.

`remux_mp4_inputs_with_options` accepts the same selection and cover offsets with `RemuxInputsOptions`. Its defaults preserve the original entry's bytes. Compatibility video copies with several contributing inputs opt into sample-derived duration admission and the shared packet scheduler together, as specified in [mapped packet order](mapped-copy-packet-order.md). Unsupported source edits still refuse before header output, and the existing aggregate budgets charge the additional one-sample chunks.

The existing two-pass listing and interleaved copy are shared with the
single-input remux. Sample-table, sample-work and retained-metadata budgets
cover all output tracks together. Each input has its own source handle and
64 KiB copy window, so an equal offset in two files never shares cached
bytes. Probing remains bounded per input, with at most sixteen inputs.

The summary's tracks have the same order as `streams` and retain their
input-local stream indexes. The caller supplies the corresponding input
identity through `streams`. Dropped-track and dropped-box diagnostics,
movie metadata and `source_moov_first` describe input zero only. This keeps
the existing single-input summary contract unchanged.

### Timecode tracks

`RemuxOptions::timecodes` and `RemuxInputsOptions::timecodes` add one QuickTime timecode track (`tmcd`) after the copied streams for each video they name. The default is none, so native `coreav remux` still drops the source's track and reports it. `coreav ffmpeg -c copy` names every copied video that `coreav ffprobe` gives a `timecode` tag. A video without one takes the timecode in the first input's format, which is there when a file has a timecode track no video refers to, the first of them.

As FFmpeg does, the writer makes a new track from the timecode's text and the video's average frame rate instead of copying the source's bytes:

- The sample entry counts the rate rounded to a whole number of frames per second, in the video's timescale, doubled until it is at least 10,000. The drop-frame flag is set for `HH:MM:SS;FF`.
- The one sample is the number of the first frame, big-endian. Drop-frame counting leaves out two numbers per 30 frames in every minute but each tenth. The sample is stored before all others and lasts as long as the video.
- The video's `tref` box names the track. The track is not enabled by default, starts at 0 wherever the source's track starts, and has a null media header (`nmhd`).

A text that is not a timecode, a rate that rounds to 0 or above 255 frames per second, and drop-frame counting at a rate that does not round to a multiple of 30 give no track, and the copy has no timecode. FFmpeg fails such a copy above 255 frames per second.

The timecode tracks count toward the writer's limits like any other track. When they do not fit beside the copied streams, or their durations do not fit their fields, all of them are left out and the copy has no timecode. For example, 512 copied videos with a timecode reach the default limit of 1,024 tracks, and 513 are copied without one. FFmpeg writes them all. The one sample lasts at most 2^32 - 1 ticks, 13 hours at 90,000 per second. FFmpeg fails a copy with a timecode past half of that.

The differences from FFmpeg:

- A video with its own timecode keeps it. FFmpeg replaces it with a timecode in the first input's format.
- A negative timecode is left out. FFmpeg writes it without its sign.
- The track's edit ends with the video's media. FFmpeg's ends later when the video's frames are reordered: after 1.04 s for one second at 25 frames per second.
- Text in the file's own metadata that is not exactly a timecode, such as `01:00:00.00`, a minute 60 or trailing characters, gives no track. FFmpeg reads a timecode from it.
- `coreav ffprobe` does not read the timecode of a fragmented file, so its copy has none.

The registered packet-copy oracle counts the track as a stream too many and stays as it is. Current writer CI requires the track to equal the pinned FFmpeg's and judges the rest of the copy as before (`tools/compat-corpus/timecode_copy_ci.py`).

### Chapter tracks

`RemuxOptions::chapters`, those of `RemuxInputsOptions` and `MatroskaRemuxOptions`, and the `chapters` of `extract_audio_from`, `clip_mp4_range` and `clip_audio_mp4` add one QuickTime text track after the copied streams and before the timecode tracks. The default is none, so native `coreav remux`, `coreav clip` and `coreav extract-audio` still leave out the source's track. `coreav ffmpeg` passes the chapters that `coreav ffprobe` lists for the input, whatever form holds them: a chapter track, only a Nero list (`chpl`), or Matroska chapters. Encodes into MP4 and M4A add the same track (`TranscodeOptions::chapters`, `EncodedAudio::write_mp4`).

A Nero list has no end times, and many players read only one of the two forms. A copy of a whole MP4 or MOV file keeps the source's list as it is stored. In every other output, and in a copy whose first input starts late or is not the one with the chapters, that list would be missing or state other times, so `Chapters::nero_list` writes a new one from the same chapters: at most 255, with their starts in units of 100 ns and at most 255 bytes of each title. It also names chapters without a title, which the track leaves out.

With several inputs, the chapters are those of the first input that has any, also when no stream of it is selected. `-map 0` selects the chapter track itself. The copy or encode then has one new track instead of the old one, provided another stream is selected, the source has one chapter track, and no limit cuts the source's chapters.

A cut keeps the chapters that lie at least partly in it or touch it. Their times count from where the cut starts, and they end at the latest at the requested end. Without one, the last chapter keeps its end, also past the media, as in FFmpeg.

As FFmpeg does, the writer makes a new track from the times and titles instead of copying the source's bytes:

- Each chapter with a title, even an empty one, is one sample of the QuickTime File Format's text media: a 16-bit length, the title in UTF-8, and an `encd` box that states UTF-8. A title is cut to 65,535 bytes, between two characters. The samples are stored before all others.
- A sample lasts until the next one starts, so the track has no gaps. The first chapter starts at 0, and the time between two chapters belongs to the earlier one. Chapters from 0.3 to 0.9 s and from 1.2 s come out as 0 to 1.2 s and from 1.2 s. The last one ends where it ends in the source.
- The `tref` box of every copied stream names the track (`chap`). The track is not enabled and starts at 0.

The clock is the one that FFmpeg gives the track: the least common multiple of the copied streams' clocks in the source, and 1,000 ticks per second where that is less or is 2^31 - 1 or more. So times round as in FFmpeg's copy, and a further copy by FFmpeg keeps its own clock. A track with another clock, such as 1,000,000, raises it, and chapters of some minutes then overflow there. Our clock is halved until the longest chapter lasts less than 2^31 ticks, because FFmpeg copies no longer sample.

The track counts toward the writer's limits like any other. When it does not fit beside the copied streams, or a time does not fit its field, it is left out and the copy succeeds without it. `coreav ffprobe` reads at most 10,000 chapters and 4 MiB of titles from a chapter track. A copy of a longer track has no chapters, unless the source also has a Nero list. Then the track keeps the first 10,000, and chapters past 4 MiB of titles keep the title of the Nero list. An output that lacks some of them, or the end of a title, for this reason prints a warning, where FFmpeg would write them (`missing_chapters`): in MP4, M4A, MP3, Ogg, WebM and Matroska, copied or encoded, but not in a join, segments, HLS or MPEG-TS. The times of chapters over the limits are not kept, so a cut prints it also when none of them is in the cut. Where only some would be lost, a copy that selects the chapter track, has several inputs or starts late goes to FFmpeg instead, and so does an encode. When there is room for only one of them, the chapter track is kept and the timecode tracks are left out.

The differences from FFmpeg:

- FFmpeg does not halve its clock. Beside video at 12,800 and audio at 44,100 ticks per second it is 5,644,800, and a chapter of more than 380 s overflows it. FFmpeg's copy then has the Nero list but no readable track.
- FFmpeg also counts the clock of a cover picture that is copied, 90,000. Beside audio at 44,100 its clock is then 4,410,000 and ours 44,100.
- A title over 65,535 bytes is cut at another place. FFmpeg adds a character to the end of a UTF-16 title.
- The language is undetermined. FFmpeg leaves the field at 0, which readers take for English.
- FFmpeg writes a Nero list also where the source of a whole copy has none. With `-map_metadata -1` an M4A copy has no chapters at all, where FFmpeg keeps a Nero list without titles. An encode writes that list.
- With `-map 0` FFmpeg can add a data track named `gpmd` for a chapter track it maps, which repeats titles from that track, often all but the first. Its tag is not that of its content. The copy has what FFmpeg writes with `-map 0 -dn`. A second chapter track, such as one in another language or in another input, would lose its titles that way, so a command that maps one goes to FFmpeg, and so does one that maps the same track twice.
- With `-map 0`, FFmpeg's encode counts the clock of the source's chapter track too, so its new track can have a finer clock.
- A cut with `-ss` starts at the keyframe before, and its chapters count from there, so that each stays with its pictures. In FFmpeg's cut they count from the requested time.
- With `-t` before `-i`, FFmpeg's chapters go on past the end of the streams. Here they end with them.
- When every chapter starts and ends at 0, an MP4 or M4A copy of a source with only a chapter track has no chapters, as `coreav ffprobe` lists none. With a Nero list beside the track, the last chapter lasts until the end of the file in both. FFmpeg's MP4 and M4A copies keep the first one with a length of 0.
- When the audio of an M4A copy starts after the last chapter has ended, the Nero list keeps that chapter, because the list does not state its end. FFmpeg writes none.
- A single chapter that only a Nero list holds and that starts late ends with the file. FFmpeg ends it earlier by its start.

The registered packet-copy oracle counts the track as a stream too many and stays as it is. Current writer CI requires the track to equal the pinned FFmpeg's and judges the rest of the copy as before (`tools/compat-corpus/chapter_copy_ci.py`).

## The shared writer (`mux`)

`Muxer` writes an MP4 file whose samples are copied from elsewhere, in two
passes, and reads nothing itself:

1. `add_track(TrackHeader)` per track (media kind and track header fields,
   timescale, language, creation times, edit list, sample entry, extra
   boxes), then `push_sample(track, Sample)` for every sample in decode
   order (size, duration, sync flag, composition offset). Only the output
   sample tables are kept, in serialized form, all tracks together charged
   against `Limits::max_table_bytes`.
2. `write_head(out)` writes `ftyp`, `moov` and the `mdat` header. Then
   `for_each_chunk(|track, samples| ...)` names, chunk by chunk, which
   track's next samples to copy, in `mdat` order; the caller lists that
   track's samples again and copies them, for example through one
   `CopyWindow` (64 KiB). `sample_size` checks the second listing against
   the first.

`visual_sample_entry` and `audio_sample_entry` build ISO sample entries
from a codec configuration and child boxes. `set_edits`,
`set_media_duration`, `set_duration`, `set_boxes`, `set_movie_timescale`
and `set_file_type` let a caller settle what depends on the samples
(edits, durations, brands) once they are known, and `pop_track` gives up on
the last track added; the timescale and the sample entry are fixed when a
track is added, and nothing changes once the head is written.

The copy pass lists each track's samples again, in decode order, one
track at a time as `for_each_chunk` asks for them. A demuxer can drive the
muxer if it can list one track's samples on its own, as MP4 sample tables
and fragments can; for a container that interleaves tracks in clusters
(Matroska), that is one listing per track over the cluster headers, or a
layout that follows the push order instead, which this module does not
offer yet.

This is the layer the clip writer and the audio extractor already used
internally, generalized from two tracks to any number
and from computed edits to edit lists as stored; their outputs are
unchanged byte for byte (checked on every fixture).

## Streams

- **Kept:** H.264 (`avc1`, `avc3`), HEVC (`hvc1`, `hev1`), AV1 (`av01`) and
  VP9 (`vp09`) video; AAC and MP3 (`mp4a` with `esds`), Opus (`Opus`
  with `dOps`), FLAC (`fLaC` with `dfLa`), Apple Lossless (`alac` with
  its `alac` cookie box), AC-3 (`ac-3` with `dac3`) and E-AC-3 (`ec-3`
  with `dec3`) audio: the allowlisted codecs whose MP4 sample entries the
  cited bindings define ("Audio sample entries" below). Unlike a clip, a whole-file copy keeps every
  sample, so in-band parameter sets of `avc3`/`hev1` are copied too and
  those entries are kept.
- **Dropped and reported** (`unsupported`, with a reason): ProRes (its
  sample entries are defined for QuickTime only), PCM (MP4 carries PCM
  only as ISO/IEC 23003-5 `ipcm`/`fpcm`, a conversion of the sample
  description this remux does not do yet), timed text, timecode and data
  tracks, a stream with more than one sample description, external data,
  invalid tables, a media timescale of 0, no samples, a gap or overlap
  between fragment decode times, an AAC rate above 65,535 Hz (the version 0
  sound entry's limit), or a missing codec configuration. Streams outside
  the allowlist are reported as `codec_not_allowed`; `--streams` leaves the
  others out as `not_selected`.
- **Refused** (`invalid_structure`), never dropped: a stream whose coded
  data its codec's specification does not allow, so that no output
  carries it. That is an HEVC stream whose first sequence parameter set has
  a conformance window that leaves no picture (ITU-T H.265 7.4.3.2.1); a
  conforming decoder needs to decode only conforming bitstreams (C.5.1).
  The clip, split, join and HLS writers refuse it alike: `conforming` in
  `clip.rs` is the one check, which their video sample entry and this
  remux's stream plan call. The Matroska and WebM remux refuses it too,
  from the `CodecPrivate` record, and `--drop-unsupported` does not drop it. Dropping it would hand on a file that lost its
  picture without saying why it cannot be played.
- **Choice:** drop and report by default (the issue asks for it, and an
  upload pipeline usually wants the playable streams);
  `OnUnsupported::Fail` (`--fail-on-unsupported`) fails before writing
  instead, and a stream named in `RemuxOptions::streams` always fails when
  it cannot be copied. A file with nothing to copy fails with the first
  dropped stream's reason.
- Track IDs are renumbered from 1 in source order, as the summary maps
  them. Track references (`tref`) are not copied: they point at tracks by
  ID, usually at dropped ones (timecode, chapters, metadata); each is
  reported.

## Samples and timing

Every sample is copied with its size, decode duration, composition offset
(`ctts` version 1 when one is negative) and sync flag; output decode times
start at 0. The source's media timescales are kept, and its movie
timescale too, except for a fragmented source where a computed value would
round (below), so:

- **Edit lists are copied entry for entry as stored** (duration, media
  time, rate), including shapes outside CoreAV's presentation model (dwells,
  several media edits): a container rewrite keeps the
  presentation as the source defines it. Media times move with the first
  decode time, which is 0 except in some fragmented sources.
- The media and track header durations are the source's declared ones
  when the source has no fragments, also where they disagree with the
  sample durations or the edits, as in M4A extraction since its amendment
  (MediaInfo, for one, reports the track header's). Otherwise, and where the source
  declares 0, the media duration is the sum of the sample durations and
  the track duration the sum of the edits, or the media duration in movie
  ticks. The movie duration is the longest kept track (ISO/IEC 14496-12
  8.2.2, 8.3.2), so it no longer counts a dropped stream.
- **Fragmented sources** become one unfragmented file. Decode times must be
  contiguous within a stream (the output stores durations only); a gap
  drops the stream. Without an edit list, a first decode time above 0
  becomes an empty edit of that length, then a media edit from media time
  0 to where the frame presented last ends: the source presents every
  frame at its composition time, which with reordered frames runs past
  the decode durations' sum (a media edit of that sum left the last
  presented frame out); a last edit of duration 0, which in
  a fragmented file lasts to the end of the media, ends where the frame
  presented last does too. These
  and the track durations are computed. Where one would round in the
  source's movie timescale, the movie timescale becomes the least common
  multiple of it and that stream's media timescale, when it fits 32 bits
  (the source's edits are scaled exactly); otherwise it is kept, so most
  files keep 32-bit headers. Rounded to a coarse movie timescale (often
  1,000 or 600), the computed values shifted presentation by up to half a
  tick, which the corpus found (ffmpeg trimmed a last frame to a rounded
  edit; MediaInfo reported durations a millisecond off).
- **How long the frame presented last is shown** is an estimate for such an
  edit to the end of the fragments, where that frame is not the last one
  decoded. The samples state only how long after it the next one is decoded,
  which with reordered frames is the time between two earlier frames. The
  length always reaches past the start of the frame. Beyond it counts the
  frame's own decode duration, or the last decoded sample's if its own is 0 or
  longer than that by more than a tick. For example, of 19 frames 100 ms apart
  one follows 1 ms after the frame before it, and the frame presented last has
  that 1 ms as its decode duration: the copy, like `ffmpeg`'s, states 1.801 s
  where the source's segment index says 1.900 s. The segment index is not read
  for this. This length gets its movie timescale after every other computed
  time, so that none of them loses its exact value to it, and is rounded up
  where it is still not exact. Every other edit, with or without fragments,
  ends as before at the latest composition time plus that frame's own duration.
- FFmpeg reads the movie timescale as a signed number and takes one above 31
  bits for 1, so every start and duration in the file for seconds. A timescale
  that a writer chose is therefore halved in the head when it is that large
  (`write_readable_head`), with each edit's end rounded up, less than a
  nanosecond later, and no edit shorter than one tick. Everything before that
  is computed in the exact timescale. A source's own timescale is kept, also
  where FFmpeg cannot read it.
- So that such a file can be copied again, an edit counts as ending with its
  media, and a delay as a whole number of samples, when it is up to one tick off
  in a movie timescale of 31 bits.

## Sample entries and per-sample boxes

- **Video:** rebuilt as an ISO visual sample entry with the source's coded
  width and height, compressor name and depth; QuickTime's version, revision,
  vendor and quality fields (reserved in ISO/IEC 14496-12) are written as
  zero. Every child box is copied as stored, in order: the codec
  configuration and whatever else describes the coded video (`pasp`,
  `colr`, `clap`, `btrt`, HDR and Dolby Vision boxes, field order). The
  sample entry is found whatever the order of the media box's children, as
  probe accepts it.
- **Audio:** rebuilt as an ISO version 0 sound entry (QuickTime version 1
  and 2 layouts have no place in MP4) with the codec configuration first,
  taken from QuickTime's `wave` wrapper when it is there, then the other
  children as stored, except QuickTime's channel layout `chan`, which MP4
  does not define (ISO/IEC 14496-12 has `chnl`): it is reported. MediaInfo
  reads `chan` inside an MP4 file differently from inside a MOV, and
  `ffmpeg` leaves it out of the MP4 files it writes (both observed as black
  boxes).
- **Per-sample information** that names samples by number, never by file
  offset (`sgpd`, `sbgp`, `sdtp`, `subs`, `cslg`, `stps`, `padb`, `stdp`,
  `stsh`), stays valid when every sample keeps its place, so it is copied
  as stored from an unfragmented source. A fragmented source carries more
  of it in its fragments, which the output does not, so there it is
  dropped and reported. Boxes with file offsets (`saiz`/`saio`) are dropped
  and reported.

## Audio sample entries

Every command that copies audio into MP4 (`coreav remux` from MP4/MOV and
from Matroska/WebM, `clip`, `split`, `join`, and `coreav ffmpeg` with
`-c copy` or `-f concat ... -c copy`) writes the same entries, in
`src/audio.rs`. None decodes the audio: copying AC-3 and E-AC-3 links no
AC-3 decoder, so these entries are in the default build.

| Codec | Entry | Configuration | From MP4/MOV | From Matroska |
|---|---|---|---|---|
| FLAC | `fLaC` | `dfLa`: version 0, then the metadata blocks | as stored | `CodecPrivate` (`fLaC`, then the blocks, RFC 9639 10.2) |
| Apple Lossless | `alac` | `alac`: version 0, then the magic cookie | as stored | `CodecPrivate`, the cookie (24 or 48 bytes, with or without a 12-byte atom header) |
| AC-3 | `ac-3` | `dac3` (F.4) | as stored | the first syncframe's `bsi()` |
| E-AC-3 | `ec-3` | `dec3` (F.6) | as stored | the first sample's substreams |

- **Sample entry fields.** `samplesize` is FLAC's bits per sample
  (`STREAMINFO`) or the cookie's `bitDepth`, else 16. The 16.16
  `samplerate` cannot hold more than 65,535 Hz; FLAC in ISOBMFF 3.3.1 has
  it hold the rate divided by the smallest power of two that fits (96 kHz
  is written 48,000), and Apple Lossless gets the same rule. The
  configuration keeps the real rate, and the media timescale is the real
  rate, so sample times are exact. Annex F has readers take AC-3's and
  E-AC-3's channels from `dac3`/`dec3`, whatever the entry says.
- **Samples.** One FLAC frame (FLAC in ISOBMFF 3.3.3), one Apple Lossless
  packet, one AC-3 syncframe, or one E-AC-3 sample: the syncframes that
  together deliver six blocks of every substream (F.2), 1,536 samples.
  From Matroska, a FLAC frame lasts its header's block size (RFC 9639
  9.1.1), an Apple Lossless packet the samples its header states, else the
  cookie's `frameLength` (below), an AC-3 or
  E-AC-3 frame 1,536 samples. The stream is dropped with a reason when its
  first frame is not one AC-3 syncframe of the size its header states, is
  not E-AC-3 syncframes of six audio blocks in all,
  holds independent substreams out of order (E.1.3.1.2), or is larger than
  288 KiB.
- **Apple Lossless packets from Matroska.** Apple's cookie description
  makes `frameLength` a packet's sample count only when the packet's
  header states no other, and a shorter packet states its own; Matroska's
  millisecond times cannot give the count. The header's layout is taken,
  under a maintainer-approved clean-room exception (2026-10-31) for the
  ALAC packet header layout only, from Apple's ALAC reference source,
  `codec/ALACDecoder.cpp` and `codec/ALACBitUtilities.h` of the
  macosforge/alac release (Apache-2.0): a 3-bit element tag (0 for one
  channel, 1 for a channel pair), a 4-bit instance tag, 12 bits of zeros,
  a flag for a stated count, a 2-bit shift other than 3, an escape bit,
  then, when flagged, the count in 32 bits. Nothing else of that source
  is used, and CoreAV's reader (`alac_samples` in `src/audio.rs`) is
  written from this description. Only a packet's first element header is
  read, so a packet must hold one element: mono is one single channel
  element and stereo one channel pair, and a stream of more than two
  channels is dropped with "Apple Lossless from Matroska with more than
  two channels: a packet's later channel elements are not read". A
  stated count is the packet's duration whatever the source's times say.
  A packet that does not start with the element its channels need, or
  states 0 samples or more than `frameLength`, drops the stream with "an
  Apple Lossless packet without a valid element header" rather than
  being given a guessed length.
- **`dac3` and `dec3` from the bitstream.** `fscod`, `bsid`, `bsmod`,
  `acmod` and `lfeon` come from the first frame's `bsi()` (4.4.2,
  E.1.3); `bit_rate_code` from `frmsizecod`; E-AC-3's `data_rate` is the
  first sample's size times 8 over its 1,536 samples, in kbit/s, and each
  independent substream lists its dependent substreams' channel locations
  (`chan_loc`, from `chanmap`).
- **Parts of a stream.** A clip, a split segment and a join hold part of
  a stream, or parts of several: `STREAMINFO`'s frame sizes, total samples
  and MD5 signature, and the cookie's `maxFrameBytes` and `avgBitRate`,
  describe the whole stream, so they are written as unknown (0, RFC 9639
  8.2 and the cookie description). A join compares inputs' configurations
  without these fields.
- **Sanitize** keeps `dfLa`'s `STREAMINFO` and drops its other blocks
  (Vorbis comments, pictures and application data carry text and images);
  no other configuration carries metadata.
- **Not taken:** HLS packages AAC only, and `extract-audio` copies AAC
  only; a `coreav ffmpeg` line that encodes video (`-c:v libx264`) still
  refuses to copy these codecs beside it.

## Metadata and other boxes

- Copied as stored: the movie's and each kept track's `udta` and `meta`
  boxes, so titles, iTunes tags, chapters lists and also location and
  device tags survive a normalization. Stripping them is the sanitizer's job
  (metadata sanitization builds on this path). Copied boxes count against
  `max_retained_bytes` (16 MiB by default) in total, not against the 1 MiB
  `max_box_bytes` that bounds what probe reads: cover art often exceeds a
  megabyte (found on the corpus). What every kept stream needs (its sample
  entry children, 48 bytes per edit list entry) is charged first and fails
  the remux when it does not fit; the optional boxes (track and movie
  `udta` and `meta`, per-sample boxes) then get what is left, and one that
  does not fit is left out and reported as `too_large`. For a box of the movie,
  `coreav ffmpeg` prints a warning if the source has tags of any name, also in
  cuts and segments (`metadata_too_large` in the summaries). A command prints
  each warning once for all its outputs, after they are in place.
- A movie's `udta` or `meta` box over 1 MiB is read without the values of
  its cover pictures (`Covers::reduce` in `covers.rs`), which are copied
  from the source while the movie box is written. So they neither add to the
  memory of a copy nor count against `max_retained_bytes`, and a large
  picture takes no tag with it. An output holds up to 16 MiB of such
  pictures; one past that is reported as `too_large`, with its item when no
  other picture remains there. A box that is too large without its pictures
  goes whole (`uncopied_metadata` in the summary). While the box is edited, a 16-byte marker
  stands for the `data` box of each picture. A box that has the markers'
  types itself is copied whole or not at all, as above.
- Cover pictures `RemuxOptions::left_out_covers` names are taken out of
  the movie's item lists (`moov/udta/meta/ilst`, `moov/meta/ilst`, or an
  `ilst` directly in `udta`): each is named by where its `data` box's
  value starts in the file, the offset `coreav_isobmff::metadata` reports.
  The `data` box is left out, and its item with it when no other `data`
  box remains; each is reported as `not_carried`, and every other byte of
  the copied box stays as stored. An offset that starts no `data` value
  of those lists fails before anything is written, as a stream that does
  not exist does. `coreav ffmpeg` leaves out the cover pictures a
  selection does not name (`compat-cli.md`, "Cover pictures");
  `coreav remux` and the library default leave out none.
- A `name` box of up to four bytes in a copied `udta` is filled with zeros to
  five where its text is UTF-8 and not ASCII, so that readers take it for UTF-8
  ([`mkv-remux.md`](mkv-remux.md), "Tags").
- Apple's gapless item (`iTunSMPB`) is left out where the output's audio
  isn't the first input's own, copied: encoded audio, or audio of another
  input. The item describes the source's packets, and players and FFmpeg
  apply it to whatever audio they find, on top of its edit list. A copied
  track keeps an item in its own `udta`, except a video beside encoded audio
  ([`copied-video-aac-fallback.md`](copied-video-aac-fallback.md)).
- Copied from the track header: flags (enabled, in movie, in preview),
  layer, alternate group, volume and presentation size;
  the language, as ISO 639-2/T, with QuickTime Macintosh language codes
  mapped through the QuickTime File Format table (code 0, English, becomes
  `eng`), which every writer of MP4 and M4A copies uses; the handler name, or
  the generic one of the kind where the source has none; creation times.
- The matrix (rotation) of a copied video track is the track header's
  multiplied by the movie header's (ISO/IEC 14496-12 8.3.2 and 8.2.2), and
  the output's movie header has the identity, as FFmpeg writes them. A movie
  matrix of zeros states no transformation and is left out; FFmpeg multiplies
  by it and writes a track matrix of zeros. A replaced video stream has the
  same matrix, or the identity when its pictures are turned already
  (`Rotation::Applied` in `Replacement::rotation`).
- Rebuilt: `ftyp` (major brand `isom`, minor version 512, compatible
  `isom`, `iso2`, `mp41`, plus `avc1`, `av01` or `Opus` when such a stream is
  kept; `coreav ffmpeg` lists them as FFmpeg does, `isom`, `av01` for AV1,
  `dby1` for AC-3 and E-AC-3, `iso2`, `avc1` for H.264 and `mp41`, without
  `Opus`, which the Opus mapping does not define as a brand), `mvhd`, `tkhd`,
  `mdhd`, `hdlr`, media headers, `dinf` and the sample
  tables. Three kinds of copies by `coreav ffmpeg` do not list FFmpeg's brands:
  - Copies of a `-f concat` list keep the list of the joining writer: `isom`,
    `mp42` and `av01` for AV1, `isom` and `mp42` for HEVC and VP9, and for
    H.264 FFmpeg's without the `dby1` of AC-3 and E-AC-3.
  - Copies cut with `-ss` or `-t` keep the list of the clip writer: `isom` and
    `mp42`, plus `avc1` for H.264 or `av01` for AV1. A cut with only AAC has
    `isom` and `mp42`.
  - Whole copies of Dolby Vision video keep the `dvcC` or `dvvC` box but do not
    list `dby1`.
- Everything else is dropped and reported with its path: top-level boxes
  other than `ftyp`, `moov`, `mdat`, fragments, their indexes and padding
  (for example `uuid` XMP, `meta`, `pnot`); `moov` children such as `iods`;
  `trak` children such as `tref`, `tapt` and `load`; and the per-sample
  boxes above where they do not apply; inside a QuickTime sound entry, the
  contents of `wave` other than the configuration and format boxes. The
  summary lists the boxes outside the tracks, then each kept stream's in
  output order, then those too large, each group in file order: at most 256
  (64 per track and 64 outside the tracks), and counts the rest.

## Output layout and memory

`ftyp`, `moov`, one `mdat` (64-bit size above 4 GiB); chunks of about one
second per stream or 1 MiB, whichever is less, the streams alternating by
decode time, so a reader of a partial file gets every stream from the
start; `stco`, or `co64` above 4 GiB. The byte limit matters for
high-bit-rate video: one second of a 4K file is several megabytes,
and with one-second chunks the first audio sample lay beyond the 5 MB that
`ffprobe` reads by default to identify streams, so it reported no AAC
profile (found on the corpus). For the same reason, of chunks that start
at the same time the smaller is stored first: a single key frame of
high-bit-rate video (7.6 MB in a 446 Mb/s HEVC corpus file) would
otherwise push the first audio chunk out of `ffprobe`'s window. The clip
writer and the audio extractor keep their one-second chunks and track
order. The source is listed twice per kept stream: once to build the tables,
once to copy, through one shared 64 KiB read window. The cover pictures of a
large metadata box are read once more, 64 KiB at a time. Memory beyond the
parser's own is the output sample tables plus the copied metadata (bounded
by `max_retained_bytes`) plus a fixed amount per kept stream, never the size
of the media. The copy pass of each stream gets exactly the sample work its
first listing took, and both passes together stay within
`max_sample_work`, checked before anything is written.

## Replaced streams

`remux_mp4_replacing(source, limits, allowlist, options, replacements,
out)` is `remux_mp4` with the samples of one video stream, one audio
stream, or one of each taken from the caller instead of the source
(`Replacements { video, audio }`): the operation `coreav transcode` writes
its output with (`docs/design/transcode.md`, "The MP4 writer" and "Opus
audio"). A stream named by both, or by one twice, fails with `Unsupported`.
This section is the video replacement; "One audio stream replaced" below
is the audio one. `remux_matroska_
replacing` is the same for Matroska and WebM sources
([`mkv-remux.md`](mkv-remux.md)). Both run the remux paths above: the
replaced stream is one more kind of kept stream, so every other stream is
written exactly as the plain remux writes it, and the plain remux is
unchanged byte for byte (checked on every MP4, MOV, M4A, Matroska and WebM
fixture against the previous build).

- **The replacement** (`Replacement`): the source `stream_index`, one
  complete sample entry box (`mux::avc1_sample_entry` builds `avc1` from
  the coded size, an `avcC` payload, an optional `pasp` and an optional
  `colr` of type `nclx`; any `avc1`, `avc3`, `hvc1`, `hev1`, `av01` or
  `vp09` box is accepted), the track header's presentation width and
  height (16.16), the samples in decode order (size, sync flag, decode
  time, presentation time), the last sample's duration, and a `Source`
  holding the samples' bytes back to back from offset 0 (the transcoder's
  spool file). The samples are borrowed: the writer keeps only the output
  tables, and copies the bytes in its chunk order through a second 64 KiB
  window, so the replacement is read once, in order.
- **Times.** The samples' times are the replaced stream's own timestamps:
  media ticks of the source track and its composition times (decode time
  plus composition offset, as `Packet::cts` gives them). Decode times may
  start anywhere, negative included; output decode times start at 0 as
  for every stream, and each sample lasts up to the next one's decode
  time.
- **Edit list.** The source track's edit list must be absent or of the
  simple model (at most one empty edit, then one media edit at rate 1);
  others fail with `Unsupported`, as the transcoder refuses them. A frame
  with presentation time `P` is presented where the plain remux presents a
  source sample with composition time `P`: the media edit's media time
  moves by the replacement's first decode time instead of the source's,
  and may move later by any amount the empty edit grows by. It moves to
  keep the gap the source's own edit leaves before its first frame: with
  the source edit's media time `M` and its first frame at `s0` (the
  smallest composition time in the sample tables, at least `M`, listed
  under `max_sample_work` like any listing, whose failure fails the remux;
  `M` when the tables are invalid or the data is in another file), the
  replacement's media edit starts at
  `M + max(0, p_min − s0)`, never before its first decode time, `p_min`
  being its first presentation time. The `ffmpeg` binary, as a black box,
  shows the first frame of a media edit that starts before it at the
  edit's start (80 ms early on `fragmented.mp4` with a two-frame encoder
  delay, when the edit started at the old media start): keeping the
  source's gap makes it show the replacement where it shows the source,
  and the identity replacement gives the source's edit list. When the
  transcoder leaves leading frames out (the source does not present
  them), the empty edit grows by the difference. Without an edit list,
  media time is movie time and there is no gap: a first decode time of 0
  needs no edit list, any other gets an empty edit up to the first frame
  (when it is above 0) and a media edit from it. A media edit that lasts
  to the end of the media, or one computed here, lasts to the end of the
  frame presented last (its presentation time plus its own duration), so
  every frame is presented. An empty edit computed in media ticks that
  would round in the movie timescale makes the movie timescale a common
  multiple of it and the media timescale when one fits 32 bits (the other
  tracks' edits and declared durations are scaled exactly), as for
  fragmented sources; not when a fragmented source's other track has a
  computed value that rounds in the movie timescale, which the plain
  remux rounds there and a switch would move (the audio must equal the
  plain remux's): the replaced stream's empty edit rounds then, so its
  video can be presented up to half a movie tick (0.5 ms at the common
  1,000) from the time the contract gives.
- **Plain path.** The replaced stream's copy pass is a function of its
  own, so the plain remux's loop is the one it was.
- **Matrix.** The source's matrix, the track header's multiplied by the
  movie header's, places the picture for the source's presentation size. When the replacement's size differs and the
  matrix is a quarter turn or a flip (`a`, `b`, `c`, `d` each 0 or ±1, no
  perspective) whose translation is the one that keeps the old size in
  the positive quadrant (what a rotation tag writes), the translation is
  computed again for the new size; another translated matrix fails with
  `Unsupported` when the size changes, since its meaning for another size
  is unknown. Where only the movie header's matrix brings such a
  translation, that translation is left out. A matrix without a
  translation is kept as stored. With `Rotation::Keep`, as for
  `coreav ffmpeg -noautorotate`, every matrix is, as FFmpeg does.
- **Kept from the source track:** its place in the track order, language,
  matrix (rotation, its translation as above), flags, layer, alternate
  group, creation times, media timescale, and its `udta` and `meta` boxes
  (or what sanitization keeps).
  **Taken from the replacement:** the sample entry, the presentation size,
  the samples; the media duration is the samples' sum and the track
  duration the sum of the edits. The source track's per-sample boxes
  (`sdtp`, `sgpd`, `sbgp`, `subs`, ...) describe the old samples and are
  listed as dropped (`not_carried`). None of the source track's samples or
  sample entry is read, so it may be a stream MP4 cannot carry (ProRes,
  VP8 in WebM).
- **Refusals,** before anything is written: a sample entry that is not one
  visual sample entry box (data reference index 1) of a known type, a
  translated matrix that cannot follow a new size, no samples, decode times that do not strictly
  increase or step by more than 32 bits, a presentation time before its
  decode time, a last duration of 0, samples that run past the end of the
  data, a sample above `max_packet_bytes`, a stream index that is not a
  video stream the allowlist keeps or that `options.streams` leaves out,
  and a replacement of which nothing is presented. The output tables count
  against `max_table_bytes` with the other streams'.
- **Summary:** `RemuxTrack::replaced` marks the stream, whose `codec` and
  `samples` are the replacement's.

Rejected:

- **Times on the output timeline** (decode times from 0, an edit list
  from the caller): the caller would have to redo the remux's edit list
  rules (fragment flattening, priming, movie timescale changes) to keep
  the video in place against the copied audio. With the source's own
  timeline the writer owns those rules, and the identity replacement (the
  source's own samples) must reproduce the plain remux, which the tests
  check.
- **Presentation-ordered input with computed decode times** (as the
  Matroska remux does): the encoder's decode order is known only to the
  encoder's output, and the transcoder computes it exactly.
- **Holding the samples in the writer** (a `Vec` of owned samples, or the
  bytes in memory): the transcoder has the sample list already, and the
  encoded video can be gigabytes; the spool file is read in order.
- **Copying the source's per-sample boxes:** `sdtp` and sample groups name
  samples by number, which no longer exist.
- **Refusing a first frame after the edit's media time:** the transcoder
  drops frames the source's edit list does not present, so the first
  encoded frame can be later than the edit's start.

### One audio stream replaced

The audio replacement (`AudioReplacement`) is an encoded stream on a
timeline of its own, Opus in ISO BMFF as opus-codec.org's "Encapsulation
of Opus in ISO Base Media File Format" (version 0.6.8) lays it out, or AAC
in an `mp4a` sample entry (ISO/IEC 14496-14), laid out the same way:

- **The replacement:** the source `stream_index` (an audio stream the
  allowlist keeps and `options.streams` selects), one complete `Opus` or
  `mp4a` sample entry box (an ISO audio sample entry with data reference
  index 1; `coreav-transcode` builds it with `mux::audio_sample_entry` and
  a `dOps` box, or an `esds` box from `mux::esds`), the media timescale
  (48,000 for Opus, the sample rate for AAC), the samples in order
  (size and duration, every one a sync sample, so no `stss`), `start`
  (media ticks of silence before the presentation), `priming` (the media
  ticks at the start that are not presented: Opus's pre-skip, AAC's
  encoder delay),
  `presented` (the media ticks presented from there), `roll` (the
  samples a decoder needs before any one it starts at) and the samples'
  bytes back to back.
- **Edit list:** an empty edit of `start` when it is above 0, then a
  media edit from `priming` lasting `presented` (the spec's 4.4): the
  encoder's delay and the last packet's padding are not presented, and
  the first presented sample is at movie time `start`. The edits are in
  the movie timescale; where they would round there, the movie timescale
  becomes a common multiple of it and the replacement's media timescale
  when one fits 32 bits (as for
  the video replacement, and not when another stream's computed value would
  move), else each boundary rounds to the nearest movie tick.
- **AAC terminal duration:** `AudioReplacement::aac_mp4_tail` opts into shortening a partially presented final MP4 sample to end at `priming + presented`, matching the pinned oracle. The `coreav ffmpeg` adapter enables this policy; native `coreav transcode` keeps complete frame durations. Earlier samples and wholly padded final samples keep their durations in both modes. ISO/IEC 14496-12 8.6.1.1 and 8.6.1.2 define the media clock separately from edit slicing (8.6.6.1); a full final frame with an edit is also valid. This choice changes neither the edits nor the encoded frames used by Matroska output.
- **Roll group** (the spec's 4.3.6.2, ISO/IEC 14496-12 10.1): one `sgpd`
  of type `roll` (version 1, one `AudioRollRecoveryEntry` of
  `roll_distance` `-roll`) and an `sbgp` that leaves the first `roll`
  samples out of the group (fewer than `roll` samples come before them)
  and puts every later one in it. The `ftyp` already lists `iso2`, a
  brand that requires roll groups (4.1).
- **Kept from the source track:** its place in the track order, language
  and flags, and its volume and `udta`/`meta` boxes (or what the metadata
  option keeps of them). Taken from the
  replacement: the sample entry, timescale, samples and edits. None of the
  source track's samples or sample entry is read, so it may be a stream MP4
  does not carry as it is (FLAC, which the caller adds to the allowlist).
- **Refusals,** before anything is written: a sample entry that is not one
  `Opus` or `mp4a` audio sample entry box with data reference 1, a timescale of 0,
  no samples, a duration of 0, nothing presented or more presented than
  the samples hold after `priming`, a roll distance above 32,767, samples
  that run past the data or above `max_packet_bytes`, and a stream index
  that is not an audio stream kept and selected.
- **Summary:** the stream is `replaced`, its codec `Opus` or `AAC`, as its
  sample entry names it.

Verification, `tests/replace.rs`: an Opus replacement takes the audio
stream's place in an MP4 source, in a Matroska source after an empty edit,
and beside a video replacement; read back by `coreav-isobmff`, the track
is Opus at 48 kHz with the edit list exact in the movie timescale, every
sample's bytes and duration as given and a sync sample (no `stss` of its
own), and the roll group's boxes as above; every refusal comes before a
byte is written. An AAC replacement takes the audio stream's place in an
MP4 and a Matroska source: `mp4a` at its rate, the delay left out by the
edit, every frame as given, and a roll distance of −1.
`coreav transcode --audio opus` and `--audio aac` check the output with
the pinned FFmpeg (`transcode.md`, "Opus audio" and "AAC audio").

Verification: `tests/replace.rs` (synthetic movies and Matroska files:
the identity replacement, decode times shifted back by two frames and by
other amounts, leading frames left out, no edit list with and without an
exact empty edit, a source edit with a gap before its first frame,
per-sample boxes, track order, size, language and translated quarter and
half turns, a source codec MP4 cannot carry, every refusal and the
limits); with the fixtures in CI
(`fixtures` workflow), ten H.264 fixtures (`basic.mp4`, `basic.mov`,
`edit_list.mp4`, `clip_no_stss_bframes.mp4`, `rotate_ccw90.mp4`,
`vfr.mp4`, `negative_cts.mp4`, `fragmented.mp4`, `clip_video_late.mp4`,
`multitrack.mp4`) and a Matroska H.264 and AAC file made by the pinned
`ffmpeg`, each with its own samples and with them decoded two frames
earlier, must give the plain remux's video frames (`ffprobe -show_frames`,
`best_effort_timestamp_time`) and audio packets (`-show_packets
-show_data_hash MD5`), 100%; so must two synthetic movies (a source edit
with a gap before its first frame, and frames 100 ticks after their
decode times without an edit list, whose shifted replacement switches the
movie timescale), compared by their packets' presentation times;
`rotate_ccw90.mp4` keeps its matrix at its size and its rotation at half
the size; `edit_multi_bframes.mp4` is refused. The
fuzz target `replace`: arbitrary sample lists over three fixed sources
(MP4 with and without an edit list, Matroska) either fail or give an output
the parser accepts, with the replacement's bytes, sync flags and
composition offsets, presented at the plain remux's times for the same
source times, and the other streams as the plain remux writes them. Its
speed is part of `coreav transcode`'s bars (B5, B8), whose writer runs it
once per output.

## Alternatives considered

- **Move `moov` and patch its chunk offsets in place** (the classic
  faststart): cheaper when the source is already MP4, but it cannot drop a
  stream, rewrite QuickTime sample entries, flatten fragments or report what
  it carried, and it holds the whole movie box in memory; the table writer
  already exists and bounds memory by the output tables.
- **Keep source track IDs:** would keep references valid, but most
  references point at dropped tracks; renumbering gives a dense, predictable
  output, and the summary maps the IDs.
- **Rebuild sample entries from parsed fields only** (the clip writer's
  approach): loses HDR, Dolby Vision and other configuration boxes of the
  video, which a normalization should keep. The clip writer keeps its
  stricter rule.
- **Copy `chan`:** a lossless copy, but MediaInfo then reports the channel
  count only as "original", and MP4 defines `chnl` for layouts.
- **Fail on any stream MP4 cannot carry:** safer for archiving, worse for
  upload normalization; available as an option.

## Verification

- Unit tests of the muxer and the integration tests in
  `crates/coreav-isobmff-write/tests/remux.rs`: `moov` first, samples,
  times, edit lists (including unsupported shapes), QuickTime sound entries
  and language codes, fragment flattening, metadata copy and the dropped-box
  report, refusals, limits, write and read errors, every truncation, and
  deterministic mutations.
- `fuzz/fuzz_targets/remux.rs`: arbitrary input either fails or gives an
  output the parser accepts, `moov` first, with every sample of every kept
  stream (bytes, durations, composition offsets, sync flags).
- Fixtures, in CI: every MP4, MOV and M4A fixture is remuxed and checked by
  `scripts/remux_check.py`: top-level boxes exactly `ftyp`, `moov`, `mdat`;
  the track header fields, edit lists (unfragmented sources) and sample
  entry children read from both files' boxes;
  `ffprobe` streams (codec, profile, dimensions, colour, sample rate,
  channel layout, time base, start, duration, frame count, rotation,
  disposition, tags) and format tags equal the source's; `ffmpeg -c copy -f
  framemd5` of every kept stream equals the source's, header and every
  packet; MediaInfo tracks equal the source's. Differences explained by the
  specifications are in
  [`known-divergences-remux.md`](../known-divergences-remux.md). Threshold:
  100% of the fixtures.
- Audio sample entries, in CI: `scripts/audio_copy_check.py` makes FLAC,
  Apple Lossless, AC-3 and E-AC-3 sources in MP4, MOV, M4A and Matroska
  with the pinned FFmpeg 9.0.2 (stereo, 5.1, 44.1 kHz and 96 kHz
  variants, and files with H.264 video), runs remux, `coreav ffmpeg -c
  copy`, clip, split, join and `coreav ffmpeg -f concat -c copy` on them,
  and checks with FFmpeg 9.0.2's `ffprobe` and `ffmpeg` that each output
  has the source's codec, channels and sample rate and the source's
  packets (a run of them for a clip, all of them across a split's
  segments, twice for a join of a file with itself), and that a copy of a
  whole file decodes to the source's audio, by MD5. Threshold: 100% of the
  cases. `tests/remux.rs` and `tests/mkv_remux.rs` check the four
  entries on synthetic files, `dac3` and `dec3` byte for byte.

### Corpus v1 bars (fixed 2026-10-19, before the corpus run)

- **Inputs:** every corpus v1 `real` file with an ISO base media extension
  (`mp4`, `mov`, `m4v`, `3gp`, `m4a`): 1,043 files, 301 of them held out.
  One remux per file with the library defaults (every stream that can be
  copied, default limits and allowlist), from a local file.
- **Checks:** the library round trip of the fixture tests, then
  `scripts/remux_check.py` with the known divergences, on every output.
- **Refusals:** files the remux refuses with an unsupported-feature error
  (nothing MP4 can carry) are counted and listed by reason, apart from the
  denominators. Every other failure (a parse error on a file `ffprobe`
  reads, a limit, a crash, a timeout) counts as disagreement, and every
  failure is investigated and recorded.
- **Pass:**
  - at least **99% of remuxed files** agree with every check, directly or
    through a known divergence;
  - at least **99.9% of packets** agree: `framemd5` packet lines of the kept
    streams, a missing or extra packet counting as disagreeing;
  - **100%** of outputs have `ftyp`, `moov`, `mdat` in that order and pass
    the library round trip;
  - no panic, crash or timeout (one hour per file).
  These are tighter than the roadmap's stage 3 criteria (98% of files,
  99% of packets): a copy that keeps every sample should reach them.
- **Reported, not gated:** streams dropped, by reason; dropped boxes, by
  path.

### Performance bars (fixed 2026-10-19, before the run)

On the 301 held-out files, on one machine, each file's time the median of
5 rounds with the engines' order rotated:

- **Speed.** Baseline: libavformat in-process, as a black-box baseline,
  remuxing the same streams to MP4 with `+faststart`, 64 KiB custom I/O on
  both sides. Bar: the median of the per-file ratios ours / baseline is at
  most **1.10**, and the median of every class (unfragmented, fragmented,
  longer than one hour) at most **1.5**. The `ffmpeg -c copy -movflags
  +faststart` command line is reported for reference. Re-runs use the
  FFmpeg speed bar: at most 1.00 overall and per class.
- **Re-run on current code (fixed before the run).** The same 301
  held-out files (`docs/spikes/remux-bench/evidence/inputs.json`), the same
  method (`perf.py`: one warm-up, five rounds with the engines' order
  rotated, outputs on a tmpfs) on current `main`. Round 2 of this
  measurement: the same set as `perf-01`, which passed on its first round
  and was never used for tuning. Bar: the median of the
  per-file ratios ours / `lav_avio` is at most **1.00** overall and in each
  class (unfragmented, fragmented, longer than one hour); "faster" is said
  only where the upper bound of the bootstrap 95% interval is below 1.00.
  The `ffmpeg` command line is reported again.
  **Result: met** (`docs/spikes/remux-bench/`, `perf-02` on the crates of `1114aa6`): 0.328
  (95% CI 0.305 to 0.350) over 268 files; unfragmented 0.327, fragmented
  0.358, longer than one hour 0.314. Every upper bound is below 1.00, so
  the remux is faster than libavformat in every class. Against the
  `ffmpeg` command line it is 0.095.
- **Memory.** Peak heap growth beyond the parser's own use (probe and the
  listings of the kept streams) at most the output sample tables plus the
  copied metadata plus 64 KiB plus 16 KiB per kept stream, on every
  held-out file, with the counting allocator of the earlier benchmarks.
- Misses block claims about speed or memory, not the merge; the cause is
  recorded before any bar changes.
