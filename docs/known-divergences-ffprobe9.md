# Known divergences: `coreav ffprobe` versus `ffprobe` 9.0.2 on the fixtures

The fixture entries below also describe historical output that has since
been corrected. Matching values need no exception. The limitation notes at
the end of this page are not fixture exceptions and do not turn a failed
key comparison into agreement.

## Extensible WAVE PCM storage width

[Microsoft's WAVEFORMATEXTENSIBLE specification](https://learn.microsoft.com/en-us/windows/win32/api/mmreg/ns-mmreg-waveformatextensible), Members and Remarks, defines `wBitsPerSample` as the storage container width and `wValidBitsPerSample` as the precision within it. The complete PCM subtype GUID identifies integer samples. Reducing valid precision does not change storage width or block alignment.

A generated stereo 48 kHz WAVE file uses PCM subtype bytes `0100000000001000800000aa00389b71`, a 32-bit container, 24 valid bits, channel mask 3, block alignment 8 and 3,840 data bytes. It stores 480 sample frames. Pinned FFmpeg 9.0.2 reports `pcm_f24le`, `flt` and 640 sample frames. CoreAV reports signed 32-bit storage and 480 sample frames. Its raw-bit field follows the same storage-width convention as the otherwise identical 32-valid-bit control.

`scripts/standalone_audio_probe_check.py` asserts the source fields, the exact oracle disagreement and the complete native report against that control in both default and JSON output. This is not a tolerance for other WAV inputs or a change to any frozen compatibility record. All ordinary standalone-audio fixtures still require byte-identical output.

RIFX and a truncated WAVE payload ending inside an interleaved sample frame remain on fallback. Their probing semantics are not covered by this exception.

## FLAC speakers stated in MP4

[RFC 9639 section 8.6.2](https://www.rfc-editor.org/rfc/rfc9639.html#section-8.6.2) lets a `WAVEFORMATEXTENSIBLE_CHANNEL_MASK` comment replace the default speakers of the channel count in section 9.1.3. [Encapsulation of FLAC in ISO Base Media File Format](https://github.com/xiph/flac/blob/master/doc/isoflac.txt), section 3.3.2, stores the stream's metadata blocks, comments included, in the `dfLa` box.

Three FLAC channels in MP4 whose `dfLa` box states the mask `0xb` are front left, front right and low frequency. `coreav ffprobe` prints the `channel_layout` `2.1`, and WAV and FLAC output from `coreav ffmpeg` states `0xb`. The pinned FFmpeg 9.0.2 prints `3.0` and writes the default mask `0x7`, which plays the low-frequency channel at the front centre. The samples are equal. FFmpeg does read the same comment in Matroska and in FLAC files, and its own MP4 output leaves it out.

`speakers_stated_in_mp4_count` in [`speaker_layouts.rs`](../crates/coreav-cli/tests/speaker_layouts.rs) binds both answers for five masks, the mask that the WAV header holds and the samples. A mask that names another number of speakers, or ones that WAV does not define, is no exception: both programs take the default.

## Keys of a second QuickTime metadata box

Apple's QuickTime File Format numbers each metadata item by its key in the [metadata item keys atom](https://developer.apple.com/documentation/quicktime-file-format/metadata_item_keys_atom), which lists the keys of the metadata atom that holds it. So each `meta` box has its own numbers. A movie, track or media box may hold [only one metadata atom](https://developer.apple.com/documentation/quicktime-file-format/metadata_atoms_and_types).

A movie box with two breaks that rule. CoreAV recovers by reading each box with its own numbered key table. Where the first box has the key `a` with the value `One`, and the second the key `b` with the value `Two`, `coreav ffprobe` prints `a=One` and `b=Two`. The pinned FFmpeg 9.0.2 reads the second box with the key table of the first and prints `a=One;Two`: the second value under a key that its box doesn't have. Where the second box has the keys `b` and `a` and a value `One` for `a` alone, CoreAV prints `a=One;One`, as both programs join the values of a repeated key. FFmpeg finds no second key in the first box and prints `a=One`.

`each_quicktime_metadata_box_has_its_own_keys` in [`ffprobe_iso_tags.rs`](../crates/coreav-cli/tests/ffprobe_iso_tags.rs) binds both answers. With one metadata box, or two with the same numbered key table, they are equal.

## Later Core Audio layout tags and labels

The `chan` box of a QuickTime file states a Core Audio layout tag, or a channel label for each channel. Apple defines both in Core Audio Types, such as [`kAudioChannelLayoutTag_WAVE_5_1_B`](https://developer.apple.com/documentation/coreaudiotypes/kaudiochannellayouttag_wave_5_1_b), tag 187 for six channels: left, right, center, LFE, and the rear pair. `coreav ffprobe` prints `5.1` for PCM with that tag. The pinned FFmpeg 9.0.2 knows no tag after 182 and prints `unknown`.

CoreAV names these tags, where FFmpeg prints `unknown`:

- 183 to 189, 192 to 203, 205, 210 and 212 to 219. macOS states the same channels for each of them.
- Not 204, 206 to 209 and 211, which have a channel that no speaker name of FFmpeg stands for, nor the ambisonic tags 190 and 191. Both programs print `unknown`.

It also names the labels 49 and 51 to 59: the top middle, top rear, side surround and bottom channels. FFmpeg prints `UNK` for each. Where a file labels its channels 49 and 2, CoreAV prints `2 channels (TSL+FR)` and FFmpeg `2 channels (UNK+FR)`. Where every label is one that FFmpeg doesn't know, it prints `unknown`.

`later_core_audio_tags_and_labels_name_apples_speakers` in [`pcm_speakers.rs`](../crates/coreav-cli/tests/pcm_speakers.rs) binds both answers for all of them.

## AV1 codec-string colour and chroma

The [AV1 ISOBMFF binding section 5](https://aomediacodec.github.io/av1-isobmff/#codecsparam)
requires the optional fields of a codec string to describe the actual
monochrome, chroma and colour values; omitting them implies limited-range
BT.709 with non-monochrome 4:2:0 samples. It also makes an `nclx` colour
box override sequence-header colour fields in that string.

On small generated inputs, the pinned oracle omits the suffix of a
full-range monochrome sequence and of a position-only chroma change,
prints a full-range RGB sequence's range as 0, and ignores an `nclx`
override of a BT.2020/PQ sequence. CoreAV follows the specified values
and omits only the complete default suffix. The byte-validated generated
fixture exception at the end of this page covers one exact `nclx`
disagreement. Other differing strings still fail B3a on the corpus.

The command-coverage set (`tools/compat-corpus/run.py commands`, bar B3a on
the fixtures of [`design/compat-cli.md`](design/compat-cli.md)) compares
every `native` `ffprobe` command byte for byte. Moving the oracle from
FFmpeg 7.0.2 to 9.0.2 changed what `ffprobe` prints on most fixtures, and
the fixtures themselves, which the pinned `ffmpeg` writes. This page gives
the cause of each resulting difference. Its machine-readable twin,
[`tools/compat-corpus/ffmpeg9.json`](../tools/compat-corpus/ffmpeg9.json),
names under each entry the keys and, for each key, the fixtures it differs
on; `tools/compat-corpus/tests/test_ffmpeg9.py` keeps the two in step.

A difference is set aside only when the two outputs are byte for byte the
same once the keys the twin names for that fixture, and nothing else, are
taken out of both, in the command's own output format. A writer that hides
keys (`csv`, `nokey`, `noprint_wrappers`) is read through the same
command with them shown, and each tool's two outputs must agree with each
other. Each entry also accepts only the difference it names (its
`accepts` in the twin, the `Accepts` line here): `run.py` lists the
whole file with both tools (`-show_format -show_streams -show_programs
-show_packets` in JSON), and every value of a named key that differs
there must be that difference, on the stream or packet the entry names,
and every value that differs in the command must be one of those. Every
other difference, on any key or fixture, fails the run.
Keys are named as `run.py keys` names them (`streams.refs`); a side data
entry by its type (`packets.side_data_list[Skip Samples]`, with `[]` for
an entry the command prints empty because it selects none of its keys);
a stream group as `stream_groups`.

The entries describe changes in what FFmpeg 9.0.2 prints, differences
where the specifications decide for CoreAV, and CoreAV differences the
fixtures expose. The AV1 fixture entry validates its stored `nclx` bytes
and fails when its exact oracle disagreement changes. The corpus records
name no fixture keys and set nothing aside on the fixtures.

## KD-FF9-NEW-KEYS

- Keys: `disposition.multilayer` (every stream), `mime_codec_string`,
  `view_ids_available` and `view_pos_available` (HEVC), and the AC-3 and
  E-AC-3 downmix keys `dmix_mode`, `ltrt_cmixlev`, `ltrt_surmixlev`,
  `loro_cmixlev` and `loro_surmixlev`, of `streams` and
  `programs.streams`.
- Cause: FFmpeg 9.0.2 prints these keys; 7.0.2 did not, and CoreAV does not
  yet.
- Accepts: the key printed by `ffprobe` alone.

## KD-FF9-DROPPED-KEYS

- Keys: `refs`, `closed_captions` and `film_grain` of a video stream (in
  `streams` and `programs.streams`), and `streams.tags.vendor_id`.
- Cause: FFmpeg 9.0.2 no longer prints a video stream's `refs`,
  `closed_captions` and `film_grain`, nor a sample entry's vendor
  `[0][0][0][0]` as a tag. CoreAV prints them, as 7.0.2 did.
- Accepts: the key printed by CoreAV alone.

## KD-FF9-SKIP-SAMPLES

- Keys: `packets.side_data_list[Skip Samples]`, `packets.side_data_list[]`,
  `packets.duration` and `packets.duration_time`.
- Cause: FFmpeg 9.0.2 lists the samples the decoder skips at the start
  of an audio stream and those it discards at its end. CoreAV now lists
  both for ISO base media, Matroska and WebM, so this entry names no
  fixture for the side data keys. A packet that carries the side data
  can get another duration than 7.0.2 gave it. Those duration differences
  are now corrected for these fixtures too, so this entry retains no
  fixture rows.
- Accepts: side data entries CoreAV lists only some of, each of them one
  `ffprobe` lists too; another duration only on an audio packet that
  carries Skip Samples side data in `ffprobe`'s listing.

## KD-FF9-PACKET-DURATION

- Keys: `packets.duration` and `packets.duration_time`.
- Cause: FFmpeg 9.0.2 gives these packets other durations than 7.0.2, and
  CoreAV gives 7.0.2's (compared packet by packet with 7.0.2). In
  `edit_multi_audio.mp4`, `edit_multi_audio_average.mp4` and
  `edit_multi_av.mp4`, whose audio edit list lists some samples twice,
  9.0.2 gives the 432nd audio packet it lists 680 ticks, the delta of the
  432nd and last sample of the time-to-sample table. That packet is the
  354th sample, as its offset and size show, and the table gives each
  sample its own delta in decoding order (ISO/IEC 14496-12 8.6.1.2): 1,024
  ticks, which CoreAV gives. The former Matroska lace rows now agree
  and are no longer listed.
- Accepts: only the packets listed in the twin, each by its position in
  the whole file's listing and with the two values found there.

## KD-FF9-TS-STREAM-ID

- Keys: `packets.side_data_list[MPEGTS Stream ID]` and
  `packets.side_data_list[]`.
- Cause: FFmpeg 9.0.2 lists the PES `stream_id` as side data on every
  packet of an MPEG-TS stream. CoreAV, as 7.0.2 did, lists it only on the
  first packet each PES packet gives (and not on the one left at the end
  of the file), so not on the further audio frames a PES packet carries.
- Accepts: the side data on packets where `ffprobe` alone lists it; on
  every packet where both list it, the same side data.

## KD-FF9-ANNEXB-EXTRADATA

- Key: `extradata_size` of `streams` and `programs.streams`.
- Cause: for an H.264 or HEVC stream in Annex B form (the MPEG-TS
  fixtures, and the two Matroska fixtures that store H.264 so), the
  extradata FFmpeg 9.0.2 gathers from the stream is longer than 7.0.2's,
  whose size CoreAV prints: two bytes for H.264, three for HEVC.
- Accepts: those two bytes more from `ffprobe` on an H.264 stream, three
  on an HEVC stream.

## KD-FF9-TIMECODE-GROUP

- Keys: `stream_groups` and `format.nb_stream_groups` (`timecode.mov`).
- Cause: FFmpeg 9.0.2 makes a QuickTime timecode track and the video it
  times a stream group, and prints it before the streams. CoreAV, as 7.0.2,
  prints no stream group.
- Accepts: the group printed by `ffprobe` alone (CoreAV's JSON writes an
  empty list), and one group against none.

## KD-FF9-MERGED-TAGS

- Key: `format.tags.creation_time` (`remux_metadata.mov`).
- Cause: given a creation time in two places of the file, FFmpeg 9.0.2
  prints both, joined by `;`. FFmpeg 7.0.2 and CoreAV print one.
- Accepts: `ffprobe`'s joined values, one of them CoreAV's.

## KD-FF9-FRAGMENT-BIT-RATE

- Key: `streams.bit_rate` (`fragmented_late.mp4`).
- Cause: FFmpeg 9.0.2 gives the stream twice the bit rate 7.0.2 and CoreAV
  give.
- Accepts: twice CoreAV's bit rate from `ffprobe`.

## KD-FF9-FIXTURE-SIDX-DURATION

- Keys: `format.duration`, `format.bit_rate`, `streams.duration` and
  `streams.duration_ts` (`fragmented_sidx.mp4`); and where
  `tools/compat-corpus/copy_check.py` places the next file of a
  `-f concat` join after it.
- Cause: FFmpeg ends the file 80 ms after its boxes do. No track has an
  edit list, so each track's media timeline is its presentation timeline
  (ISO/IEC 14496-12 8.6.6). A sample presents from its composition time,
  its decode time plus its composition offset (8.6.1.3), the decode times
  counting from each fragment's `tfdt` (8.8.12) by the `trun` durations
  (8.8.8). The video's 500 samples of 512 ticks at 12,800 decode from 0
  and present from 1,024 (its first composition offset) to 257,024, that
  is 0.08 s to 20.08 s; the audio's 863 samples present from 0 to 885,528
  at 44,100, also 20.08 s. The segment indexes say the same (8.16.3.3): the
  video's `earliest_presentation_time` 1,024 and its subsegments 256,000
  ticks, the audio's 0 and 885,528. So the file lasts 20.08 s and the
  video's media 20.00 s (256,000 ticks, the sum of its sample durations),
  which CoreAV prints. Both FFmpeg versions print a file of 20.16 s and a
  video of 257,024 ticks from 0.08 s, which ends at 20.16 s, past every
  sample; the bit rate of the file follows the duration. The same streams
  without the index (`fragmented_many.mp4`) last 20.08 s in FFmpeg too.
  Its concat demuxer places a second file at 20.16 s, CoreAV's join at
  20.08 s, where the first one ends. The copy check takes the end from the
  boxes for an input with a segment index and no edit list where FFmpeg's
  duration exceeds it by exactly the video's first composition time, and
  moves FFmpeg's packets after that input back by as much; any other
  difference still fails.
- Accepts: these values and no other: a file of 20.16 s from `ffprobe`
  and 20.08 s from CoreAV, a video stream of 20.08 s (257,024 ticks) and
  20.00 s (256,000 ticks), and a file bit rate from `ffprobe` that is
  20.08/20.16 (0.99603) of CoreAV's, the same size over each duration.
  The ratio, not the bit rate, is fixed: the encoder's output, and so the
  file's size, depends on the number of processors of the machine that
  generates the fixtures.

## KD-FF9-EMPTY-EDIT-PADDING

- Keys: `packets.side_data_list[Skip Samples]` and
  `packets.side_data_list[]` (`clip_audio_late.mp4`, `edit_list.mp4`).
- Cause: each file's audio has an empty edit, then one media edit from
  media time 0 to the end of its media (ISO/IEC 14496-12 8.6.6). Its last
  sample lasts 640 and 136 ticks, and decodes to an AAC frame of 1,024
  samples (ISO/IEC 14496-3 4.5.1), 384 and 888 of them past the end of
  the media. The edit presents media time up to that end and no further,
  so CoreAV lists them as the last packet's discard padding, as both
  tools do for the same track without the empty edit. FFmpeg 9.0.2 moves
  the packet later by the empty edit's length but keeps the edit's end in
  media time. On these two files the packet so moved starts after that
  end, and it lists no side data. Where it starts before that end and
  ends after it, FFmpeg 9.0.2 lists the rest of the frame past the end, so
  both tools list a value (for example 848 against CoreAV's 10).
- Corpus scope: the record's `level`, `fields` and `conditions` give two
  cases, defined by the file's bytes alone. Both values present: the last
  sample is shorter than a frame the extension that rules SBR out fixes.
  CoreAV's value absent (`corpus_absence`, `last-sample-within-media-edit`):
  the last sample lasts a whole frame and ends at or before the media
  edit's end, so 8.6.6 leaves nothing past the presentation to discard
  whatever the frame's length, while FFmpeg 9.0.2 lists the moved packet's
  part past that end. No corpus row is excluded until the byte-derived
  predicate `oracle_kd.empty_edit_padding` (coreav-dev/coreav#160) gates it
  in the corpus comparator; any other absent value is never excluded. Only
  the fixture scope below applies now.
- Accepts: on these two files only, registered as `generated NAME` in
  their directory's `MANIFEST`, while their bytes still have this
  shape (`empty_edit_padding` in `tools/compat-corpus/run.py` reads
  them), CoreAV's Skip Samples side data on the last audio packet with
  exactly the padding the bytes give, and ffprobe's none; every other
  packet's side data must agree. Side data on another packet, a shifted
  padding or a changed skip stays a failure.

## KD-FF9-FIXTURE-MKV-MP3-DURATION

- Keys: `packets.duration` and `packets.duration_time` (`mkv_mp3.mkv`).
- Cause: FFmpeg 9.0.2 ends the MP3 track of this fixture with a block of
  one 24 ms frame whose `BlockGroup` states a `BlockDuration` of 7 ms and a
  `DiscardPadding` of the rest. RFC 9559 5.1.3.5.3 makes `BlockDuration` the
  duration of the block, and CoreAV prints it for every audio codec. The
  pinned ffprobe prints the frame's 24 ms. On the last block of an MP2,
  AAC, AC-3, E-AC-3, FLAC or Vorbis track that the pinned `ffmpeg` writes
  the same way, and of an Opus track, it prints the stated duration; of
  the codecs checked, only MPEG-1 Layer III falls back to its frame
  header. An FFmpeg error, which RFC 9559 decides for CoreAV.
- Accepts: on the last packet of an MP3 stream, 24 ms from `ffprobe` and
  7 ms from CoreAV, and no other packet's.

## KD-FF9-FIXTURE-COLOUR-RANGE

- Key: `streams.pix_fmt` (`color_hevc_colr_ignored.mp4`,
  `color_sps_range_only.mp4`).
- Cause: on these fixtures as FFmpeg 9.0.2 writes them, both FFmpeg
  versions print the range the parameter set signals (limited, then full)
  and CoreAV the range of the `colr` box. A CoreAV difference; a follow-up
  finds which change of the written stream it reads otherwise.
- Accepts: on a video stream, `yuv420p` against `yuvj420p` either way.

## KD-FF9-FIXTURE-PCE

- Key: `streams.channel_layout` (`audio_pce_entry_stereo.m4a`).
- Cause: both FFmpeg versions name the layout of the program config element
  of the AAC stream FFmpeg 9.0.2 writes (`hexagonal`); CoreAV names none. A
  CoreAV difference, for a follow-up.
- Accepts: on the AAC stream, `hexagonal` from `ffprobe` and none from
  CoreAV (`unknown`, or the key left out).

## KD-FF9-FIXTURE-SIDX-BIT-RATE

- Key: `streams.bit_rate` (`fragmented_sidx.mp4`).
- Cause: on the fragmented file with a segment index that FFmpeg 9.0.2
  writes, CoreAV gives each stream a bit rate far below the file's (37 and
  3 kbit/s against 749 and 66); on the same streams without the index
  (`fragmented_many.mp4`) it gives FFmpeg's. A CoreAV difference, for a
  follow-up.
- Accepts: on each stream, a bit rate from `ffprobe` between 19.5 and
  20.5 times CoreAV's (20.0 for the video, 19.9 for the audio here); the
  bit rates themselves follow the file's size, which the fixture machine
  changes (KD-FF9-FIXTURE-SIDX-DURATION).

## KD-FF9-AV1-NCLX

- Key: `streams.mime_codec_string` (`color_av1_colr_ignored.mp4` only).
- Cause: [AV1 ISOBMFF section 5](https://aomediacodec.github.io/av1-isobmff/#codecsparam)
  requires an `nclx` box to override the sequence-header colour and
  range in the codec string. The fixture's stored values are 6/6/6 and
  full range. The pinned oracle instead prints the short default string.
- Accepts: exactly `av01.0.00M.08` from the oracle and
  `av01.0.00M.08.0.110.06.06.06.1` from CoreAV, on a video stream
  identified as AV1 with the `av01` codec tag. No other field is excluded.
- Evidence: the runner walks this fixture's boxes, requires one AV1
  sample entry, reads its `av1C` configuration and the exact `nclx`
  bytes, and derives the expected string from them. Changed bytes or
  outputs fail the gate. Both command runners check this before comparing
  commands, including commands on which the outputs already agree. If
  the oracle starts agreeing on the codec string, they fail explicitly
  and require removal of the obsolete exception. Other files, including
  corpus files, do not use it.

## KD-FF9-ANNEX-D-DOWNMIX

- Keys: `streams.dmix_mode`, `streams.ltrt_cmixlev`,
  `streams.ltrt_surmixlev`, `streams.loro_cmixlev` and
  `streams.loro_surmixlev`, on Matroska and WebM corpus files; no fixture.
- Cause: the same as KD-TS-ANNEX-D-DOWNMIX in MPEG-TS
  (coreav-dev/coreav#146). An AC-3 frame with `bsid` 6 uses the alternate
  syntax of ATSC A/52 Annex D, whose 2.3.1.2 to 2.3.1.6 give the preferred
  downmix and the Lt/Rt and Lo/Ro mix levels their meaning. Annex D 3.2
  lets a legacy decoder ignore them; it does not make the stream state no
  downmix. On a track whose frames state these values on more than two
  channels (`xbsi1e` set, `acmod` above 2), CoreAV prints them, each only
  for the channel modes Annex D defines it for. The pinned oracle prints
  `0` and `0.000000`, as for a stream that states no downmix: an oracle
  error.
- Corpus scope: the record's `level`, `fields` and `conditions` in the
  twin define the track from the file's bytes alone. Every frame of the
  track must be one whole AC-3 syncframe that passes `crc1`, and all must
  state the same values, so that the stream, not only its first frame,
  states them. A file whose blocks cannot all be reached gives no
  evidence: an element of unknown size other than the Segment, a header
  cut short, or an element past its parent or the file. The conditions
  also give the exact pair of values.
  `annex_d_downmix` in `scripts/oracle_kd_mkv.py` reads that evidence and
  retains a `spans` tuple of (block data offset, frame size) pairs in file
  order. The offset points to the block's TrackNumber vint; every frame
  of a lace shares it. `policy_ref.matroska_block_frames` exposes each
  block's offset and frames from the same complete walk that supplies
  `matroska_frames`. These pairs let a consumer bind packets by their
  bytes rather than treating TrackEntry order as stream order. Its tests
  fail when the pinned oracle stops printing `0` and `0.000000`. Not excludable yet: no corpus row is excluded until the
  corpus comparator gates rows on that evidence.

## KD-FF9-AV1-DEFAULT-SUFFIX

- Key: `streams.mime_codec_string`, on Matroska and WebM corpus files; no
  fixture.
- Cause: [AV1 ISOBMFF section 5](https://aomediacodec.github.io/av1-isobmff/#codecsparam)
  says that a codec string ending with `.0.110.01.01.01.0` (not
  monochrome, 4:2:0 with chroma sample position 0, BT.709 colour, studio
  range) SHOULD omit that suffix, and that omitted optional fields take
  those values. For an AV1 track whose sequence header states exactly
  these values, CoreAV omits the suffix, as the section recommends. The
  pinned oracle keeps it, which the section permits. Both strings state
  the same values.
- Corpus scope: the record's `level`, `fields` and `conditions` in the
  twin define the track from the file's bytes alone: its `CodecPrivate`,
  laid out as the AV1 codec mapping in Matroska requires, the sequence
  header in it, and any stored `Colour` elements, which must agree with
  that header. They also give the exact pair of strings.
  `av1_default_suffix` in `scripts/oracle_kd_mkv.py` reads that evidence,
  and its tests fail when the pinned oracle stops printing its string.
  Not excludable yet: no corpus row is excluded until the corpus
  comparator gates rows on that evidence.

## KD-FF9-AV1-CHROMA-POSITION

- Key: `streams.mime_codec_string`, on Matroska and WebM corpus files; no
  fixture.
- Cause: [AV1 ISOBMFF section 5](https://aomediacodec.github.io/av1-isobmff/#codecsparam)
  requires the third digit of the chroma subsampling field to equal the
  sequence header's `chroma_sample_position`, and without a colour
  description in the sequence header the colour fields SHOULD take the
  default values. A 4:2:0 track with chroma sample position 1 (vertical)
  and no colour description therefore gets the full string ending in
  `.0.111.01.01.01.0`, which CoreAV prints. The pinned oracle omits the
  optional fields, and omitted fields mean chroma subsampling `110`, so its
  string states position 0: an oracle error. The oracle gives position 2
  (co-located) without a colour description the same short string; no
  record covers that case, which still fails.
- Corpus scope: as for KD-FF9-AV1-DEFAULT-SUFFIX, with its own conditions
  in the twin and its own evidence, `av1_chroma_position` in
  `scripts/oracle_kd_mkv.py`.

## Differences and limitations not set aside

These notes describe remaining corpus differences and constructed cases
that expose CoreAV limitations. They do not mask differences in
`run.py keys`, and the measured agreement rates still count them as failures.

- **EPG packets.** An EIT transport packet can finish several sections
  (ETSI EN 300 468 5.2.4; ISO/IEC 13818-1 2.4.4.2). CoreAV lists every
  complete section once. FFmpeg can list only the last one completed by
  a packet and repeat it when a later packet completes none. CoreAV does
  not discard a complete section or invent a repeat to match this. Once
  the packet counts differ, positional comparison also differs on the
  packets after that section.
- **Padding of a first Matroska block.** `CodecDelay` and a block's
  `DiscardPadding` each name samples a decoder discards (RFC 9559
  5.1.4.1.25 and 5.1.3.5.7). When the first block of a track with a codec
  delay also has padding, CoreAV's Skip Samples side data on that packet
  counts both; the pinned ffprobe keeps the delay and drops the padding.
- **Padding of a laced Matroska block.** RFC 9559 5.1.3.5.7 places a
  block's `DiscardPadding` at the end of the block when positive and at
  its start when negative. CoreAV takes it from the last frames of a lace,
  or from the first, each frame at most its own samples, so the samples
  trimmed are the padding, capped at the lace's. The pinned ffprobe lists
  the whole padding on every frame of the lace and trims each decoded
  frame by it.
- **Opus that states another input rate.** Opus decodes at 48 kHz
  whatever input rate its track and `OpusHead` state (RFC 7845 5.1), and
  both CoreAV and the pinned ffprobe count `CodecDelay` and
  `DiscardPadding` at 48 kHz. With a stated 24 kHz, a first block at 0
  and 6.5 ms of delay, the pinned ffprobe starts the stream at 0.006 s;
  CoreAV starts it at 0, its first block's timestamp and the first sample
  played.
- **Implicit AAC extensions.** ADTS and LATM configurations can state
  AAC LC while raw data blocks carry SBR or parametric stereo (ISO/IEC
  14496-3 1.5.1.1, 4.6.18 and 8.6.4). The bounded header reader detects
  some SBR payloads but does not decode arbitrary raw data blocks or
  parametric stereo. It leaves the decoded profile, sample rate or channel
  layout unknown where the configuration cannot establish them, rather
  than assuming that a mono core stays mono. Without a stored audio
  configuration, MIME strings depend on the same profile information.
- **AAC SBR suffix false positives.** In the MPEG-TS `coreav ffprobe`
  listing, a plain AAC LC frame's data payload can end with bytes that
  look like an SBR extension. The suffix scan does not establish that
  these bytes begin an actual SBR fill element. Repeated matching payloads
  can therefore make CoreAV report HE-AAC and double the sample rate.
  This affects the ADTS path on main and the LATM path in
  coreav-dev/coreav#153, which uses the same scan after extracting the
  raw AAC block from LOAS.
  The [reviewer's constructed case in coreav-dev/coreav#162](https://github.com/coreav-dev/coreav/pull/162#issuecomment-6547397871)
  uses mono LC configuration `13 88` and raw block
  `00 00 00 04 00 1b 16 80 07`: a silent single-channel element, a data
  stream element with three payload bytes, and `ID_END`, with no SBR fill
  element. The native LC decoder produces 1,024 silent samples, but the
  scan matches; repeating the block in 16 frames makes the rate decision
  select 44,100 Hz instead of 22,050 Hz. This false positive has been
  reproduced only on a constructed stream. It is a CoreAV limitation,
  not an oracle error, and cannot exclude any B3a comparison.
- **AAC average bit rates.** Neither ADTS nor LATM states an average bit
  rate for a variable-sized stream. CoreAV averages the frames its bounded
  head read sees; FFmpeg's analysis can stop at a different frame. These
  estimates can differ without a sample size or sample rate being wrong.
- **Subtitles in fragmented files.** The pinned ffprobe gives some subtitle
  tracks of fragmented files the length of the longest track and others
  their own, and no rule was found that separates them. CoreAV compares the
  sums of the tracks' sample durations, without the gaps between fragments,
  so some lengths differ.
- **Read intervals in Matroska files with times below 0.** FFmpeg gives the
  first pictures of some such files no time, or a time 1 ms off the stored
  one, and counts an interval such as `%+0.2` from a later start. CoreAV
  counts from the stored times, so its interval ends earlier: by 7 to 11
  packets where the times start up to 50 ms below 0, and by more where they
  start further below.
- **Estimated base frame rates.** An irregular timestamp sequence need
  not have one base frame rate. CoreAV estimates it from a bounded decode
  timestamp window, using the signalled clock when no standard rate fits.
  FFmpeg's estimator can choose another rate. Neither estimate replaces
  the stored timestamps; no container clause chooses between them.
- **Packet durations and level of a browser's VP9 recording.** In a
  fragmented MP4 recorded by Chrome, each `trun` box states its samples'
  durations (ISO/IEC 14496-12 8.8.8), and the `vpcC` box states level 0.
  CoreAV prints both as stored: packets of 921 to 1,977 ticks and the MIME
  codec string `vp09.00.00.08`. The pinned ffprobe prints 1,000 ticks or
  no duration for the packets, and `vp09.00.21.08`, a level that the file
  doesn't state.
- **Cover picture positions in a compressed movie.** A cover picture's
  bytes are stored inside the movie box. When that box is compressed
  (QuickTime `cmov`, [`design/compressed-movie.md`](design/compressed-movie.md)),
  the picture has no position in the file. The pinned `ffprobe` (black
  box) prints the picture's offset inside the inflated movie box as its
  packet's `pos`. In the file, that offset falls on other bytes (inside
  `mdat`, on a synthetic file with three pictures). CoreAV lists those
  packets without a position. Track packets keep their file positions in
  both.
- **Highlight metadata as chapters.** Some movies store highlight times
  in an `HMMT` user-data atom rather than in a referenced chapter track or
  a `chpl` list. FFmpeg prints a chapter from that atom. CoreAV reads the
  documented QuickTime chapter and Nero chapter formats, and leaves this
  proprietary atom uninterpreted. The chapter formats' specifications do
  not settle the semantics of `HMMT`; this is unsupported metadata, not a
  claim that FFmpeg's interpretation is wrong.
