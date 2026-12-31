# The compatibility command: `coreav ffprobe` and `coreav ffmpeg`

Status: Proposed

Image and raw-video output is specified separately in [Image and raw video output](frame-output.md). It adds PNG, BMP, rawvideo and YUV4MPEG2 defaults for their output extensions, image2 naming and frame selection, without changing stream-copy defaults for other containers.

Roadmap step 1 and an earlier change: a command that accepts the common `ffmpeg`
and `ffprobe` invocations of the jobs CoreAV does natively, and refuses
every option it does not implement with a clear error, so that an
unsupported command never runs with different behaviour.

This note is written in the pull request that builds the **command-coverage
set**, before any of the command exists. It records the set, the
vocabulary step 1 implements and the bars, so that none of them can be
chosen after a result is seen.

## The command-coverage set

[`commands-v1`](../../tools/compat-corpus/commands-v1/README.md): 1,147 real
invocations from 894 Stack Overflow answers, with their sources, the rules
that chose them, and the licence of each answer. Its README has the
composition; this note has what the set is used for.

Three labels, from `tools/compat-corpus/classify.py`: `native` (step 1
must run it), `out-of-scope` (step 1 must refuse it) and `unusable` (the
line was cut short, or a value was never expanded; outside the bars).

## What step 1 is

The jobs of roadmap step 1: `ffprobe` stream and format output, and
`ffmpeg -c copy` with seeking, trimming, concatenation, segmenting, HLS
and stream selection. Every one of them has a CoreAV command behind it:
`probe`, `clip`, `split`, `join`, `remux`, `sanitize`,
`extract-audio` and `hls`, each with the fixture oracle B3b names. So
`native` means a job that exists, and B2 and B3b promise nothing that has
to be built first — what step 1 builds is the compatibility surface over
them.

## Step 1's vocabulary

What `native` means, option by option. Anything not here is refused.

**`coreav ffprobe`**

| | |
|---|---|
| With a value | `-i`, `-v`, `-loglevel`, `-of`, `-print_format`, `-output_format`, `-show_entries`, `-select_streams`, `-read_intervals`, `-f` |
| Flags | `-show_format`, `-show_streams`, `-show_chapters`, `-show_programs`, `-show_packets`, `-show_frames`, `-show_error`, `-count_packets`, `-count_frames`, `-hide_banner`, `-pretty`, `-sexagesimal`, `-nostdin` |
| Writers (`-of`) | `json`, `default`, `compact`, `csv`, `flat` |
| `-show_entries` sections | `format`, `stream`, `packet`, `frame`, `chapter`, `program`, `format_tags`, `stream_tags`, `packet_tags`, `frame_tags`, `chapter_tags`, `program_tags`, `stream_side_data`, `frame_side_data` |
| Demuxers (`-f`) | `mov,mp4,m4a,3gp,3g2,mj2`, `matroska,webm`, `mpegts` |

**`coreav ffmpeg`**, stream copy and the native encodes described below

| | |
|---|---|
| Codec options | `-c`, `-codec`, `-vcodec`, `-acodec`, `-scodec`, with any stream specifier. The value is `copy`, or a native encoder described below in a build that provides it |
| With a value | `-i`, `-ss`, `-sseof`, `-t`, `-to`, `-map`, `-map_metadata`, `-map_chapters`, `-movflags`, `-f`, `-loglevel`, `-v`, `-segment_time`, `-segment_format`, `-segment_list`, `-hls_time`, `-hls_list_size`, `-hls_segment_filename`, `-hls_playlist_type`, `-safe`, `-fflags`, `-avoid_negative_ts`, `-reset_timestamps`, `-max_muxing_queue_size`, `-threads` |
| Flags | `-y`, `-n`, `-an`, `-vn`, `-sn`, `-dn`, `-hide_banner`, `-nostdin`, `-copyts`, `-start_at_zero`, `-ignore_unknown`, `-shortest`, and `-xerror` with `-f null` |
| Frame-output values | `-frames:v`, `-vframes`, `-update`, `-r`, `-pix_fmt` and, for raw video, `-s`, within the limits in [frame-output.md](frame-output.md) |
| Demuxers (`-f` before the first `-i`) | `concat`, `mov,mp4,m4a,3gp,3g2,mj2`, `matroska,webm`, and the aliases FFmpeg matches against those names: `mp4`, `mov`, `m4a`, `3gp`, `matroska`, `webm`. **Not** `mpegts`: `coreav probe` reads transport streams, no writer of step 1 does |
| Muxers (`-f` after it) | `mp4`, `ipod`, `matroska`, `webm`, `hls`, `segment`; builds with a decoder backend also write `image2`, `image2pipe`, `rawvideo` and `yuv4mpegpipe`. Matroska/WebM support is described in [Matroska output](mkv-write.md) |
| Containers written | MP4, M4A, Matroska (`.mkv`, audio-only `.mka`), WebM, HLS (`.m3u8`), and numbered segments. Builds with a decoder backend also write PNG/BMP images, image sequences, raw video and YUV4MPEG2 |
| `-f null` | the job is a decode without output ([null-output.md](null-output.md)) |
| `-f concat` | the input is a list file, and the job is `coreav join` (`docs/design/join.md`), which takes files sharing a codec configuration |

Matroska AAC copy to MP4 additionally requires the bounded [audio-copy clock qualification](matroska-audio-copy-clocks.md). It preserves a proved 32 kHz, audio-only, full-frame subset and refuses unqualified presentation before staging, without changing native remux timing, selected-video-only commands or ISO copy. This is a copy-clock predicate, not AAC decoder eligibility.

**Refused by design,** although common in the set, each because the job
itself is not native yet: `-vf`, `-af`, `-filter_complex` and `-filter:*` (filtering),
encoder values outside the native encoders described below, `-f lavfi`,
`-loop`, `-ignore_loop`, `-bsf:*`
(bitstream filters), `-ar`, `-ac`,
`-ab`, `-profile:*` but for `-profile:v`,
plain `-b` (use `-b:v` or `-b:a`),
`-async`, `-metadata`, `-strict` other than the
`-2` that changes nothing ([transcode.md](transcode.md)), `-flags`, `-probesize`,
`-analyzeduration`, `-protocol_whitelist`, `-bufsize`, `-maxrate`,
`-pass`, `-vpre`, `-q:*`, `-qscale`, `-framerate`, `-video_size`,
`-pattern_type`, `-metadata:*`, `-id3v2_version`,
`-stream_loop`, `-aspect`, and the informational queries (`-h` with a topic, `-formats`,
`-encoders`, `-decoders`, `-filters`, `-muxers`, `-pix_fmts`,
`-sample_fmts`, `-layouts`, `-sections`, `-version`).

One encode is taken since: in a build with a decoder backend, a command
line that encodes the video with `libx264`, and also its audio with
FFmpeg's `aac` (`-c:a aac`, `-b:a`), or in a build with the `libopus`
feature with `libopus` (`-c:a libopus`, `-b:a`), with the few options
[`transcode.md`](transcode.md) lists under "Through `coreav ffmpeg`", runs
through `coreav transcode`'s pipeline, and its bar is B9 there. The
vocabulary above and the labels of the command-coverage set stay step 1's,
so those command lines remain `out-of-scope` in the set, and B1 holds for
the default build, which has no decoder backend and refuses them. B1 on a
build with a decoder backend needs those lines relabelled first, a change
to `classify.py` this step does not make. A build with the `libopus`
feature encodes a `-c:a libopus` line natively; in any other build such a
line is not native, so it runs FFmpeg outside strict-safe mode ("Fallback
to FFmpeg") and is refused in strict-safe mode, where nothing runs. A
`-c:a aac` line is encoded natively in every build with a decoder
backend, its `aac` encoder the `ffmpeg` program run as a process of its
own (`coreav transcode --audio aac`), so strict-safe mode refuses every
such line before the input is read.

An encode with `libx264` also writes FLV (`.flv`, `-f flv`), and takes `-re` before its one input file ([flv-output.md](flv-output.md)). When a command with `-re` is stopped before its end, it leaves no output, where FFmpeg leaves the part it has written.

Native H.264 output accepts `-b:v`, `-crf`, `-g`, `-preset` and `-s` within the transcode pipeline's limits, and in MP4 `-ss` and an output `-frames:v` or `-t` ([transcode.md](transcode.md), "Seeks and output limits"). The frame-rate mode option `-vsync` accepts only `0` or `passthrough`; other values still fall back or are refused in strict-safe mode.

Headerless audio output accepts `-f f32le` and `-f s16le`, their matching PCM codecs, and stdin/stdout descriptors through the [registered raw audio pipeline](raw-audio-pipes.md). Decoder eligibility distinguishes exact and conformance-only paths, while downmix, rate conversion and packing always require exact registration. Unregistered stages keep the fallback and strict-safe exit 4. [Bounded standalone WAVE PCM input](wav-pcm-source.md) reuses the existing parser's validated data spans; probing support alone never grants source eligibility.

Raw `s16le` input from a pipe or a regular file also encodes to MP3 on standard output, frame by frame while the input arrives ([transcode.md](transcode.md), "MP3 while the input arrives"). Every refusal comes before the first read, so the fallback still gets the whole pipe.

[Bounded standalone FLAC input](standalone-flac-pcm.md) supports known-length 16/24-bit mono/stereo to unchanged-rate/channel raw S16/F32. Its source loader reuses the metadata walk and retains the complete encoded payload under existing caps. A two-phase audio API validates integrity before publication and emits the same immutable bytes; it does not buffer a decoded file or relax decoder eligibility.

[Integer WAVE-to-WAV output](wave-pcm-wav-output.md) supports file input and output with unchanged mono/stereo channels and sample rate, using S16 output by default or explicit `pcm_s16le`. It preserves complete pinned WAV bytes, including the encoder tag. Other input metadata requires `-map_metadata -1`; changed channels/rates, float sources, timing and WAV pipes retain fallback.

Builds with a decoder backend also accept explicit `-c:v ffv1` for one progressive 8-bit planar YUV stream into `.mkv`. The encoder is native and adds no pixel conversion. Other selected streams require explicit exclusion. RGB, higher bit depths, changing geometry, transformations, trim and rate-control options are not native. The [FFV1 design](ffv1-encode.md) defines slice alignment, resource limits and exact decoded-pixel verification. Existing strict-safe and announced fallback rules are unchanged.

Builds with a decoder backend also accept the image and raw-video output described in [frame-output.md](frame-output.md): `-c:v png`, `bmp` or `rawvideo`, `-f image2`, `image2pipe`, `rawvideo` or `yuv4mpegpipe`, `-frames:v`/`-vframes`, `-update`, output `-r` that only drops frames, `-pix_fmt` for the decoded format, or `rgb24` or `bgr24` in raw video, and `-s` for raw video at the size it has. Their extension defaults are limited to `.png`, `.bmp`, `.yuv` and `.y4m`. Builds without a decoder backend still refuse these jobs. The historical command-coverage labels stay unchanged.

Every refused option or property is **named** in the error, and the exit status is non-zero. A
refused command never runs differently: in strict-safe mode it is refused,
and otherwise it runs FFmpeg itself and says so ("Fallback to FFmpeg").

Three option meanings the set makes unavoidable, pre-registered here so
the implementation does not get to choose later:

- **`-ss` before `-i` is input seeking, after it output seeking.** Both
  are in the vocabulary, and with `-c copy` the two produce different
  files. FFmpeg's semantics are the bar in both positions for the range a
  command names (where each time counts from and what it bounds), not an
  opinion of ours. What is written for that range is `coreav clip`'s,
  judged by the clip oracle ("Times" under `coreav ffmpeg`). Input-seek copy additionally uses [exact packet-timeline admission](input-seek-copy.md): unsupported pre-roll, audio, composition offsets or fractional bounds refuse before publication or retain original-argument fallback. Native `coreav clip` and output-only seeking keep their own behavior.
- **`-map` takes FFmpeg's selector grammar**: `FILE[:TYPE[:INDEX]]`,
  `FILE:m:KEY[:VALUE]` for a metadata tag, and a leading `-` to remove
  from what earlier `-map` options selected. Order matters, and a negative
  selector is a subtraction from the set selected so far. The set uses all
  three forms.
- **`-c copy` is only legal when the output container can carry the
  stream's codec.** The classifier reads extensions, not codecs, so a
  native command may still be one FFmpeg itself refuses for the fixture it
  is given (VP8 into MP4). The runner therefore picks, per command, a
  fixture that command can take — the container pair its `-f` and
  extensions name, and the streams its `-map` selectors need, which for
  `-map 0:a:3` means four audio streams and for
  `-map 0:m:language:eng` a language tag — and reports any command for
  which no such fixture exists rather than counting it against a bar.

## The bars, pre-registered

The [next ffprobe validation arm](../measurements/compat-ffprobe/round9-plan.md)
registers its method separately. It changes none of the bars below.

Measured over `commands-v1`. Every command's placeholders are
filled by the runner with a fixture or corpus file, which is why the set
holds the option sequence and not the names an answer happened to use.

| | Bar |
|---|---|
| **B1 Refusal** | **100%** of `out-of-scope` commands exit non-zero, name the option or property that is not supported, and write no output file. One command that runs instead of refusing fails the bar |
| **B2 Acceptance** | **100%** of `native` commands run to success on a substituted fixture the command's container pair can carry |
| **B3a ffprobe agreement** | for each key a `native` `ffprobe` command prints, CoreAV's value equals the pinned `ffprobe`'s, after the documented known divergences, on **at least 98% of the files** that key appears in (the probe command's denominator), and on 100% of the generated fixtures |
| **B3b ffmpeg output** | the output file of a `native` `ffmpeg` command passes the existing oracle of the job it is — clip, split, join, remux, sanitize, extract-audio, HLS — at those oracles' own bars: 100% of the fixtures |
| **B4 Speed** | per command, the median per-input ratio against the same FFmpeg command is **at most 1.00**, overall and per class (`ffprobe`, copy-write), with the confidence interval reported. A claim that CoreAV is faster needs the interval's upper bound below 1.00 |
| **B5 Vocabulary** | every option appearing in **10 or more** commands of the set is either in the tables above or in the refused-by-design list above. None may be absent from both, and none may be silently ignored. A test checks it against the committed set, in both directions: the note may not name an option the classifier does not know either |
| **B6 Guard** | the set runs in CI on the generated fixtures on every change, and the speed bar has a regression guard |

**Where the bars stand.** In the last round
(`docs/measurements/compat-ffprobe.md`, round 7) B1 is met, B2 and B3a
are missed, and B4 was last measured in round 3 (met) and not run again on
this code. B3a now misses on the
corpus only: the fixtures print byte-identical output for every command
that runs, in all three containers (100%, with the runs a recorded known
divergence explains set aside), but on the corpus 9 of 101 ISO base media
keys and 35 of 157 MPEG-TS keys agree on fewer than 98% of files
(Matroska and WebM: 0 of 101). On the development files alone, 9 of 101
ISO base media keys and 6 of 157 MPEG-TS keys are below 98%; the MPEG-TS
work measured in round 6 generalized, taking the held-out count from 62
to 35 while the development count stayed at 6.
B2 misses on refusals by design (the
commands without a section, intervals that need a seek) and on the
fixtures CoreAV rejects, not on wrong values, so it does not gate the
label. B3b is checked on the fixtures for the `commands-0.1.0` commands:
R3 on the fixtures is met and gated in CI for every `ffmpeg` shape of the
set, each run natively on at least one fixture of each family it takes,
the clips of audio alone (C15, C19) included ("`coreav ffmpeg`" below).
R3 on the held-out draw, and B3b over `commands-v1`, are not yet measured.
The bars stay as registered. Until
B3a is met, `coreav ffprobe` is labelled experimental where users see it
(its help and `coreav --help`), with these numbers; the label goes when a
later round, run on new code, meets B3a.

**What the set does not reach.** The vocabulary is wider than the set
exercises: seventeen of its options appear in no native command of
`commands-v1`, among them every `-hls_*` option, `-sseof`, `-copyts`,
`-shortest` and `-segment_list`, and only a few commands use
`-f segment`. B2 and B3b therefore measure part of the
vocabulary, and the rest is covered by the generated fixtures of the
existing oracles, as `coreav hls` and `coreav split` already are. The set
measures reach, not completeness.

**The composition is a fact, not a bar.** 66.0% of the usable `ffprobe`
commands and 8.1% of the usable `ffmpeg` commands are native, which
follows from the committed set and the vocabulary above and is known
today. The two floors below only guard against the vocabulary narrowing
later: the native share of `commands-v1` may not fall below **60%**
for `ffprobe` or **7%** for `ffmpeg` without a reason in this note. Both
floors sit a few records below today's share, so that one command
relabelled by a correction is not a failure while a vocabulary narrowed
by several is.

Widening the vocabulary relabels commands in the committed set.
`tools/compat-corpus/tests/` recomputes every label from `classify.py` and
fails when the file disagrees, so a widening shows as a diff of
`commands.jsonl` in the pull request that makes it, and the reach numbers
above move with it in this note.

## Decisions

- **Answers, not questions.** A question's command is often the broken one
  the asker is asking about. An answer scoring 1 or more is one the site's
  readers endorsed, which is what a compatibility command must accept.
- **The whole `ffprobe` tag, the top 500 of `ffmpeg`.** The `ffprobe` tag
  is small enough to take entirely, so that stratum has no selection at
  all. The `ffmpeg` tag is not, and taking its highest-voted questions is
  the one ordering that does not require a judgement about what matters.
  Rejected: filtering the `ffmpeg` stratum to questions about copying,
  which would have made the reach number meaningless.
- **File names are replaced by placeholders.** A coverage set is about
  which options are combined; the names are examples and every run
  substitutes a file anyway. It also keeps the committed set clear of
  whatever a name in a post held, and merges two records that differ only
  in a file name. Rejected: keeping the names, which made a Windows path
  mangled by POSIX word-splitting look like a real invocation.
- **One classifier, in code, committed with the set.** Rejected: labelling
  by hand, which cannot be rechecked when the vocabulary widens.
- **`unusable` is a line that cannot be run**: cut short by the
  extraction, or holding a value no shell expanded. An invocation that
  real FFmpeg itself refuses — no output file, an informational query — is
  `out-of-scope`, because refusing it clearly is exactly what the
  compatibility command has to do.
- **The set is committed under the repository's own terms,** because what
  it holds is option sequences rather than anything an answer's author
  wrote: see `tools/compat-corpus/commands-v1/README.md`, which states the reasoning
  and what reversing it costs.
- **A snapshot is a version.** Scores change and answers are edited, so
  the set is frozen as `commands-v1`; a later snapshot is `commands-v2`,
  in the pull request that measures against it.

## FFmpeg 9 stream listings

`coreav ffprobe` prints the pinned oracle's stream vocabulary: the
`multilayer` disposition flag, MIME codec strings for AVC, AAC, AV1,
VP8, VP9, MPEG-4 Part 2, MPEG audio, Vorbis, AC-3, E-AC-3, Opus and FLAC,
HEVC view fields, and the Dolby
downmix metadata of the first audio frame. Decoder-only `refs`,
`closed_captions` and `film_grain` are no longer printed. MIME strings
use RFC 6381, the WebM container guidelines, and the AV1 and VP codec
ISOBMFF bindings. AAC uses the configuration's initial audio object
type, not a profile inferred after decoding an implicit extension. A VP9 stream
without a configuration record uses the first level whose picture size,
sample rate, bit rate and edge limits cover the known stream values
([VP9 levels](https://www.webmproject.org/vp9/levels/)); this is a
listing estimate, not a check of every level constraint of every frame.
The sample rate counts only a stated average frame rate: `r_frame_rate`
can be a guess from the time base, such as the 1,000 a second of a
variable-rate Matroska stream's millisecond tick.
VP8 and VP9 ISO sample entries share the
[`vpcC` pixel-format reader](https://www.webmproject.org/vp9/mp4/):
bit depth and chroma subsampling select the planar format; full range
is reported separately as `color_range`, not as a JPEG pixel format.
Dolby downmix fields come from ATSC A/52's extended bitstream information
or E-AC-3 mixing metadata; absent metadata prints zero, not inferred
speaker gains. An AC-3 alternate-syntax field that the channel mode
leaves without a defined meaning (A/52 Annex D 2.3.1.2 to 2.3.1.6: the
preferred downmix below three channels, a centre level without a centre
channel, a surround level without surround channels) also prints zero.

AV1 strings keep the sequence's level index (including 31, maximum
parameters) and append all optional fields together when they differ
from the defaults. Raw colour code points, including explicit 2/2/2,
come from the sequence header unless an ISO `nclx` box overrides them,
as the [AV1 binding section 5](https://aomediacodec.github.io/av1-isobmff/#codecsparam)
requires. Some pinned-oracle strings disagree with these requirements.
The known-divergence note records them; one generated fixture has an
exact-pair exception backed by its `nclx` bytes, with a stale-exception
gate that fails when the oracle starts agreeing. It excludes no corpus
file or other field from B3a.

AVC and HEVC Annex B extradata lengths include the retained parameter
sets with four-byte start codes and their intervening padding. Every
MPEG-TS access unit carries its PES identifier as packet side data,
including further audio frames of one PES packet and the EOF flush.
ISO base media packets keep the decode durations in `stts` and `trun`,
even when the stream has composition offsets.

A Matroska or WebM Opus track plays at 48 kHz, which `sample_rate` states
whatever the track's `SamplingFrequency`. FFmpeg writes the rate of the
encoder's input there, which `OpusHead` states too (RFC 7845 5.1); CoreAV
writes 48,000 ([mkv-write.md](mkv-write.md)).

Matroska and WebM list the samples a decoder discards as Skip Samples
packet side data (RFC 9559): a track's `CodecDelay` on its first packet,
a block's `DiscardPadding` from its last frames, or from its first when
negative, each frame at most its own samples, each rounded to the nearest sample at the rate the decoder outputs (48
kHz for Opus, RFC 7845 5.1; the output sampling frequency, which SBR
doubles, RFC 9559 5.1.4.1.29.2). The frames of a block with end padding
wait for its last frame without their payloads, each read when its frame
is listed. An audio stream with a codec delay
starts at its first block's own timestamp, the first sample played,
while its packets keep the presentation times the delay moves earlier. One
whose first block is before 0 starts at that packet's presentation time
instead, as in FFmpeg. The file starts where its first audio or video stream
does; a subtitle sets the start only where it is less than one second
earlier, as in ISO media, and not before 0.

## The 0.1.0 command set

### ffprobe round 8 measurement plan (historical)

Round 8 remeasures B3a on the same 1,315 files as round 7 with the
shared FFmpeg oracle pin. Both the base and candidate binaries use that
oracle, so changes in the oracle are not counted as candidate gains.
Every key is reported by container and by development or held-out part,
including keys newly printed by the oracle. The bar remains 98% per key;
known divergences name their reason rather than lowering it. MPEG-TS
held-out inputs inspected during this work are no longer independent
validation, and the report will say so.

B4 is remeasured on its registered selection of up to 20 held-out files
per container (20 ISO base media, 20 Matroska/WebM and 17 MPEG-TS) and
the native ffprobe commands of commands-v1, five alternating timed pairs
after one untimed pair. The fixed host class is a GCP c4-standard-8 with
SMT disabled, with both tools on the same pinned core. Before the B4
arm, FFmpeg/FFmpeg and CoreAV/CoreAV calibration arms must each have an
overall median ratio in [0.98, 1.02], with a bootstrap 95% interval that
contains 1.00. A failed calibration voids the host, not the bar. A failed
or timed-out command has no speed ratio and is counted separately.
The B4 bar remains at most 1.00 per command, overall and per container;
the report includes the 95% intervals and the share of pairs below 1.00.
Calibration uses the first selected input of each container with
`-show_format -show_streams` and with `-show_packets`, five timed pairs
after one untimed pair per arm and command.

The [round 9 plan](../measurements/compat-ffprobe/round9-plan.md) fixes the
B4 runner corrections before measurement. `speed.py run --oracle-bin DIR
--cpus CPU` verifies the shared oracle pin and each selected file's size
and SHA-256, pins one CPU, and requires both calibration arms to pass
before running B4. On the registered Linux host, a process-exit descriptor
provides an event-driven 600-second deadline, followed by a blocking reap;
no timeout polling sleeps enter successful timings. Failed calls
retain both exit statuses and their phase, but have no ratio. Strict-safe
refusal records are counted separately from executed fallbacks; an
execution or an unreadable fallback record invalidates the native arm.

`speed.py report` keeps the median over command/input ratios, but draws
whole files with replacement within each container for every group's
95% interval: 10,000 draws, seed 0, percentile positions 249 and 9,749.
Each drawn file carries every contributing command ratio, including
repeated draws of the same file. Calibration retains its median over the
30 alternating call ratios and draws whole files without container
strata. Every reported group gets an interval unless
it has no ratios. Missing or failed eligible pairs and unmeasured groups
prevent a clean B4 verdict. The versioned result format rejects historical
unversioned results rather than re-scoring them. The R4 runner and its
historical reporting rules are unchanged.

The future [B4 round 10 plan](../measurements/compat-ffprobe/round10-plan.md)
registers a separate [counterbalanced calibration](b4-calibration.md),
outside-timer telemetry and committed synthetic coverage checks. It
explicitly changes calibration files, repetitions, point statistic and
interval confidence, plus conditioning and execution order. The product
bars, predicates, command/input selection, estimator, 95% intervals and
whole-process timing stay unchanged. The paragraphs above remain the
round 9 method, not an algorithm for re-scoring it.

Release 0.1.0 does not wait for B2, B3a and B3b over the whole vocabulary.
It ships the commands that upload and preprocessing pipelines run most, the
`ffprobe` listings and the `ffmpeg -c copy` jobs, as **`commands-0.1.0`**, and
holds them to the bars below. This section is written before any run of a
0.1.0 command, and the bars above stay as registered for everything the
set leaves out.

### The set

[`commands-0.1.0/commands.json`](../../tools/compat-corpus/commands-0.1.0/commands.json), derived
from the native commands of `commands-v1` by
[`release_set.py`](../../tools/compat-corpus/release_set.py). `tools/compat-corpus/tests/`
derives it again and fails when the committed file, or a number or row of
this section, differs from what the script derives.

- **Shape.** Each native command is reduced to what it asks the tool to do.
  For `ffprobe`: the sections it asks for (`-show_format`, `-show_streams`,
  `-show_chapters`, `-show_packets`, and each section named by
  `-show_entries`), the writer, and whether it selects streams. For
  `ffmpeg`: the job (a copy, `-f concat`, `-f segment`, `-f hls`), the seek
  and whether it comes before or after `-i`, an end (`-t` or `-to`), the
  streams kept (all, audio only, video only), and `-map`, `-movflags`, the
  timestamp options and the metadata options as one feature each. Left
  out: what does not change the output (the log level, `-y`, `-hide_banner`,
  `-threads`, the order of the options, `-i INPUT` against a bare input), and
  the details within a feature (the times, the stream indexes, a writer's
  settings, the `-show_entries` keys), which the entry's commands still
  carry. The streams kept are those the command selects (FFmpeg's automatic
  selection, `-map`, `-vn`, `-an`, `-sn`) and copies, so `-c copy` and per-type
  copies of what it selects are one shape. A command that selects a stream
  type it does not copy (`-i INPUT -acodec copy OUTPUT` selects video too)
  would encode that stream, so it is a copy only on an input without that
  type: the file records the types per command (`input_without`), and a run
  gives such a command only inputs that have none of them.
- **Eligible.** A native command the command refuses by design is not
  eligible: the four that ask for no section and print only the summary on
  standard error, and `-read_intervals 999999`. They hold 17 of the 253
  native command-and-answer pairs.
- **The cut.** Shapes are ranked by the command-and-answer pairs that use
  them. The set is the smallest prefix of that ranking that reaches 80% of
  the eligible pairs, with whole ties: a shape used as often as the last one
  taken is taken too, so that the order of the shapes' names breaks no tie.

**Result:** 33 shapes, holding 133 of the 167 eligible native commands and
202 of their 236 command-and-answer pairs (85.6%), which is 79.8% of all 253 native pairs.
The 34 shapes below the cut hold one pair each and are listed in the file
(`not_selected`). The cut fell inside the tier of shapes used twice; taking
the whole tier makes 33 shapes where a cut at the first shape over 80%
would have made 27 and left out six shapes as common as the last one taken.

| | Tool | Job | Inputs | Pairs | Shape | Most used command |
|---|---|---|---|---:|---|---|
| C01 | ffmpeg | `remux` | MP4/MOV, Matroska/WebM | 33 | job:copy, streams:all | `-i INPUT -c copy OUTPUT` |
| C02 | ffmpeg | `join` | MP4/MOV | 31 | job:concat, streams:all | `-f concat -i INPUT -c copy OUTPUT` |
| C03 | ffmpeg | `remux` | MP4/MOV, Matroska/WebM | 14 | job:copy, map, streams:all | `-i INPUT -c copy -map 0 OUTPUT` |
| C04 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 12 | entries:stream, select_streams, writer:default | `-v error -select_streams v:0 -show_entries stream=avg_frame_rate -of default=noprint_wrappers=1:nokey=1 INPUT` |
| C05 | ffmpeg | `clip` | MP4/MOV | 10 | end, job:copy, seek:output, streams:all | `-i INPUT -ss 0 -t 120 -c copy OUTPUT` |
| C06 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 8 | format, streams, writer:json | `-v quiet -print_format json -show_format -show_streams INPUT` |
| C07 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 6 | select_streams, streams, writer:default | `-v quiet -show_streams -select_streams v:0 INPUT` |
| C08 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 6 | streams, writer:default | `-show_streams INPUT` |
| C09 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 6 | entries:format, writer:default | `-v error -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 INPUT` |
| C10 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 5 | entries:stream, select_streams, writer:csv | `-loglevel error -select_streams a -show_entries stream=codec_type -of csv=p=0 INPUT` |
| C11 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 5 | entries:stream, writer:default | `-v error -show_entries stream=codec_name INPUT` |
| C12 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 5 | format, streams, writer:default | `-show_streams -show_format INPUT` |
| C13 | ffmpeg | `extract-audio` | MP4/MOV | 5 | job:copy, streams:audio | `-i INPUT -vn -c:a copy OUTPUT` |
| C14 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 5 | entries:format, writer:csv | `-i INPUT -show_entries format=duration -v quiet -of csv=p=0` |
| C15 | ffmpeg | `clip` | MP4/MOV | 4 | end, job:copy, seek:output, streams:audio | `-i INPUT -ss 00:02:54.583 -t 300 -acodec copy OUTPUT` |
| C16 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 4 | streams, writer:json | `-of json -show_streams INPUT` |
| C17 | ffmpeg | `remux` | MP4/MOV, Matroska/WebM | 4 | job:copy, streams:video | `-y -i INPUT -vcodec copy OUTPUT` |
| C18 | ffmpeg | `clip` | MP4/MOV | 3 | end, job:copy, seek:input, streams:all | `-ss 60 -i INPUT -to 70 -c copy OUTPUT` |
| C19 | ffmpeg | `clip` | MP4/MOV | 3 | end, job:copy, seek:input, streams:audio | `-ss 3 -i INPUT -t 5 -c:a copy OUTPUT` |
| C20 | ffmpeg | `extract-audio` | MP4/MOV | 3 | job:copy, map, streams:audio | `-i INPUT -map 0:a -c copy OUTPUT` |
| C21 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 3 | entries:stream, select_streams, writer:flat | `-v error -of flat=s=_ -select_streams v:0 -show_entries stream=height INPUT` |
| C22 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 3 | entries:stream, select_streams, writer:json | `-v error -select_streams v -show_entries stream=width,height -of json INPUT` |
| C23 | ffmpeg | `remux` | MP4/MOV, Matroska/WebM | 3 | job:copy, movflags:faststart, streams:all | `-i INPUT -c copy -movflags +faststart OUTPUT` |
| C24 | ffprobe | `probe-packets` | MP4/MOV, Matroska/WebM, MPEG-TS | 3 | packets, writer:default | `-i INPUT -show_packets` |
| C25 | ffmpeg | `extract-audio` | MP4/MOV | 2 | job:copy, map, metadata, streams:audio | `-i INPUT -acodec copy -map 0 -map_metadata 0:s:0 OUTPUT` |
| C26 | ffmpeg | `remux` | MP4/MOV, Matroska/WebM | 2 | job:copy, map, streams:all, timestamps | `-fflags +genpts -i INPUT -c:v copy -c:a copy -c:s copy -map 0 OUTPUT` |
| C27 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | chapters, writer:json | `-hide_banner INPUT -print_format json -show_chapters -loglevel error` |
| C28 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | entries:stream, entries:stream_tags, select_streams, writer:json | `-select_streams v:0 -show_entries stream=width,height:stream_tags=rotate -of json INPUT` |
| C29 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | entries:stream, select_streams, writer:compact | `-v 0 -select_streams v:0 -show_entries stream=pix_fmt -of compact=p=0:nk=1 INPUT` |
| C30 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | entries:stream, writer:csv | `-loglevel error -show_entries stream=codec_type -of csv=p=0 INPUT` |
| C31 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | format, writer:default | `-loglevel quiet -show_format INPUT` |
| C32 | ffmpeg | `split` | MP4/MOV | 2 | job:segment, map, streams:all | `-i INPUT -c copy -map 0 -f segment -segment_time 300 -segment_format mp4 OUTPUT` |
| C33 | ffprobe | `probe` | MP4/MOV, Matroska/WebM, MPEG-TS | 2 | chapters, writer:csv | `-print_format csv -show_chapters INPUT` |

Every command of an entry is measured, not only the most used one: the
file lists them (`commands`), 133 in all, with the `-show_entries` keys
each entry prints (`keys`).

**Containers.** The `ffprobe` entries run on all three container families.
A copy entry runs on the inputs its CoreAV job reads today: `remux` reads
MP4/MOV and Matroska/WebM, and `clip`, `join`, `split` and `extract-audio`
read MP4/MOV. Every output is MP4 or M4A. `-c copy` from a transport stream
is not in `commands-0.1.0`: no CoreAV writer reads MPEG-TS, so that command stays
refused by name (or falls back, below), as does a Matroska input to the
jobs other than `remux`. A command that forces a demuxer (`-f mpegts` before
the input, in C16) means what it means only on files of that family: on an
MP4 file the forced MPEG-TS probe lists no stream at all. The file records
the family per command (`input_container`), and every bar runs such a command
on the fixtures and files of that family alone, which is its denominator.

**What the set leaves out.** No native command of `commands-v1` uses `-f hls`,
so HLS output is not in the set ([hls-output.md](hls-output.md) states what
it covers); `coreav hls` is unchanged. `-f segment` is
in through C32 only. The keys the set prints are not a narrow subset:
C06, C08, C12 and C16 print every format and stream key, C27 and C33 every
chapter key, and C24 every packet key, so the set's keys are every key of
those sections that B3a measures; what drops out is the program keys of
`-show_programs`.

### The 0.1.0 bars, pre-registered

Every run of these bars sets `COREAV_STRICT_SAFE=1`, so a command that is
not native is refused and never handed to FFmpeg ("Fallback to FFmpeg",
below), and sets `COREAV_FALLBACK_LOG` to a file of the run. R1 to R3 keep
the rule that any log line voids the run. R4 implements the registered
[R4 refusal timing-set plan](../measurements/compat-0.1.0/r4-refusal-plan.md)
by excluding only run-observed strict-safe refusals, with coverage
published beside speed.
An executed fallback still voids a native run: it would pass every
comparison by being FFmpeg.

| | Bar | Refines |
|---|---|---|
| **R1 Keys, fixtures** | for each `commands-0.1.0` `ffprobe` command, standard output identical to the pinned `ffprobe`'s on **100%** of the generated fixtures of each container family, after the documented known divergences, as B3a sets them aside | B3a's fixture half, for the 0.1.0 commands |
| **R2 Keys, held-out draw** | for each key the set prints, CoreAV's value equals the pinned `ffprobe`'s on **at least 98%** of the files of the held-out draw below that the key appears in, in each container family | B3a's corpus half: the same comparison and threshold, over the set's keys and a fresh draw |
| **R3 Copy output** | the output of each `commands-0.1.0` `ffmpeg` command passes the oracle of its job (the `Job` column) at that oracle's own rules on **100%** of the fixtures, and on **at least 98%** of the (command, file) pairs of the draw on which the pinned `ffmpeg` runs the same command to success | B3b, which it keeps for the fixtures and extends to the draw |
| **R4 Speed** | per command class (the `Job` column), the median of the per-(command, file) ratios against the same FFmpeg command is **at most 1.00**, in each container family and overall, with the bootstrap 95% interval; a "faster" claim needs the interval's upper bound below 1.00 | B4, per class of the set instead of per command |

**Method.** R1 runs `run.py commands` on the 0.1.0 commands, as B3a's fixture
half does. R2 compares the keys of the two listings of `run.py keys`, as
B3a's corpus half does, counting only the keys the set prints and
counting keys as B3a's rounds count them (keys in at least five files; tag
keys in fewer pooled); a key CoreAV leaves unknown disagrees, and a file
CoreAV rejects disagrees on every key unless `KD-STRICT` explains it, as from
round 5. R3 fills each command's placeholders with a file its container
pair and its `-map` selectors can take and that has none of the stream
types its `input_without` names, as B2 does, and a command no file of the
draw can take is reported, not counted. R4 runs as B4, on the host
registered below: the file in the page cache, one untimed run of each first, then
5 rounds alternating CoreAV and FFmpeg, wall time of the whole process, the
ratio of a pair the median of CoreAV's rounds over the median of FFmpeg's;
an `ffmpeg` command writes its output to the same local file system for
both tools and the file is deleted after each run. R4 takes from each
container family the first 20 draw files of at most 256 MB in the order
`sha256("coreav-compat-r4:" + sha256)`. The report gives, beside each median
and interval, the share of pairs on which CoreAV is faster, the host and
the FFmpeg version, and per-command medians, which are not gated.

**How the tools read the method.** `run.py commands --set 0.1.0` (R1) and
`run.py keys --set 0.1.0` (R2) run each command on the files of its own
families (`containers`, or the command's `input_container` when it forces
a demuxer), a file's family read from its extension, and run both tools
with `GCONV_PATH` naming a directory with no gconv modules and a fallback
log of the run (`tools/compat-corpus/release_round.py`). R1's known
divergences are B3a's: the fixtures `run.py` lists in `SET_ASIDE`, and a
rejection `KD-STRICT` covers as on the corpus. R2 gates a key alone in a
family where it is found in at least five files, and pools the tag keys
found in fewer into one row gated on their occurrences; any other key found
in fewer than five files is reported and not gated, as the rounds' tables
leave it out. As the round's plan registers, a run whose fallback log holds
any line is void, a strict-safe refusal included; the tools count the
refusals among the lines for diagnosis. A run that measured nothing (no
file of the set's families, or none the pinned `ffprobe` reads) exits 3,
never 0, so a missing input cannot pass a bar; and in a run that measured
something, a family given that measured nothing misses (in R1, each of its
(command, family) pairs whose files the pinned `ffprobe` reads none of; in
R2, a family with no file it reads).

`tools/compat-corpus/r3.py` runs R3 on files other than the fixtures. A
file can take a command when its family is the command's, the pinned
`ffprobe` lists none of the stream types `input_without` names, every
`-map` that adds streams selects one, and the maps leave a stream. The
pinned `ffmpeg` runs each such pair first, and only the pairs it runs to
success are counted. The `coreav ffmpeg` binary prints no summary, and
`copy_check.py` needs the writer's summary, so each counted pair runs
through `coreav_cli::ffmpeg::run` in the ignored test
`the_0_1_0_commands_on_listed_pairs`, as the fixture half does, and then
through the binary, which must write the same bytes; a pair passes when
both wrote and `copy_check.py` finds no problem. A refusal, a rejection, a
`-map` the CLI finds empty, or a binary that writes otherwise, fails the
pair. A pair whose output no oracle checks (`copy_check.py` skips the job's
oracle for the clips, segments and joins of a file whose picture size
changes inside the track) is set aside rather than passed when its stream
selection matches FFmpeg's, and its command is unmeasured and misses; a
selection that differs fails it. A command meets R3 when at least 98% of its counted pairs pass, each
spelling of the set counted on its own, as the bar says "each command".
The summary lists every command of the set, including one with no file of
its families, as taken by no file and not counted.

Each `copy_check.py` sequence has its own total deadline, separate from
the 600-second limit on an inner oracle invocation. Its budget is three
times the longest completed sequence in the spent-input calibration,
rounded up to a whole minute, with a 600-second floor: **8,580 seconds**
from the [calibration and sanitized timing records](../measurements/r3-deadline/README.md).
A sequence may contain several selection and oracle checks, so one invocation's limit
is not a valid total for the sequence. The calibration records wall time
inside each check worker and around each complete sequence; worker times
exclude queueing, while sequence time includes it and process startup.
The private copy-check log retains these timing events without changing
the per-pair correctness outcomes or the public R3 counters.
Encode breadth's copy-only commands share this checker entry point, so
they receive the same deadline, timing events and process cleanup. A
checker timeout there is a tooling fault like a checker crash: the command
has no result and voids the run, rather than becoming an oracle disagreement.

The runner gives each checker its own process group. On the registered
Linux host it becomes a child subreaper, kills the group when the checker
exits or times out, reaps the checker first, then reaps its adopted
descendants by group. Concurrent file workers cannot reap one another's
checker groups. A timeout fails all pairs of that sequence as
`copy_check timeout`, even if the checker already wrote a passing report;
stale, missing or incomplete reports remain failures. The known checker
and oracle processes do not start new sessions. A descendant that escapes
the group, or an uninterruptible kernel operation, is outside this
process-group guarantee.
The Linux subreaper setting is process-wide. Orphans left by other child
launchers can remain as zombies until the runner exits. On normal checker
exit, reaping precedes group cleanup, leaving a narrow PID-reuse window
if the PID space wraps between those operations.

`speed.py r4` times R4 and both gate arms: `r4` CoreAV against FFmpeg,
`aa` FFmpeg against itself and `null` CoreAV against itself, the same
command for both sides, on every file of its families that R3's rule lets
take it. The runner pins itself to the CPUs of `--cpus`, so every timed
process runs there; an `ffmpeg` command writes into a scratch directory on
the local disk that is emptied after every run. A pair whose untimed run
fails on either side has no ratio and is reported. A pair is a refusal
only when every CoreAV side exits with the refusal status and writes an
attributed `not_run: strict_safe`, `ran: null` record with its reason, and
every oracle side succeeds without a log. Each invocation gets its own
log, appended to the retained run log after the process exits. No prior
log line can qualify a later pair. Mixed outcomes are failures, never
refusals. On an oracle-failed warm-up pair, a valid CoreAV refusal log is
retained as a diagnostic without voiding the arm. The same complete
invocation predicate applies, including the terminating newline and exact
tool match. Other log events still void the run. A CoreAV failure without
a valid refusal record beside a failed oracle also voids the arm, even
without a log. A timed run that fails or
times out after both untimed runs succeeded makes the run incomplete, which
fails R4 and fails the gate, never passes them on the timings left. `speed.py r4-report --gate` judges the gate on each class's ratios
over the three families, as the gate names "every class's median"; the
families' rows are reported and not gated.
R4 uses the same event-driven process-exit timer as B4, with a 600-second
deadline that kills and reaps an overlong child. Timeout polling sleeps
are not included in the elapsed time. Launch or process-exit descriptor
errors abort R4 rather than becoming ordinary child failures that its
warm-up rule excludes. This corrects the timing method,
not the selection or the bars. Existing R4 reports remain readable with
their stored ratios; reading them does not remeasure or rescore them.
Timings collected with timeout polling cannot substantiate current speed bars.

R4 reports eligible, refused, timed, failed, oracle-failed and unprocessed pair counts,
the share of eligible pairs timed, and refusal counts by reason group and
command. Oracle-failed pairs keep their exclusive outcome and no ratio.
Their `oracle_refusal_pairs` subset and `oracle_refusal_reasons` counts
appear beside speed at every coverage level, separately from refused
pairs. Each distinct diagnostic reason counts once per pair; repeated log
records do not multiply counts. `fallback_log.diagnostic_lines` retains
the separate raw line count. No diagnostic exception applies to null-arm
mixed outcomes or late timed failures. Every median and interval is
accompanied by coverage, and every
registered command is listed even when no eligible file reaches it. The
committed exact-match reason table assigns each refused pair one group;
unmatched reasons and mixed groups on the two null-arm sides use `unknown`.
Duplicate records do not multiply pair counts. The raw log's line counts
remain diagnostics, not refused-pair totals. New results identify this
method as `r4-refusal-coverage-v1`; historical ratios remain readable
without reclassification or rescoring, including their stored log-void
verdicts. An all-refused group is still
unmeasured, not a pass.
The full eligible roster is fixed before execution and written even when
an infrastructure exception aborts the arm. Completed outcomes are kept;
the interrupted pair is failed and later pairs remain unprocessed, never
refused or timed. The eligible total is the sum of those five exclusive
outcomes. The exception still propagates. Both the reporter and host
driver reject an aborted arm or any unprocessed pair, even when completed
ratios meet their bars, and retain the nonpassing public report.

`scripts/compat_r4_gcp.py` runs the R4 host over `scripts/gcp_vm_job.py`:
one on-demand `c4-standard-16` with one thread a core, the three binaries
uploaded, the gate's files (`tools/compat-corpus/round_files.py r4-gate`)
fetched with read-only credentials and their SHA-256 checked, the `aa` and
`null` arms timed, and only when both pass the draw's files
(`r4-draw6`) fetched and the `r4` arm timed, so a failed gate leaves the
draw unread. The VM deletes itself at the time limit and powers itself off
shortly before it, and the script refuses a time limit whose price bound is
above its spend cap (at most the per-task limit). `--rehearsal` puts spent
files (`r4-rehearsal`) in the draw's place and times them whatever the
gate says, so a rehearsal exercises every step.

The driver stages the read-only store credentials in `upload/r2.env` only
while the local job or VM driver runs. Dry runs and build failures leave
no credentials. Exceptions and HUP, INT, QUIT and TERM remove the file,
and each signal keeps its previous effect, including an ignored HUP.
The host job installs its cleanup trap before setup or loading credentials.
SIGKILL, an interpreter crash or a machine restart cannot run cleanup;
`--collect DIR` removes leftover credentials before attempting collection,
even if collection fails. Reports and recovery state remain available.

**The R4 host, registered before the run.** A GCP `c4-standard-16` VM with
SMT off (one thread per core), started through `scripts/gcp_vm_job.py`, the
rest of the VM idle, and both tools' processes pinned to the same four
cores. Before the draw is opened the host passes a calibration gate on
spent files (the first 20 per container family of the spent corpus v1 and
`v1-ts-audio` held-out sets, in the R4 order): an A/A arm (FFmpeg against
itself) and a null arm (CoreAV against itself) over the 0.1.0 commands,
each with every class's median ratio within 0.98 to 1.02 and its 95%
interval containing 1.00. A failed gate is a host fault: the draw stays
closed and the round runs on another VM of the same class. The round's
record names the host class, the CPU model and the gate's numbers before
the draw's results. A shared runner pool does not qualify: its CPU model
varies between jobs.

**The held-out draw.** The ISO base media and Matroska held-out files of
corpus v1 were used for development (rounds 2 to 4), and the MPEG-TS
held-out files of `v1-ts-audio` have been reported from in rounds 5 and 6,
so every one of them is spent. R2, R3 and R4 run on a new `v2-heldout` draw,
operation `compat`, salt `coreav-corpus-v2-heldout-compat:`, held out whole,
under these rules, fixed before any file is fetched:

- **Form:** files unchanged, at most 200 MB.
- **Coverage:** 60 to 100 `real` files of each container family: ISO base
  media (`mp4`, `mov`, `m4v`, `m4a`, `3gp`), Matroska and WebM (`mkv`, `webm`),
  and transport streams (`ts`, `m2ts`, `mts`). At 60 files one file is 1.7%,
  so a key in all of them can miss on one file and meet 98%.
- **Nothing seen before:** a candidate whose SHA-256 is in corpus v1,
  `v1-fmp4-large`, `v1-ts-audio`, `mediarecorder-v1` or draws 1 to 5 is dropped.
- **Diversity:** a file whose structural signature (draw 4's) is already in
  this draw or an earlier one is skipped.
- **Sets and oracle** as the shared corpus rules; files the set's jobs do
  not read stay in the draw for the `ffprobe` bars.
- **The collection runs no measurement:** `ffprobe` is the only tool run over
  the files; no `coreav` command runs on the draw before the round that
  opens it.

The draw is spent by the first round reported from it. A round that misses
a bar is final for that round; a later attempt, on new code, takes a new
draw with its own salt, and development uses spent sets only.

**What meeting them allows.** When one round on new code meets R1 to R4,
the commands of the set are supported in 0.1.0: the experimental label of
`coreav ffprobe` no longer applies to them, and stays on every other
`ffprobe` command until B3a is met. B1 is unchanged and still applies to every
command outside the set. Until that round, `coreav ffmpeg` is labelled
experimental where users see it (`coreav --help` and the documentation
site), as `coreav ffprobe` is; after it, the label stays on the `ffmpeg` commands outside the set.

## The 0.1.0 codec coverage bars

Release 0.1.0 also widens what CoreAV decodes and encodes without FFmpeg,
so that `coreav transcode` and `coreav ffmpeg` cover more codecs
(maintainer decision, 2026-10-31). V1 gates decode breadth. V2 and V3
report coverage without a release bar. V2 is no longer a 0.1.0 bar
(maintainer decision, 2026-11-02). Release 0.1.0 publishes its observed
V2 coverage, and work to increase coverage continues until the release
cutoff. Nothing registered above changes.

| | Bar |
|---|---|
| **V1 Decode breadth** | at least **74%** of the corpus v1 `real` files with a video stream decode in the full build without the FFmpeg fallback, every frame agreeing with the pinned FFmpeg's |
| **V2 Encode breadth** | reported, with no bar: the share of the 488 commands of the encode set that run to completion in the full build, every option handled by CoreAV and every output passing the oracle of its job |
| **V3 Native share** | reported, with no bar: the share of all 630 filter-free usable `ffmpeg` commands that count by V2's rules |

**The build.** Two release builds are decided: a default build, which links
no codec on the patent list, and a full build, which adds CoreAV's H.264
and AAC decoders. Every measure here runs the full build's
`x86_64-unknown-linux-musl` archive, built from the release candidate
commit of the 0.1.0 round (`docs/measurements/compat-0.1.0/README.md`,
"The commit"), on Linux x86-64. Its video decoders are CoreAV's H.264
decoder, dav1d for AV1, and libvpx for VP9 and, added for V1 (maintainer
decision, 2026-10-31), for VP8. If the full build of that commit lacks one
of them, it is measured as it is: the bar was set for these four codecs,
so a missing one shows as a miss, not as a reason to move the bar. The
default build is not measured here.

### V1, decode breadth

- **Files.** Every `real` file of corpus v1, 1,351, development and
  held-out alike: the bar counts what decodes and makes no speed claim.
- **The stream.** The video stream `coreav thumbnail` and `coreav
  transcode` decode: FFmpeg's default choice, the highest resolution, the
  first on a tie. A stream with the attached-picture disposition (cover
  art) is not a video stream here. Both sides decode this stream: the
  pinned `ffmpeg` maps it by its index, never as `0:v:0`.
- **The reference.** The pinned `ffmpeg`'s `framemd5` of the whole
  stream, prepared as `decode.md`'s bar 1 prepares it (`-noautorotate`,
  `-noautoscale`, `-ignore_editlist 1` for MP4 and MOV, the format
  without alpha for one with alpha, `-fps_mode passthrough`), with the
  FFmpeg decoder bar 1 names for the backend the full build chooses
  (`libdav1d` for dav1d, its own `vp9` for libvpx's VP9, its own `vp8` for
  libvpx's VP8) and FFmpeg's default decoder for a codec no backend of the
  full build takes. The runner runs it, not CoreAV.
- **Denominator.** The files on which the pinned `ffprobe` lists such a
  stream and whose reference exits 0 and lists at least one frame. A file
  with no reference has nothing to agree with; their number is reported.
- **Numerator.** The files whose stream, with `COREAV_STRICT_SAFE=1`, goes
  through the decode boundary with the full build's backends in the CLI's
  order, and:
  - the backend that opens it is not the FFmpeg fallback (in strict-safe
    mode only its stand-in is on the list, and it opens nothing);
  - every packet of the stream is sent, the end of the stream is sent, and
    every frame the decoder holds is received, with no error, a decode
    limit included;
  - CoreAV returns as many frames as the reference lists, and each frame's
    MD5 (the planes packed without padding, `framemd5`'s layout) equals
    the reference's, frame for frame in presentation order, after the
    known divergences `decode.md` records. The reference is never cut to
    the frames CoreAV returned: bar 1's rule for a prefix applies to a
    stream sent in part, and V1 sends all of it.

  A file CoreAV refuses (a container refusal by design, a stream outside a
  decoder's scope, a codec only FFmpeg decodes) stays in the denominator,
  not decoded. The result lists the misses by reason.
- **Tool.** `tools/decode-oracle`, built from the release candidate with the
  full build's decoder features and the dav1d and libvpx versions its
  archive links. The archive has no command that decodes a whole stream
  without encoding it, and a transcode would count encoder and writer
  failures as decoding ones. Before the run, the tool gains, in its own
  pull request, a mode that chooses the backend as the CLI does in
  strict-safe mode, sends every packet and the end of the stream, and
  records for each file the backend that decoded it and the number of
  frames, tested on the fixtures and on spent files.
- **Host.** GitHub-hosted Linux x86-64 runners, with the read-only corpus
  credentials of the 0.1.0 round's workflow. Nothing is timed. macOS does
  not qualify: there, strict-safe mode refuses the sandboxed backends.
- **Result.** The share, its numerator and denominator, the share per
  codec, and the misses by reason.

**The ceiling, from the committed tags** (`docs/corpus-coverage.md`; tags
are per file, not per stream, so this is an estimate). 1,190 of the 1,351
`real` files are not tagged audio-only. 878 of them (73.8%) carry only the
H.264, AV1 or VP9 tag, so without VP8 the bar could not be met even if each
of them decoded; with VP8, 931 (78.2%). CoreAV's H.264 decoder takes 8-bit
4:2:0 progressive pictures (`h264.md`, "Scope"), and 10 of those H.264
files are tagged 10-bit or interlaced: 921 (77.4%). If the 21 encrypted
video files have no reference decode, they leave both sides: 902 of 1,169
(77.2%). The bar then needs 866 files, so about 96% of the files the full
build's decoders take must decode and agree.

### V2, encode breadth

- **The set.** [`commands-0.1.0/coverage.json`](../../tools/compat-corpus/commands-0.1.0/coverage.json),
  derived from `commands-v1` by
  [`coverage_set.py`](../../tools/compat-corpus/coverage_set.py): the usable
  `ffmpeg` commands with no filter option (`-vf`, `-af`, `-filter`,
  `-filter_complex`, `-lavfi` and the script forms), 630 of 976, and of
  those the 488 whose output is a media file in a known container (class
  `media`). The other 142 are 93 whose container cannot be known (no `-f`
  and a name with no extension, or one that names no container), 12 that
  only decode (`-f null`), 8 subtitle files and 29 other outputs (network
  addresses, devices and the null device, metadata).
  `tools/compat-corpus/tests/` derives the file again and fails when it,
  or a number of this section, differs.
- **How the output container is known.** `commands-v1` replaces each output
  name with `OUTPUT`, and FFmpeg takes the container from the name unless
  `-f` names one. `coverage_set.py fetch` reads, through the public Stack
  Exchange API, every answer a usable `ffmpeg` command was found in, and
  `coverage_set.py outputs` runs `extract.py`'s extraction over them again.
  For each command it records the output of every invocation that
  normalizes to it, reduced to what a run needs: `OUTPUT` with the name's
  number pattern and extension (`OUTPUT%03d.jpg`), the pipe or null device
  it names, a URL as its scheme (`rtmp://OUTPUT`), or another device as
  `/dev/OUTPUT`:
  [`commands-v1/outputs.json`](../../tools/compat-corpus/commands-v1/outputs.json),
  read on 2026-10-30, with no post body. A command's output is the first
  invocation's in its highest-scored answer. An output to a network
  address or a device is not a media file, whatever `-f` names. Otherwise
  its container is the one the `-f` after its last input names (for `-f
  segment`, its `-segment_format`), else the one that output's extension
  names. The script's tables class every name that occurs, and a new name
  fails the derivation until it is classed.
- **Programs.** The operator's encoders, run as `transcode.md` ("The encoder
  program") runs them: the `x264` program `scripts/install-x264.sh` builds,
  for H.264, and the pinned FFmpeg 9.x that `scripts/install-oracle-ffmpeg.sh`
  installs, as `ffmpeg`, for AAC (`-c:a aac`) and MP3 (`-c:a libmp3lame`). Each is named to CoreAV
  through a wrapper that appends the arguments of each start to the run's
  program log and then runs the program. The runner's own runs of the
  pinned `ffmpeg` (the reference and the choice of inputs) do not go
  through the wrapper and are not in the program log.
- **Mode.** Strict-safe mode refuses an `ffmpeg` program in every role, the
  encoder's included, so V2 runs outside it, as the checks that need FFmpeg
  as the encoder do ("Strict-safe mode", above): `COREAV_FALLBACK` names no
  program, so a refusal stands and nothing is handed to FFmpeg, and
  `COREAV_FALLBACK_LOG` names a file of the run.
- **Inputs.** Each input placeholder takes one of five generated fixtures,
  in this order: `basic.mp4` (H.264 and AAC), `mkv_h264_aac.mkv`,
  `webm_vp9_opus.webm`, `ts_h264_aac.ts`, `audio_aac.m4a`. The input of
  `-f concat` is a list that names the fixture twice. The assignments are
  tried in the order of the list's positions, the first placeholder
  changing slowest (for one placeholder, `basic.mp4` first and
  `audio_aac.m4a` last), never in the order of the names. The command's
  input is the first assignment on which the pinned `ffmpeg` runs the
  command to success (exit 0, the output written). CoreAV runs the command
  on that input only, writing where `OUTPUT` stands in the command's
  `output`.
  For subsequent runs, the supplemental input registration in
  [`v2-fixtures.md`](v2-fixtures.md) adds only its explicit per-command
  tuples after every assignment above has failed. It leaves every legacy
  first-success choice and every output predicate unchanged.
- **Counted.** A command counts when, on its input, `coreav ffmpeg` exits 0
  and:
  - the fallback log has no line for it;
  - every program the program log shows it started is an encoder: `x264`,
    or an `ffmpeg` whose only input is raw samples on its standard input
    and whose only output is one AAC or MP3 stream, using the registered
    encoder-only invocation. Any other `ffmpeg` start,
    such as the full build's FFmpeg decoder backend taking a stream, is
    FFmpeg doing the job: the command does not count;
  - the output passes the oracles of what the command does: a command that
    only copies, as R3 checks it; an H.264 encode, as `transcode.md`'s B9
    checks a `coreav ffmpeg` encode against the pinned `ffmpeg` running the
    same command line (B1, B2, B3 for the streams it copies, and B4 with Q1
    at least −0.50 dB and Q2 at least 30 dB); AAC and Opus as the
    [codec coverage plan](../measurements/compat-0.1.0/codec-coverage-plan.md)
    registers them; PCM, FLAC, PNG, BMP, rawvideo, FFV1, HuffYUV and
    external MP3 as that plan's decoded-output oracle registers them.
    Encoded output hashes never judge these newly registered jobs.
    PNG and BMP from a YUV source remain `no_oracle` until a separate
    registration covers colour conversion. JPEG has no registered oracle.
    Every stream copied beside an encode retains its registered copy check;
  - the output lists the same streams, by kind and codec, in the same
    order, as the pinned `ffmpeg`'s output of the same command.

  A command with no input the pinned `ffmpeg` runs, one CoreAV refuses,
  one whose job has no registered oracle at the release candidate, and one
  that fails a check above stay in the denominator, not run. The result
  lists the misses by reason.
- **Host.** A GitHub-hosted Linux x86-64 runner. Nothing is timed and no
  corpus file is read.
- **Result.** The share of the 488, the count per output container, and the
  misses by reason.

**The ceiling.** There is no required count. `coverage_set.py` estimates
from encoder availability alone how many could count: an output in MP4 or
HLS, or a JPEG or PNG image, whose every stream is copied or encoded by an
encoder of the stage. Each input is taken to hold video and audio, an
output without a codec option to need the encoders FFmpeg takes for its
container (the script's table), and no other option or oracle is checked.
Copies alone reach 77 of the 488 (15.8%), with H.264 through `x264` 88
(18.0%), with AAC 206 (42.2%), and with JPEG and PNG images 245 (50.2%). So
most of those commands must also have every other option handled by
CoreAV.

### V3, the native share

The share of the 630 filter-free commands of `coverage.json` that count by
V2's rules, on V2's inputs, programs and mode. The numerator is V2's count
plus the commands of the other 142 that count by the same rules. Each of
those runs with its output as its `output` names it: a pipe to standard
output, the null device, or a file with that name. A network address or a
device other than the null device is not provided, so the pinned `ffmpeg`
cannot run such a command and it does not count. A command whose container
cannot be known runs with the name its answer gave, so FFmpeg's own choice
of a container decides whether an input is found. A command whose job
(decoding only, subtitles, metadata) has no oracle registered at the
release candidate does not count. Reported as a share of 630, beside the
79 commands `classify.py` labels `native`; no bar.

### When they run, and what voids a run

All three run once on the release candidate commit, after the tools they
need have merged and run on the fixtures and on spent files. The record is
`docs/measurements/compat-0.1.0.md`, beside the round's other bars; corpus
file names and hashes go only to the private evidence store, as the round's
workflow keeps them. What the note leaves to the run (the builds, the
construction of each denominator, the oracle of each job and the reasons a
miss is listed under) is fixed before it in
[`compat-0.1.0/codec-coverage-plan.md`](../measurements/compat-0.1.0/codec-coverage-plan.md).

- **A run is void,** and repeated on the same commit, when:
  - a file of V1's set or a command of V2's or V3's has no result (a lost
    or crashed job);
  - the tool's record shows the FFmpeg fallback as the backend of any file
    of V1's set, counted or not, which strict-safe mode should make
    impossible;
  - a fallback log line of V2 or V3 shows a program that ran, which
    `COREAV_FALLBACK` naming none should make impossible. An `ffmpeg`
    start in the program log that is not an encoder start does not void
    the run: it is what the full build does outside strict-safe mode, and
    the command it belongs to does not count;
  - the binary or the tool was not built from the release candidate with
    the full build's features (the record gives the SHA-256 of each);
  - the `ffmpeg`, `ffprobe` or `x264` is not the one that commit pins.

  The record keeps a void run, with its reason.
- **A run that is not void is final for its commit.** A miss stands for
  that commit. A later release candidate, with new code, is measured
  again, and the record lists every run. A run is never repeated because a
  miss is narrow, and the method does not change after a result.

## The command

This part is written in the pull request that builds `coreav ffprobe`,
before any measurement of it. `coreav ffmpeg` followed in its own pull
request, under the same rules ("`coreav ffmpeg`" below).

### Surface: subcommands, and the same binary under the tools' names

`coreav ffprobe ARGS...` and `coreav ffmpeg ARGS...` take the arguments in
`ffprobe`'s and `ffmpeg`'s own syntax, not CoreAV's: everything after the
subcommand name is handed to the compatibility parser untouched, so
`coreav ffprobe -v error -show_entries stream=width -of csv=p=0 in.mp4`
means what it means to `ffprobe`. `coreav ffprobe --help` is therefore not
clap's help either: `--help`, `-h` and `-help` print a short usage text that
names this note, and so do `coreav ffmpeg`'s when nothing follows them
("`coreav ffmpeg`" below).

**Multicall.** When the program is started under the name `ffprobe` or
`ffmpeg` (the file name of `argv[0]`, with an `.exe` extension removed and
compared without case on Windows), it behaves as `coreav ffprobe` or
`coreav ffmpeg` with the whole argument list. A link named `ffprobe` that
points to `coreav`, earlier on `PATH`, substitutes it for scripts and
programs that run `ffprobe`. Any other name keeps the ordinary command, so a
copy renamed by a package manager (`coreav-1.0`) still works. Rejected: an
environment variable to select the mode (it would leak into every child
process), and separate thin binaries (three artefacts to package and keep in
step for one behaviour).

### Grammar

The grammar `ffprobe`'s documentation gives: options are single-dash words,
an option that takes a value takes the next argument whatever it starts
with, and a bare argument is the input (the value of `-i` is too). Options
and the input can come in any order. Two inputs fail as `ffprobe` fails
them, and so does `--opt`, which `ffprobe` does not read as `-opt`.

Accepted: the vocabulary table above. Values are parsed by `ffprobe`'s
documented syntax:

- `-of`/`-print_format`/`-output_format` `NAME[=OPTIONS]`, options
  `key=value` pairs separated by `:`, with the short and long names the
  documentation lists for each writer: `default` (`nokey`/`nk`,
  `noprint_wrappers`/`nw`), `compact` and `csv` (`item_sep`/`s`, `nokey`/`nk`,
  `escape`/`e` with `c`, `csv` or `none`, `print_section`/`p`), `flat`
  (`sep_char`/`s`, `hierarchical`/`h`), `json` (`compact`/`c`). An unknown
  writer (`xml`, `ini` included) or writer option is refused.
- `-show_entries` `SECTION[=KEY[,KEY...]][:SECTION...]`, sections as in the
  vocabulary table. A key the section does not have selects nothing, as in
  `ffprobe` (`format=nosuchkey` prints an empty `format`); a key the section
  has but CoreAV does not derive is refused (below).
- `-select_streams` the stream specifiers of `ffmpeg`'s documentation that
  name streams by what a container says: `N`, `v`, `a`, `s`, `d`, `t`, `V`
  and `TYPE:N`. Program, metadata and stream-id specifiers are refused.
- `-read_intervals` the documented interval syntax; the forms supported are
  listed in the implementation's refusal messages and below.
- `-v`/`-loglevel` a level name or number, with or without `+`/`-` flags;
  it only sets what CoreAV writes on standard error (below). A value of
  flags alone keeps the level set before it.
- Where FFmpeg decodes the video of a native `coreav ffmpeg` command that
  succeeds, the errors its decoder reported are printed as warnings, at
  `error` and the levels above it, as `ffmpeg` prints them: up to 5 lines
  for the whole command, then the number of the rest (`decode.md`, "The
  FFmpeg fallback"). An error that several outputs report counts once, and
  the total is that of the output with the most errors, or the number of
  different lines known where that is higher. FFmpeg's threads can write into
  each other's lines, so a line can be missing in some runs of either program.
  `ffmpeg` can print one twice, because it decodes the start of a file once
  more to probe it. Packets a seek skips are not decoded, so theirs are not printed.

### Refusal and exit codes

An option outside the vocabulary, a value of an accepted option CoreAV
does not implement (a writer, a specifier form, a section, a key), or a
command whose only output would be what CoreAV does not produce, is
**refused**: one line on standard error naming the option or property and
why, nothing on standard output, no output written or changed, and **exit
status 4**, a status no other `coreav` command uses, so a script can tell
"not supported here" from a failure. Rejected: reusing 1 (a rejected file)
or 2 (a usage error), which would make a refusal look like a bad file or a
typo. The other statuses keep their meaning in every `coreav` command: 1 the
input was rejected (invalid, or unrecognized by a command without a fallback
such as `coreav probe`; the message names the input, as `ffprobe`'s does), 2 a malformed command (a
missing value, a second input, a value that does not parse; `ffprobe` also
refuses those), 3 the input could not be read (missing, unreadable, a
failed remote read), 141 standard output closed by its reader. `ffprobe`
itself exits 1 for all of 1 to 3; a script that tests for success sees the
same answer.

Inputs in a format that CoreAV does not read, such as AVI, FLV and standalone MP3, are not invalid files: they use the FFmpeg fallback, or exit 4 when strict-safe mode or an unavailable fallback prevents it. Builds without networking refuse URL inputs with status 2 before opening an input, consistently with `coreav probe`; they are not missing local files and do not produce status 3. The WebAssembly build cannot start another process, so a command needing FFmpeg exits 4 even when the host has FFmpeg installed.

Audio bitrate and quality expressions outside the native numeric grammar are passed unchanged to FFmpeg, whose exit status is preserved. Strict-safe mode refuses them with status 4 without attempting to validate FFmpeg's expression grammar.

A refusal while the command line is parsed comes before the input is
opened. A refusal while the job is planned or run comes once the input is
read: a property of the source that `coreav ffmpeg` does not copy, an
output that already exists, or an encoder value it does not implement
(`-crf 90`).

**Help in `coreav ffprobe`.** `-h`, `-?`, `-help` and `--help` with
nothing after them print `coreav ffprobe`'s own usage text on standard
output and exit 0, in strict-safe mode or not: no `ffprobe` program runs
and the fallback log gets no line. `ffprobe`'s documentation gives the
help option an optional topic, and FFmpeg's `-h full` listing has it take
a value: with any argument after it (`-h long`, `-h full`,
`-h demuxer=mov`, `-help INPUT`) the query asks about FFmpeg's own options
and components, so it is refused by name, the option and its topic, like
any other command that is not native. This is the rule `coreav ffmpeg`
follows. Rejected: answering topic queries from CoreAV (a listing of
FFmpeg's components is not CoreAV's to print). The `ffprobe` commands of
`commands-v1` hold no help query, so B1 is judged on the same commands.

A refused command runs FFmpeg's `ffmpeg` or `ffprobe` instead unless
strict-safe mode is on (`COREAV_STRICT_SAFE=1`, `coreav --strict-safe`),
the mode for services that read untrusted input: see "Fallback to FFmpeg".

### Output fidelity

**Standard output is the contract**, byte for byte: the section order,
the writers' layout, quoting and escaping, number formats, which keys
appear and in what order, and `-show_entries`'s selection rules, as the
pinned `ffprobe` 7.0.2 prints them for the same command. The black box is
the only source for those rules.

**Standard input** (`-`, `pipe:`, `pipe:0`) is a native `ffprobe` input for MP4. A pipe hides from `ffprobe` what it cannot seek back to, so some files answer with fewer keys than on disk; [the design note](ffprobe-stdin-json.md) has the layouts, the bounds and what goes to the fallback.

**Input summaries on standard error** are a separate native output contract for `ffprobe INPUT` and `ffprobe -i INPUT` without section options. The [input-summary plan](input-summary.md) requires byte-identical summary text against the pinned FFmpeg 9.0.2, including metadata, chapters, programs and supported stream side data. An unsupported summary falls back before printing any partial summary, or exits 4 under strict-safe. Diagnostic levels below info suppress the summary; detailed or decorated logging uses fallback. Sectioned commands retain their existing standard-error behavior. `-show_error` prints the error section on standard output, as `ffprobe` does.

An explicit `-of`, `-print_format` or `-output_format` remains a structured request even without selected sections; JSON retains its empty document rather than entering bare-summary admission. Program summaries count every membership entry, including repeated entries, and print `No Program` before unassigned streams only when that entry count is less than the stream count. A sole language metadata key is omitted case-insensitively; case variants beside other metadata remain visible.

Video-only `hev1` MP4 summaries can qualify under the [HEVC input-summary contract](hevc-input-summary.md). A bounded whole-track inspection requires one selected slice per sample and complete, linked configuration parameter sets. In-band metadata, mixed tracks, unsupported parameter syntax and incomplete reads retain atomic refusal or fallback. Structured reports and existing `hvc1` admission are unchanged.

Display-matrix summaries admit only axis-aligned matrices with nonzero axes: diagonal or anti-diagonal linear components. They emit fixed quarter-turn text, preserving signed zero, without a C math dependency. Every non-axis matrix, including fractional, nearby and scaled variants, refuses before summary emission. Whole-degree structured rotation keeps its existing calculation and truncation unchanged.

`ffmpeg -i INPUT` without an output uses the same summary and then prints `At least one output file must be specified` with status 1. CoreAV always suppresses FFmpeg's version and configuration banner, including on fallback. This deliberate identity divergence is not an exception to the summary's byte comparison.

Standalone WAVE and FLAC summaries use the existing audio readers under the [summary admission bounds](input-summary.md#native-admission). An explicit speaker layout and complete source extents qualify WAVE; FLAC also qualifies mono/stereo without a mask. Unproved layouts, precision disagreements, incomplete extents and ambiguous metadata retain atomic fallback. Structured audio reports keep their existing behavior.

**Keys.** Every key the sections have in `ffprobe`, in its order, with the
value derived from what the container and the codec configuration say,
without decoding. A key is either **derived**, or **unknown**: printed the
way `ffprobe` prints a value it does not know (`N/A` in the text writers,
left out by `json`), never guessed. A key CoreAV
leaves unknown is refused when `-show_entries` names it, since that command
asks for nothing but the value. The keys left unknown are listed in the
implementation (`ffprobe::UNKNOWN_KEYS`) and in this note's table once the
measurement is in; a key moves from unknown to derived in the pull request
that derives it, with its agreement measured.

### One implementation

`coreav_cli::ffprobe` (the library, so the WebAssembly build can carry
it): the parser, a section model (`Section`: ordered entries of integer,
string, rational or unknown values, and child sections), the writers, and
one builder per container that maps the native probe result to sections:
`coreav-isobmff`'s `Movie`, `coreav-mkv`'s `Segment` and `coreav-mpegts`'s
`TransportStream`, detected as `coreav probe` detects them. Packets come
from each crate's packet iterator and are written as they are read, never
held in memory: a listing is as long as the file.

On 2026-11-01 the maintainer removed `coreav probe --ffprobe-compat`.
CoreAV is unreleased, and `coreav ffprobe` is now the only ffprobe-compatible
command. Callers use `coreav ffprobe -of json -show_format -show_streams`.
`coreav probe` keeps its native schemas and its allowlist and scan options.

The old flag was retained only to avoid migrating its consumers in the
original command implementation. This migration moves the fixture checks,
the benchmark runner and the WebAssembly build to the shared ffprobe
builders. The field derivations the builders use remain shared, rather
than being reimplemented. WebAssembly exposes separate `ffprobe` and
`ffprobeText` functions, while `probe` stays native-only. The shared
builders accept explicit limits so the WebAssembly table limit stays
64 MiB, with the caller's overrides, rather than silently becoming the
native CLI's 256 MiB.

An ISO chapter read that hits a source I/O error or a caller's parser
limit fails the probe, including the WebAssembly operation, rather than
returning partial chapters or substituting the Nero list. A malformed or
unsupported chapter track is still left out. Of a track over the text
reader's own chapter, title and sample limits, the chapters before the
limit replace those of the Nero list or of an earlier track, and the rest
of that list stays, with its titles of up to 255 bytes. Where there is no
such list, the track is left out, as commands that refuse chapters run
without it.

An ISO decode-time shift scan retains source I/O and parser limit errors
for the packet listing to return before its first packet. It never uses
a partial shift after those errors, even if an edit ends the listing
before the sample that caused the error. Report-only probes, including
WebAssembly ffprobe, do not use the shift and still succeed. Malformed
samples keep their existing quiet end-of-scan behavior. The native packet
listing also refuses such errors under its default limits; a stream
selection does not exempt another track from this scan.

The first-packet and audio-priming scans also retain source I/O and parser
limit failures, but these scans derive report values, so their failures
fail the report, including WebAssembly ffprobe. A malformed sample still
ends those optional scans quietly. The first-packet window stays at 64
packets, or 99 for video; rate-only probing keeps that bounded window and
does not scan fragment totals or construct a report.

Simple- and multiple-edit listing plans retain the same source failures
in one preflight result with the decode-time shifts. A listing returns a
failed preflight before any chapter picture, cover or regular packet;
report-only probes do not require those plans. Malformed samples still
drop an edit plan so the library listing can report them when reached.
Exhausting the separate work budget for modelling repeated multi-edit
listings still selects the library's ISO/IEC 14496-12 8.6.6 mapping where
supported, with its existing unknown times for unsupported lists, not a
partial repeated listing. A reader failure takes precedence if it occurs
on the same sample as that exhaustion. These changes add error checks to
existing scan windows and retain a typed preflight result, without adding
scans or raising any instruction-guard threshold.

An iTunes gapless metadata read keeps the library's distinction between a
missing or malformed item and a source I/O failure. The first read feeds
the report, so an I/O failure fails probing. A failed re-read while
preparing packet timing is retained by the preflight and returned before
the first packet. Malformed item text still produces no gapless value.

The replacement is not the old document with a different command name.
`coreav ffprobe` lists streams the old flag dropped and takes some values
from the stream rather than the container. It also prints more keys.
The fixture check in `scripts/compat_check.py` passes a fixed
`-show_entries` selection of every field the retired document could print,
including Dolby Vision side data. It compares every emitted key against
the pinned ffprobe. It does not filter streams back to the native
allowlist. The benchmark runner and WebAssembly functions use the full
format and stream sections. The command-coverage fixture checks continue
to exercise the wider ffprobe contract separately.

Before-and-after per-key results are recorded in the migration pull request.
Known-divergence overlays apply only when their checked values and file
predicates still match. An old green key becoming red requires a fix or
an explanation, never a baseline edit that hides it.

The old normalized CLI-to-library comparison depended on the retired
document's stream set and timing. Native fixture tests now compare the
binary's whole JSON document and error object directly with the library,
without normalization, with default probing, fragment scanning and frame
size scanning. The hostile check exercises native probe and strict-safe
ffprobe on the same cases. ffprobe rejections use `-show_error`'s structured
error on stdout. An accepted reject-labelled codec case is allowed only
when native strict probe still rejects it with `codec_not_allowed`.

### `coreav ffmpeg`

`coreav_cli::ffmpeg`, one implementation in three steps. `args::parse` reads the
command line into its inputs, an output and their options, and refuses
anything outside the vocabulary before the input is opened. `plan` reads the
input's streams as `coreav ffprobe` lists them, selects the streams as
`ffmpeg` does and picks the writer. `run` writes the output to a temporary
file next to it and moves it into place only when the whole job succeeded.
`coreav ffmpeg` prints nothing on success; `run` returns the summary the
writer's own command prints, which the fixture test hands to the oracles.
The writers are the existing jobs, each with the options the command
implies:

Mapped stream copies can also combine up to sixteen MP4/MOV inputs into
one MP4. For example, `-i video.mp4 -i audio.m4a -map 0:v -map 1:a -c copy
out.mp4` copies video from input zero and audio from input one. Type,
index and language specifiers are local to their input; output codec
specifiers still address the output stream order. Negative maps remove
only streams selected from the named input. Movie metadata comes from
input zero and stream metadata follows its stream.

This path requires copied audio/video streams. Every
input must be unfragmented, and its movie timescale must divide the first
input's. An input that
starts later than presentation time zero is moved to start there, as
`ffmpeg` does (`copy-video-origin.md`). The copy has the chapters of the
first input with any ([remux.md](remux.md#chapter-tracks)). Input options,
trimming, selected cover pictures, other input/output
containers and explicit metadata mapping are refused by name. The output
is checked against every input, including hard links, before writing. The copy
has the packet order of `ffmpeg`. When all streams are of one later input and
ordering them would exceed a limit of the writer, they are copied without it.

Without `-map`, each input offers the video and the audio stream that
automatic selection takes from it alone. The offer with the largest
picture and the one with the most channels are written, the earlier input
on a tie; the default disposition counts only within an input. Inputs with
a cover picture or subtitles are refused there. The copy has the packet order
and durations of `ffmpeg`, also when both streams are of one later input.

A copy of a video with negative composition offsets keeps the stored times.
The pinned `ffmpeg` replaces some of them by guesses ("Invalid DTS ...
replacing by guess") when only the last two entries of the table have the most
negative offset, although ISO/IEC 14496-12 8.6.1.3 allows it anywhere. The
copy of one input differs in the same way
([copy-packet-order.md](copy-packet-order.md)).

An automatic copy that exceeds a limit of the writer is refused, not failed:
the limits are checked before the first byte is written.

Several inputs are refused before any is opened unless all are regular
files, because a pipe read here could not be read again by the fallback.

A command that encodes to MP4 runs when every selected stream, mapped or
automatic, is of the first input: the pinned `ffmpeg` 9.0.2 then writes the
file it writes with that input alone, and so does CoreAV, with the same
options and refusals. Chapters are written when the first input has them. When
only a later one does, the command is refused, because `ffmpeg`
takes them from any input. Encoding a stream of another input is refused,
except one video stream, copied or encoded with libx264, beside one AAC stream
([copied-video-aac-fallback.md](copied-video-aac-fallback.md)).

**Enabled tracks.** The pinned `ffmpeg` enables the first video track of an
MP4 output that has no enabled one, and the first audio track likewise, for
copies and encodes, mapped or automatic, from one or several inputs. An
output whose tracks are all disabled has nothing to play (ISO/IEC 14496-12
8.3.2). The MP4 writer does the same for `coreav ffmpeg`
(`RemuxOptions::enable_first_tracks`), and an input-side seek enables its one
video and one audio track, as every clip does; `coreav remux` and
`coreav transcode` keep the flags of the source. From a Matroska source,
`coreav ffmpeg` enables the tracks with `FlagDefault`, and the first of a kind
that has none, as `ffmpeg` does
(`MatroskaRemuxOptions::enable_default_tracks`); the other two commands enable
the tracks with `FlagEnabled`.

The registered packet-copy oracle requires the flags of the source and stays as
it is. Where no kept video or audio track is enabled in the source, current
writer CI requires the pinned FFmpeg's flags and judges the rest of the copy as
before (`tools/compat-corpus/enabled_copy_ci.py`).

| The command | The writer |
|---|---|
| a copy to `.mp4` (or `-f mp4`) | `coreav remux`, MP4/MOV or Matroska/WebM input, the selected streams, failing rather than dropping a stream MP4 cannot carry; of an MP4/MOV input's cover pictures, the selected ones (below) |
| a copy of one audio stream to `.m4a` (or `-f ipod`) | `coreav extract-audio`, with the source's metadata (below); with `-map_metadata -1` or `0:s:N`, with the metadata that option gives (below) |
| `-ss`, `-t` or `-to`, before or after `-i` | `coreav clip`: one video stream and at most one audio stream |
| the same, with no video selected | the clip of audio alone (`clip_audio_mp4` of `coreav-isobmff-write`): one AAC, FLAC, Apple Lossless, AC-3 or E-AC-3 stream |
| `-f segment` with MP4 segments | `coreav split --every` the `-segment_time` (2 s when absent) |
| `-f concat` with an MP4 output | `coreav join` of the list's files (`coreav_cli::concat::read`, with the demuxer's `safe` option): one video stream and at most one audio stream, as `ffmpeg` selects them from the streams the demuxer exposes (below); each is the stream at that index in every file, as the demuxer pairs streams, so a stream the join does not copy (MPEG-4 Visual video or MP3 audio, say) is refused, never left out or replaced |

Every other output container, MOV and 3GP included, is refused: the MOV
muxer's output is not the MP4 writer's.

**M4A metadata.** `ffmpeg`'s documentation says "by default, global
metadata is copied from the first input file, per-stream and per-chapter
metadata is copied along with streams/chapters". The extraction
(`HeaderMetadata::Copy`) carries over the movie's and the extracted
track's `udta` and `meta` boxes as stored (ISO/IEC 14496-12 8.10.1 and
8.11.1: user data describes the presentation or the track that contains
it, and both are the output's), the track's handler name (8.4.3.3), its
language, and the separate creation and modification times of the movie,
track and media headers,
as the remux does (`remux.md`, "Metadata and other boxes"). Two things
are left out: every cover picture item (`covr`, or an entry keyed
`com.apple.quicktime.artwork` through its `meta` box's `keys`; whole,
whatever number of pictures it holds, in the movie's and the track's
item lists), since a
cover picture is a stream of its own (below) and the output carries one
audio stream, as the pinned `ffmpeg` leaves it out of `-map 0:a` and
`-vn` (black box); and, when the extraction turns an `iTunSMPB` item
into an edit list, that item, located where the timing read it, so that
the delay and padding are not given twice. The boxes are walked as
copied, not through a separate reader with its own limits: a list whose
children do not parse to its end is cut where they stop, so that no such
item is copied unseen, a `meta` box whose `keys` box does not hold every
key it counts is left out (its keyed artwork could not be told apart),
and a box that holds the `iTunSMPB` item where the walk does not reach
it is left out. An empty handler
name is written as `SoundHandler`. Black box, the pinned `ffmpeg` 9.0.2
on a file with an item list, a track `udta`, a named handler and nonzero
header times (`plain_extraction_metadata_agrees_with_the_pinned_ffmpeg`
in `tests/ffmpeg.rs` checks the tags in CI): the same title, artist,
album, date, comment, genre, track and disc items and the same handler
name and language. Known divergences; where a cited text decides one it
is named, and where none does both readings are given:

- Creation times. `ffmpeg` writes 0 in all six fields of the movie,
  track and media headers. ISO/IEC 14496-12 defines each as a creation or
  modification time in seconds since midnight, 1 January 1904, in UTC
  (8.2.2.3, 8.3.2.3, 8.4.2.3). It has no value for a time not given; 0 is
  the one writers use for that by convention (`HeaderMetadata::Clear`
  too, for `-map_metadata -1`). For the media header the text decides:
  its `creation_time` declares the creation time of the media in the
  track, and the output's media is the source's, sample for sample, so
  the source's time is a true value and 0 gives none. For the movie and
  track headers it does not: the clauses define the creation time of the
  presentation and of the track, and do not say whether a stream copy
  into a new file is the same presentation and track (the source's times)
  or a new one (the time of the copy). Neither reading gives no time. The
  extraction keeps each source header's creation and modification times
  separately, including distinct values and 64-bit modification times.
  Copying these stored values keeps its output the same on every run.
  `ffprobe` then lists a
  `creation_time` for the file and the stream on `coreav ffmpeg`'s
  output and none on `ffmpeg`'s.
- Items stored in another form. The item list (`ilst`) and its entries
  are an iTunes convention that ISO/IEC 14496-12 does not define (8.11.1
  defines the metadata box and its handler, not the list), so no cited
  text decides between copying the entries as stored and rewriting them.
  The two readings: the entries as stored, in the source's order, locales
  and forms, with the source's `©too` (the extraction; the audio is not
  re-encoded); or the list rewritten as `ffmpeg` writes it, with its own
  encoder name in `©too`, its own item order, locale 0 and an 8-byte
  `disk`, without free-form (`----`) items or the track's `udta`, and a
  `moov/meta` list gathered into `moov/udta/meta`. An `ffprobe` tag
  `ffmpeg` drops or renames (`encoder`, a free-form item) then differs.
- Handler names that are not a plain null-terminated string. ISO/IEC
  14496-12 8.4.3.3 defines the name as a null-terminated UTF-8 string, so
  the extraction always writes one. A QuickTime source states the name as
  a counted string (QuickTime File Format, handler reference atom,
  "component name"); the extraction writes that string's text, and
  `ffmpeg` writes `SoundHandler` instead. An ISO source whose name has no
  terminating NUL is malformed, and no cited text says how to read it:
  as the bytes to the end of the box (the extraction) or as no name
  (`ffmpeg`, which writes `SoundHandler`).

**`-map_metadata -1` on an M4A output.** `ffmpeg`'s documentation says "a
negative file index can be used to create a dummy mapping that just
disables automatic copying", and the pinned `ffmpeg` 9.0.2 copies none of the input's metadata
then (black box, an AAC stream tagged `eng` with a handler name, a title and
a creation time): the media header's language is `und`, the handler name
its own `SoundHandler`, the creation and modification times of the movie,
track and media headers 0, and no item of the input's list is written. The
extraction writes the same with `HeaderMetadata::Clear`: the language
`und` and the six times 0 (ISO/IEC 14496-12 8.2.2, 8.3.2, 8.4.2), the
handler name `SoundHandler`, and no `udta` or `meta` box. Its samples,
sample tables and edit list do not change: they are timing, not metadata.
`stripped_metadata_agrees_with_the_pinned_ffmpeg` in `tests/ffmpeg.rs`
checks both outputs' tags in CI.

**`-map_metadata 0:s:N` on an M4A output.** `ffmpeg`'s documentation gives
this form as its example ("to copy metadata from the first stream of the
input file to global metadata of the output file: `ffmpeg -i in.ogg
-map_metadata 0:s:0 out.mp3`"), but it does not decide what happens to the
stream's own metadata. It says "If metadata specifier is omitted, it
defaults to global" and "These default mappings are disabled by creating
any mapping of the relevant type". Two readings follow. In the first, a
mapping whose source is a stream is of the stream type too, so the default
copy of each stream's metadata stops and the stream loses its language and
handler name. In the second, only the omitted output side counts, so the
mapping is global and the stream keeps them. The pinned `ffmpeg` 9.0.2
follows the first (black box: an AAC stream tagged `eng` with a handler
name gets `und` and `SoundHandler`, while `-map_metadata 0` and
`-map_metadata:g 0:g` keep both). Decision: the first, because `coreav ffmpeg` stands in for
`ffmpeg` command lines, and where the documentation leaves a meaning open,
the reference implementation's behaviour is what users rely on; nothing in
the documentation contradicts it. Both readings agree on the file's side:
it takes the stream's creation time, which `ffmpeg` reads from the media
header and writes into the movie, track and media headers, as creation
and modification time (black box: a media header time differing from the
movie header's). The extraction writes the same with
`HeaderMetadata::MediaTime`: the media header's creation time in all six
fields, the language `und`, the handler name `SoundHandler`, and no `udta`
or `meta` box. A known divergence: ISO/IEC 14496-12
8.4.2.3 counts a header's creation time in seconds since midnight, 1 January
1904, UTC, in 32 bits in a version 0 box and 64 in a version 1 box, and the
extraction keeps the instant the media header names. The pinned `ffmpeg`
writes the same value only between 1970 and 2040 (black box: a media header
time of 1, or one second before 1970, comes out 2,082,844,800 higher; 1970
itself comes out 0; one above 2^32 wraps to its low 32 bits), so outside
those years the two outputs differ and `coreav ffmpeg`'s is the one the
standard defines. N must be the extracted stream, the only
one whose media header the output has; another stream is refused. N is an
input stream's index (`0:s:a` and other specifiers are refused).
`stream_metadata_agrees_with_the_pinned_ffmpeg` checks both outputs' tags
in CI.

**Stream selection**, as the pinned `ffmpeg` 7.0.2 makes it (black box: its
`Stream mapping` for the same command). Without `-map`: the video stream
with the default disposition, else the largest picture; the audio stream
with the default disposition, else the most channels; the first of equals
in both; and a text subtitle only when a codec option names the subtitle
type alone (`-c:s`, `-codec:s`, `-scodec`): neither `-c` nor `-c:s:0` selects
one. With `-map`: the selectors in order, a leading `-` subtracting. `-vn`,
`-an`, `-sn` and `-dn` remove their type either way. Every selected stream
must be covered by a `copy` codec option, since `ffmpeg` would encode the
others; a codec option names output streams, so a stream mapped twice is
decided at each of its places.

**Stream order.** The output's streams are the selection's, in its order,
as `ffmpeg` writes them (the pinned `ffmpeg` 9.0.2, black box: its `Stream
mapping` and the output's tracks): the automatic selection's video before
its audio whatever their order in the file, `-map`s in their order, and a
stream mapped twice as two tracks with the same samples
(`-map 0:v -map 0:m:language:eng` on a file whose video is tagged `eng`,
which a Matroska track without a `Language` element is, RFC 9559). The
remux writes its tracks in that order (`RemuxOptions::streams`,
`MatroskaRemuxOptions::streams`), numbered from 1. A duplicated track keeps
its source's track header, `alternate_group` and enabled flag included, as
every copied track does. `ffmpeg` writes header fields of its own there
(black box: alternate groups 0, 1 and 2 for video, video and audio from an
MP4 source; from a Matroska source the copy disabled), a muxer's choice
that ISO/IEC 14496-12 8.3.2.3 leaves open (an `alternate_group` of 0 claims
no relation to other tracks). Cover pictures are item-list metadata, which
an MP4 file lists after its tracks, so a selection that names one twice,
before a track or out of its order is refused. The clip, the split and the
join write their video first: a selection of their audio before their video
is refused by name. An encode keeps its own rule: its selection keeps the
input's order and names each stream once. A selection is refused by name
when it holds more streams than the writer's track limit
(`Limits::max_tracks`, 1,024) once `-an`, `-vn` and the negative maps have
removed theirs, before any stream is planned. The maps are read in one pass,
last to first, keeping at most that many outputs, so a short command line
of repeated `-map 0` costs no more than that limit; the
remux checks a longer `streams` list against the same limit first. The
remux reports each source box it drops once, in file order, however often
its stream is named. The concat
demuxer exposes the streams of the list's first file, in its order, with
every disposition flag cleared (the pinned `ffmpeg` 9.0.2, black box:
`ffprobe` of a list), so a join's selection goes by picture size and
channels alone: of a mono AAC stream with the default disposition and a
stereo one without, the stereo one.

**Cover pictures.** An MP4/MOV input's cover pictures (`covr` items of the
movie's item lists, and the QuickTime `artwork` key) are attached-picture
video streams after the tracks, one per picture (`data` box) of an item,
as `ffprobe` lists them, and selected like any other stream: of one item's
pictures, a selection keeps or drops each alone, and the kept ones stay
in the item in their order (the pinned `ffmpeg` 9.0.2, black box: one
`covr` with three pictures, the middle one, the first one or two of them
left out). Without `-map`, a video track comes before a cover
picture whatever their dispositions and sizes; a cover picture is chosen
only when no video track is there (the pinned `ffmpeg` 9.0.2, black box:
a 640x480 cover beside a 160x120 video without the default disposition,
and a cover beside audio alone). The plan splits the selection once
(`Report::covers` names the cover picture streams and where each picture
starts in the file): the selected tracks go to the remux as its streams,
and every cover picture not selected as `RemuxOptions::left_out_covers`,
which leaves its `data` box out of the copied item list, and the item
with it when no other picture remains. A selected cover picture stays in
the output as a cover picture, where `ffmpeg` writes it too (black box:
`-map 0` keeps it, `-map 0:0 -map 0:1`, no `-map` and `-map -0:2` leave
it out, and of two pictures the selected one stays, its type and bytes
unchanged). An encode (`-c:v libx264`, [`transcode.md`](transcode.md),
"Through `coreav ffmpeg`") follows the same selection: its plan hands the
cover pictures not selected to the pipeline's remux
(`TranscodeOptions::left_out_covers`), so the default selection leaves the
cover picture out and `-map 0 -c:v libx264 -c:v:1 copy -c:a copy` keeps it
unchanged, as `ffmpeg` does (black box, also with `-c:a libopus` or `aac`). A
command that would encode a cover picture (`-map 0 -c:v libx264`) is
refused (`encoding a cover picture`): `ffmpeg` fails on it, exit status
234, and writes nothing. An M4A copy keeps the selected cover pictures of its
source too (`Job::ExtractAudio::covers`), and goes to `ffmpeg` when a metadata
box of the movie or the track cannot be copied beside a picture that
`ffprobe` lists (`KeptCovers::all_metadata`): the movie box is compressed, it has
more than 64 `udta` and `meta` boxes, they hold over 16 MiB besides their
pictures, or a box in them states a size that its parent has no room for. The clip and segment jobs carry
none: their selection rules refuse one by name (`one video and one audio
stream`). Of several
cover pictures without a video track, the default selection takes the first,
whatever their sizes (black box). A copy into Matroska writes a selected
cover picture as a video track ([`mkv-write.md`](mkv-write.md)).

The ISO reader leaves out pictures over 1 MiB (`Limits::max_box_bytes`) and
those without a JPEG or PNG header, so `coreav ffprobe` does not list them.
For MP4 and M4A output `list_mp4_covers` lists them too, and they are selected
like the others. `SelectedCovers` finds the pictures that a command selects once,
from its own maps and all of its inputs, and says for every kind of job which
ones the output lacks. A command that has no native job with them, such as a cut or
an audio encode, runs as if they were not there. An MP4 or M4A output holds up
to 16 MiB of pictures in the file's order; the bytes are not read for it, so a
picture without a header is kept as well. For a selected picture that the output
lacks, a warning on standard error gives the reason, for up to five of them: it is past the limit, a cut, a
join or an audio encode keeps none, `-map_metadata -1` leaves it out of an M4A copy, an M4A copy would encode it
(`-c:a copy` alone), the metadata around it cannot be copied, or
it is in another input than the first, whose metadata the output has.

Ordinary single-input ISO copy rebuilds media durations from copied samples and track durations from validated edits or media, rather than keeping conflicting declared header overrides. Simple edits that cut the copied presentation refuse before output; AAC may retain a partial final sample. Edits extending beyond the complete end's movie-tick ceiling refuse unless they are AAC edits that can be shortened to an exactly representable end. Native `coreav remux` retains its separate default preservation policy. This changes neither sample selection nor source packet clocks; see [the copied-header plan](copy-header-durations.md).

After multi-input validation, a command whose final maps use only input zero follows that same ordinary copy policy. An unused second input cannot change duration reconstruction or timing admission. Map order and default metadata still come from the first input. Selections from another input or mixed inputs keep the existing multi-source path; see [first-input-only mapped copy](first-input-copy.md).

**Times.** Every time counts from the input's start time (`ffprobe`'s
`format.start_time`, 0 when it has none): on a file presented from 5 s,
`-ss 6` before or after `-i` is 11 s on its timeline (black box). A subtitle,
chapter or timecode track less than a second ahead of the audio and video sets
that time (black box). `ffmpeg` writes no video for a range that then ends before
the video starts. Where CoreAV would refuse such a range, it counts from the
first audio or video instead. An input
`-ss` moves the output's time 0 to it, so an output `-to` counts from there;
an input `-t` or `-to` stops reading the input; an output `-t` counts from
the output `-ss`; `-t` wins over `-to` given with it. Without a `-t`, a `-to`
no later than the `-ss` for the same file (0 when there is none) is a usage
error, as in `ffmpeg` (black box), after both times are cut to whole
microseconds. It is found while the command line is read, before a file is
opened or a fallback runs, so no output is touched; `ffmpeg` has emptied the
outputs before the one it refuses. Two cases still go on to the fallback: an
option or a time that CoreAV does not read, and an earlier output that exists
without `-y`, where `ffmpeg` stops with success. Minutes and seconds of
`[HH:]MM:SS` are below 60, or the command is a usage error, as in `ffmpeg`.
The clip starts at the keyframe at or before the start, as `coreav clip` does, with an
edit list that presents from the start. `ffmpeg`'s output seeking with `-c
copy` differs: it writes no video before the next keyframe, so a range
shorter than a GOP has no video at all (black box: `-ss 100ms -t 600ms` on
the fixtures). It compares decode times, so where B pictures give the
first keyframe one below zero, `-ss 0` also leaves out the first GOP.
The clip oracle is the bar, at its own rules.

A clip, and each segment of `-f segment`, has the title, artist and other tags
of the source's movie and tracks, and the tracks' names, as an uncut copy does
(black box: with `-ss`, `-t` and `-to` after `-i`, and with `-t` and `-to`
before it). With `-ss` before `-i`, a source that has `udta` or `meta` boxes goes
to `ffmpeg`. The clip copies only boxes known to hold for a part of the source:

- in `udta`, the text of QuickTime and 3GPP TS 26.244, the item list types that
  `ffprobe` also reads there, `loci`, `name`, `kind` and `meta`;
- in `meta`, the handler, the keys and the item list;
- in an item list, every item but cover pictures and those that measure the whole
  source: `iTunSMPB`, `DURATION`, `BPS`, `NUMBER_OF_FRAMES`, `NUMBER_OF_BYTES`
  and `_STATISTICS_` tags, in any language, whether named by a key or free-form.

So the times of GoPro's `HMMT`, a duration in `XMP_`, the file offsets of `iloc`
and boxes that are not known stay out.

`coreav clip` starts and ends the audio with the video. `coreav ffmpeg` keeps
all of the range (`clip_mp4_range`), as `ffmpeg` does: where no keyframe is
presented at or before the start, the clip's time 0 is the start and the
video comes later, after an empty edit, and the audio lasts to the end of the
range or its own end where the video ends earlier (black box: `-t 1` on a
file whose video starts 0.5 s after its audio presents the audio from 0 s and
the video from 0.5 s). Where the range also starts inside the audio, the
audio starts with the first packet that starts in the range and has no
pre-roll (black box: with `-ss 0.145`, 48 kHz AAC starts at 0.004333 s). Where
it starts with the audio, the priming before it is kept, also with `-ss 0`,
where `ffmpeg` leaves it out. With several video edits the empty edit is rounded to
a whole tick of the video's timescale. The clip oracle requires a clip to
start and end with its video, so writer CI judges these clips with
`tools/compat-corpus/clip_range_ci.py`: each stream must be shown when the
source shows it within the range, to half a tick, the packets shown must be
those of `ffmpeg`'s clip, and the clip oracle judges the rest. A range that
presents no video is refused. Where the rest of the range cannot be written
because its audio is damaged or a limit is exceeded, the audio starts and ends
with the video, so such a command neither fails nor goes to `ffmpeg`. That
second clip, and the one of a range that turns out to hold no video, is
counted from the first audio or video and is `clip_mp4`'s, so the source is
read for at most two clips. An error from reading the input is reported.
With B pictures `ffmpeg` can also keep a few pictures that are shown after
the end of the range (black box: 22 for `-t 1.145` where 20 are shown before
it), and CoreAV leaves them out.

A clip without video is not snapped: it presents the range exactly, through
an edit list in the audio's media timescale, from one frame of pre-roll
before the frame the start falls in, as a clip's audio does, and its time 0
is the start. `ffmpeg`'s differs at its ends: with the seek after `-i` it
starts at the first frame at or after the start and places it there with an
empty edit, and with either seek it ends at the end of the frame the end
falls in (black box: `-ss 0.5 -t 1` on 48 kHz AAC presents 0.512 s to
1.514667 s of the input with the seek after `-i`, 0.5 s to 1.514 s with it
before). The clip oracle, run without video, is the bar.

**Segments.** `coreav split` cuts at the latest clean cut point at or before
each multiple of `-segment_time`; `ffmpeg`'s segment muxer cuts at the first
keyframe at or after it (black box: segments from 0, 6, 10 and 16 s at
`-segment_time 5` on a 2 s GOP). The split oracle is the bar, at its own
rules, so the cut points need not be `ffmpeg`'s.

**Several outputs.** `-i in.mp4 a.mp4 -c copy b.mkv` is one command for each
output: `args::parse_outputs` gives each the inputs and its own options, as
FFmpeg applies an option to the next file named, and `ffmpeg::several` plans
all of them before it writes any. Each is then written, in order, to a
temporary file next to its destination, and all are moved into place at the
end. Each output is the file its own command writes.

`check_output` keeps those steps apart. A writer needs the `Placement` it
returns to create a file, and it always checks the real destination. While
planning it returns a refusal instead, which ends the run before any file
exists. After that it answers `Held`, and `output::to_file` leaves the
finished file under its temporary name.

What FFmpeg leaves after a failure differs from case to case, because it
opens every output before it writes one. Black box, the pinned `ffmpeg`
9.0.2: a second output in a missing directory leaves the first with 0 bytes,
a missing directory for the first leaves nothing, and a codec the second
output's container does not take leaves both, unfinished. CoreAV does not
imitate this. Whatever stops an output, a damaged input and a usage error
included, refuses the whole command with every destination as it was, so the
fallback runs it from the start and leaves what FFmpeg leaves; in strict-safe
mode nothing is left. A time limit reached is no refusal: the command ends with
exit status 1, with every destination as it was. Only an output that is also an input, a file that a
concat list names included, is the usage error that its own command gives:
FFmpeg would overwrite the source.

That holds while the outputs are moved into place too (`output::place_all`).
A move can fail after another succeeded, for example onto a file whose access
list denies deletion, which FFmpeg can still overwrite. A file replaced before
the last move therefore trades names with its replacement in one step. After a
failure they trade back, and the outputs that replaced nothing are removed.
Where names can't be traded, on Windows and on some file systems, a command
that would replace such a file is refused. Only when taking an output back
fails too does the command end with exit status 3 and some outputs written. A
temporary name that is a file already, or the name of another output, is passed
over. A process that is killed leaves its hidden files, finished outputs among them;
before the moves it has touched no destination.

Refused are standard input and every other input that is not a regular file,
because a pipe can be read only once; raw PCM input; outputs that are not one
file each (standard output, images, raw video, segments); and two outputs that
are or may be one file: the same file, names in one directory that differ only
in case, or two names there of which one is not ASCII, since file systems fold
those differently (`k` and the Kelvin sign are one name on APFS). The outputs are written one after another,
each with its own decode of the input, so two encodes take as long as two
commands. FFmpeg decodes once and encodes both at the same time.

**One refusal point.** Every command that is not native, whether the
parser, the plan or a writer finds it (a writer's `Unsupported` or a codec
it does not copy), reaches one call, `fallback_cmd::refuse` in `run_ffmpeg`
(`compat_cmd.rs`), as the `NotNative` of `fallback.rs` that `coreav
ffprobe` refuses with, its typed `Reason` `Option(name, value)` for an
option or the value refused, `Property(text)` for a property of the command
or its input. In strict-safe mode it exits 4; otherwise FFmpeg's `ffmpeg`
runs the command as given ("Fallback to FFmpeg"). Each refusal
leaves the files as they were, so FFmpeg finds them so: most come before
any output is written, the ones found once the input is read included (an
output that exists without `-y` or `-n`), and a join's come at its end,
with the join written to a temporary file that is then removed. A damaged
file that CoreAV rejects exits 1, a malformed command 2, an unreadable input 3.

With `-n`, an output that exists is kept and the command exits 0, as
FFmpeg's does, also when it is the input itself. FFmpeg looks only for a
file of the output's own name, so it replaces the images or segments that a
pattern names. CoreAV keeps those too, and exits 2.

**Help.** `-h`, `-?`, `-help` and `--help` with nothing after them, read
as an option once every argument before them is in the vocabulary, print
`coreav ffmpeg`'s own usage text on standard output and exit 0, as
`coreav ffprobe -h` does, in strict-safe mode or not: no `ffmpeg` program
runs and the fallback log gets no line. The text names the jobs that run
natively (the `ffmpeg` shapes of `commands-0.1.0`), says that any other
command line is refused in strict-safe mode and goes to the real `ffmpeg`
otherwise, and names the documentation. `ffmpeg`'s documentation gives
the help option an optional topic, and FFmpeg's `-h full` listing has it
take a value: with any argument after it (`-h long`, `-h full`,
`-h encoder=libx264`, `-help OUTPUT`) the query asks about FFmpeg's own
options and components, so it is refused by name, `-h` and its topic,
like any other command that is not native. The parser reads left to
right as it does for every command line, so an option outside the
vocabulary before the help option (`-filter_complex null -h`) is refused
first, and without strict-safe mode FFmpeg answers that command line as it
would. Chosen for 0.1.0 so that a
user who types `coreav ffmpeg --help` learns what CoreAV runs,
not what FFmpeg does. Rejected: answering topic queries from CoreAV
(a listing of FFmpeg's components is not CoreAV's to print), and refusing
the bare forms as before (they then printed FFmpeg's help, which describes
a program that is not the one running most of the user's commands).

`commands-v1` keeps `ffmpeg -h` and `ffmpeg --help` labelled
`out-of-scope`, since the set's labels are step 1's (`classify.py`). B1's
check of `ffmpeg` commands (`run.py`, `ffmpeg_refusals`) counts those two
apart, as `help`: each must exit 0 with the whole usage text on standard
output (the documentation site's snippet of it) and nothing on standard
error, and write no file, and a command that does anything else fails as a B1
failure does. B1 is judged on the other `out-of-scope` `ffmpeg` commands,
`-h OUTPUT` and `-help OUTPUT` included, which are help on a topic.
The `ffprobe` commands of the set hold no help query.

Bounded AVC/AAC input-side seek copies use a separate registered model in `copy_check.py`, not native gapless clipping. Command arguments and source tracks select it; the writer summary is checked against the independently computed run and edit interval, never used as its authority. Complete ordered pinned packet/stream/frame/format records, raw pixels and AAC PCM must match, and independent ISO sample, edit, group and extent checks must pass. Other operations keep their existing oracle and grouping. The registered candidate and historical results are unchanged.

**R3 on the fixtures (CI).** The `the_0_1_0_commands_on_the_fixtures` test of
`coreav-cli` runs every `ffmpeg` command of `commands-0.1.0` on every
generated fixture of its container families that has none of the stream
types its `input_without` names, writing `out.mp4`, `out.m4a` for an audio
extraction or `out%03d.mp4` for segments. Every entry must run natively on
at least one fixture of each of its families.
`tools/compat-corpus/copy_check.py` then checks every output twice: the pinned `ffmpeg`, run on the same command, must map the
same input streams to the same output streams, and the oracle of the job
(`remux_check` or `mkv_remux_check`, `clip_check`, `split_check`,
`extract_check`, `join_check` with `--ffmpeg-concat`'s comparison) must pass it
at its own rules, which set aside the two fixtures whose picture size
changes inside the track for the clip, split and join oracles. A clip
without video must also start where the command says. A join's
list names the fixture twice, and its timing is held to `ffmpeg -f concat`'s
with no tolerance: every input placed where the demuxer places it (after
the files before it, each as long as its format duration, less its own
start time, in microseconds, then rounded to the nearest tick of the video,
where the muxer places it), and the video packets' times, from the
first one's, those of the pinned `ffmpeg`'s output of the same command.
The audio packets are not compared one for one there: where a file's audio
runs past its edit, `ffmpeg`'s muxer moves the next file's first packet to
one tick after the overlap (black box), so the placement check stands for
them. Threshold: 100% of the outputs, in `ci.yml`'s `isobmff-writers` and
`mkv-fixtures` jobs.

**Not covered: refused by name (exit 4 in strict-safe mode, else run by
FFmpeg).**

- A join of other streams than one video and at most one audio stream, a
  join without video (`join_mp4` cuts at video), a
  join that also seeks or trims, and a list with a directive other than
  `file` and `ffconcat version 1.0` (`duration`, `inpoint`, ...) or a path
  that names a protocol. A list `ffmpeg` fails too (an unsafe file name
  without `-safe 0`, no file, a directive written quoted or escaped) is
  rejected, exit 1.
- Inputs whose tracks have several edits, a first input with a nonzero format start, and an input the demuxer would place before the previous input's video ends. Positive AAC media edit offsets, including unselected audio, also refuse unless the input has no actual fragments, the video is H.264 and that audio has one unit-rate edit, one configuration-declared AAC-LC description without SBR or PS, and an exactly representable skipped prefix of at least its configured frame length. Several output audio edits remain refused except when every selected audio input meets that priming rule. The [primed AAC design](concat-primed-aac.md) preserves each input's own presentation edits, not FFmpeg concat's priming-inclusive clocks. Configuration flags cannot exclude implicit SBR in the payload. Unprimed audio gaps retain [their refusal](concat-audio-gaps.md). Also inputs that do not match the first
  (codec, configuration, size, time base), inputs without a stream of the
  selected kind at a selected index (the demuxer pairs streams by index,
  and `join_mp4` copies the streams at the selected indexes), and streams
  `join_mp4` does not copy (MPEG-4 Visual video, PCM or MP3 audio, say). Output is staged and published only for a supported join; a refusal leaves the output as it was.
  H.264 compatibility concat writes `avc1` with SPS/PPS only in `avcC`. It refuses in-sample parameter sets and malformed AVC framing before publishing staged output. This is compatible output, not exact FFmpeg concat output; see [configuration-only AVC concat](concat-avc1.md). No sample-entry label exception is registered.
- Cover pictures alone (C03's `-map 0 -map -0:m:language:eng` on a file
  whose tracks are tagged `eng`, or `-map 0:2` naming the picture): the
  pinned `ffmpeg` 9.0.2 writes a movie box with the picture in its item
  list and no track box (black box: one attached-picture stream, zero
  `trak` boxes), but ISO/IEC 14496-12 8.3.1 makes the track box mandatory,
  one or more per movie. A known divergence: `coreav ffmpeg` writes no
  file that the standard does not allow, and FFmpeg's `ffmpeg` runs the
  command when strict-safe mode is off. `cover_selections_agree_with_the_pinned_ffmpeg`
  in `tests/ffmpeg.rs` checks `ffmpeg`'s side of it in CI.
- A segmented output of a file without video (C32 on such files): `coreav
  split` cuts at video. A clip without video of other than one AAC,
  FLAC, Apple Lossless, AC-3 or E-AC-3 stream, or written as M4A.
- A clip whose range presents no video, or without video no audio (a
  start past the end): `coreav clip` and the clip of audio alone refuse
  it, where `ffmpeg` writes a short file anyway (black box: `-ss 60` on a
  30 s file writes about 2 s; `-ss 3` before `-i` on 2 s of AAC writes one
  frame, after `-i` a file without packets).
- What the writers do not copy to MP4: subtitle streams, PCM and MP3
  audio (MP3 by the remux), other audio in a clip than AAC, FLAC, Apple
  Lossless, AC-3 or E-AC-3, video other than
  H.264 `avc1`, HEVC `hvc1`, AV1 or VP9 in a clip, an M4A file of other than
  one audio stream (C20's `-map 0:a` on a file with several), a clip or
  segments of more than one video or audio stream, and a clip, segments or
  a join whose selection names its audio before its video (`-map 0:a -map
  0:v`): their writers write the video first.
- Cover pictures mapped twice, before a track or out of their order, and an
  encode whose selection names a stream twice or leaves the input's order.
- Options with a meaning the writers do not reproduce: `-fflags` other than
  `+genpts`, `-map_metadata` other than one `-1` or `0:s:N`, and either
  of those except on an M4A output (`0:s:N` only when N is the extracted
  stream): the remux and the clip copy the metadata. C26's `+igndts` has `ffmpeg` drop an MP4 or MOV input's
  decode times and derive new ones from the presentation times, by rules no
  specification states (black box, the pinned `ffmpeg` 9.0.2: on 8 of the
  generated MP4 fixtures the video's decode times, sample durations and edit
  list change; on Matroska and WebM inputs, whose blocks carry presentation
  times only, nothing changes).
- Matroska and WebM inputs to the jobs other than the remux, and
  MPEG-TS inputs to all of them, as "Containers" says.
- An input or output named with a protocol: standard input or output
  (`-`, `pipe:`), and any name with a colon before its first `/` (on
  Windows, its first `/` or `\`), where `ffmpeg` may read a protocol and its
  options: `file:in.mp4`, a URL, `subfile,,start,0,end,99999,,:in.mp4`,
  `:in.mp4`, `a,b:c.mp4`. Some of these `ffmpeg` opens as a plain file, so
  the rule refuses more than it must (black box: `foo:in.mp4` and
  `:out.mp4` fail with "Protocol not found", `a,b:c.mp4` is written as
  named). A name that starts with `/` or `./` is a path, as is, on Windows
  only, a drive letter before a separator (`C:\in.mp4`, `C:/in.mp4`):
  elsewhere `ffmpeg` reads `C:/in.mp4` as protocol `C`.

### The measurements, fixed before the runs

**Current fixture CI, registered 2026-11-02.** The ISO base media,
Matroska and transport-stream fixture jobs use `current_ci.py`, not the
frozen B1 refusal assertion, for `ffmpeg` rows. The historical
`commands-v1` labels and derived command sets remain unchanged. Judged
runs continue to use `run.py` and their registered source bytes.

For current CI, a historical out-of-scope `ffmpeg` row must either refuse
cleanly or produce independently verified native output. A clean refusal
exits 1, 2 or 4 (rejection, usage error or refusal), prints a diagnostic
only on standard error, writes no output
and records no fallback program that ran. A crash, timeout, partial output
or unexplained success fails. Existing bare help queries keep their usage
check. Every success must have an empty fallback log and pass the pinned
FFmpeg 9.0.2 same-command comparison. A known baseline failure cannot
suppress a failure of this current policy.

The decoded-output rules registered for V2 in coreav-dev/coreav#259 apply
to linear PCM, FLAC, PNG, BMP, rawvideo, FFV1, HuffYUV and external MP3.
The checker compares complete precision-preserving samples or pixels,
stream fields and exact rational presentation times. It never compares
encoded output hashes or grants a numeric tolerance. Byte-different
outputs can pass when their decoded values agree exactly. PNG and BMP
from YUV sources are unverified `no_oracle` outcomes, not conversion
parity passes. An output without an implemented oracle also fails as
unverified. Existing strict-safe mode remains in force, so this policy
does not permit FFmpeg fallback or an external encoder that strict-safe
mode forbids.

`current_ci.py` loads a private instance of the legacy fixture reporter
and replaces only its `ffmpeg` policy for this invocation. The `ffprobe`
comparisons and baseline reporting are retained. The report adds separate
refused, verified, unverified and failed counts. These are current-CI
outcomes, not revised historical B1 verdicts or measured V2 coverage.

**Mapped copies in current CI.** A single MP4, Matroska or MPEG-TS output can
qualify copied H.264, AAC, VP9 and Opus streams for exact decoded-output
verification. The successful pinned reference command must report a
complete `Stream mapping:` block: every output stream has exactly one
mapping, every mapping says `copy`, and every source file and stream
index exists. Missing, mixed encode/copy, duplicate or malformed mappings
do not qualify. Other output formats and codecs retain their existing
eligibility rules. This does not change the V2 copy predicate.
A copy to MPEG-TS must also state the packets, tags and marks of the
reference, and a clock that is regular and ahead of the data.

Every qualified stream still needs the same decoded samples or pixels,
stream fields and available rational timing as the same-command reference.
Qualification never waives a comparison or permits a numeric tolerance.
The comparison establishes command-output equivalence, not encoded-byte
identity or proof of the candidate's internal implementation.

The checker keeps its fixture assignment: all input placeholders contain
the first fixture's bytes. It cannot distinguish choosing one of two
identical inputs. Direct regression cases supply distinguishable inputs
and same-kind streams for each of the four codecs and must reject the
wrong input or stream. Linux oracle tests cover the mapped multi-input
MP4 commands and `-i INPUT -map 0:0 -map 0:1 -c copy -f matroska OUTPUT`
with VP9/Opus as well as H.264/AAC. Frozen rows, baselines and judged
sources remain unchanged.

**B1, B2 and the writers (CI, every change).**
`tools/compat-corpus/run.py` runs every `ffprobe` command of `commands-v1`
with each placeholder filled by every generated fixture (the ISO base media
fixtures of `scripts/gen-fixtures.sh`, the Matroska and WebM copies of
`scripts/gen-fixtures-mkv.sh`, the transport streams of
`scripts/gen-fixtures-ts.sh`). `out-of-scope`: exit non-zero, a message,
nothing on standard output (B1). `native`: exit 0 (B2), and standard output
**identical** to the pinned `ffprobe`'s, once the values of unknown keys and
documented divergences are set aside (B3a on the fixtures, 100%). A
fixture made to show a documented divergence is listed in `run.py`
(`SET_ASIDE`) with its record and the keys the record names; its
differences are set aside, and counted apart, only when every key the two
tools print differently over the whole file (the stream and the packet
listings of `run.py keys`) is one of those. The size fixtures stand under
`KD-DECLARED-SIZE`, `ts_duplicates.ts` under `KD-TS-DUPLICATE`.
What FFmpeg 9.0.2 prints otherwise than 7.0.2 did, and what the fixtures
it writes show of CoreAV, is set aside key by key and fixture by fixture:
`tools/compat-corpus/ffmpeg9.json` names the keys of each fixture under the
entries of `docs/known-divergences-ffprobe9.md`, and a command's difference
is set aside only when the two outputs are identical once those keys, and
nothing else, are taken out of both, in the command's own output format,
and every value that differs on those keys is the difference its entry
accepts, on the stream or packet the entry names, as both tools' listing
of the whole file shows it.

**B3a on the corpus.** Every corpus v1 `real` file whose container
`coreav ffprobe` reads (MP4, MOV, M4A, M4B, M4V, 3GP, Matroska, WebM), and
every `real` transport stream of corpus v1-ts-audio, holdout files
included (B3a is a correctness bar; nothing is tuned on the holdout). Per
file, both tools run `-v error -of json -show_format -show_streams
-show_chapters -show_programs` and `-v error -of json -count_packets
-show_packets`, and every key `ffprobe` prints is compared, streams paired
by index and packets by position in the listing. A key's rate is the share
of files it appears in on which every occurrence agrees. A key CoreAV
prints as unknown counts as disagreeing. Bar: 98% per key, as above.
From round 5 the known divergences the bar sets aside are applied to the
corpus too, as the library's oracle applies them: a file `coreav ffprobe`
rejects (exit 1) comes under `KD-STRICT` (`docs/known-divergences.md`)
when `ffprobe` reads it as ISO base media (`format_name` `mov,mp4,...`),
`coreav probe` names the defect (a truncated or invalid structure, or a
limit) and the file's bytes show that kind of defect by the walk of
`scripts/oracle_kd.py`. Every key of the listings it rejected then agrees
through the record and stays in the denominator; the report counts these
files and keys apart (`run.py keys`, `via_known_divergence`). A rejection the bytes
do not explain, and any rejection of a Matroska or MPEG-TS file, still
disagrees on every key. Rejected: reading such files in `coreav ffprobe`
as `ffprobe` does (stopping at a box past the end, skipping a second movie
box), which would loosen for one command the policy the library keeps for
every reader; and counting them as disagreement, as
rounds 2 to 4 did, which counted a documented divergence as a bug,
contrary to the bar's own "after the documented known divergences".
Development and fixes use the non-holdout files only.

Round 9 additionally registers
[corpus key-row exclusions](../measurements/compat-ffprobe/round9-plan.md#corpus-key-row-exclusions).
An exclusion needs a cited specification clause showing the pinned
oracle is wrong or CoreAV follows the defined reading, a predicate that
validates the exact difference on the file's bytes rather than CoreAV's
output alone, and committed tests before the run. The KD records and
their scopes freeze at the plan amendment's authoritative commit on
`main`; the separate tools change cannot add or widen them.

Only `KD-FF9-EMPTY-EDIT-PADDING` may exclude a missing CoreAV padding
value when its decoded core frame ends within the edit, using the stored
AAC `frameLengthFlag` and matching track timescale and ASC core rate.
A frame spans 1,024 or 960 media ticks even with SBR; a shorter stored
sample is not proof. The plan also requires the exact oracle value,
packet identity and every other packet agreeing. Missing values are
otherwise unexcludable, and the unproven both-present cases stay visible.

Every exclusion must withstand the mutation attacks of
[`kd-audit.md`](../measurements/kd-audit.md): an injected gating bug must
remain visible, including when it changes CoreAV's own claimed evidence.
One file/key row is excluded only if all its differing occurrences are
covered; a matching row or an unrelated difference cannot be removed.
Results publish raw agreement beside the gated rate and the excluded
rows separately, counted per KD, key and container without double-counting
overlaps. The gated denominator removes only those new exclusions;
existing `KD-STRICT` covered agreements keep their current treatment and
are reported apart from literal direct agreement. Raw numbers of files
containing each key still decide key eligibility, and an empty adjusted
denominator is unmeasured. The 98% bar, sets, draws and held-out inputs
are unchanged.
This amendment does not silently alter R1, R2, fixtures or historical
results. Plan, comparator/audit tools and run remain separate stages.

From round 5, each container's rates are also reported for the
development and the held-out files apart. In rounds 2 to 4 the
development files of ISO base media and Matroska were, by a selection
error, held-out files (224 of 303 and 69 of 69); those two held-out sets
are marked as used for development in every later report. The B3a
verdict stays over all files, as registered: B3a is a correctness bar, and
its held-out part shows whether a fix generalizes, not a performance
claim. Of the B4 files of round 3, 19 of the 20 ISO base media files and
all 20 Matroska and WebM files were among those development files (the
MPEG-TS files were not); speed was not tuned on them, so the round 3
result is kept, but a new claim that
`coreav ffprobe` is faster than `ffprobe` is measured on held-out files
that no development has used.

**B4 Speed.** On held-out files only: from each of the three containers,
the first 20 held-out `real` files of at most 256 MB in the order
`sha256("coreav-compat-b4:" + sha256)` (fewer where the set has fewer).
Every `native` `ffprobe` command of `commands-v1` runs on each of them,
`coreav ffprobe` and the pinned `ffprobe` alternating, 5 rounds, one run at
a time on an otherwise idle host, wall time of the whole process, the file
in the page cache (one untimed run of each first). The ratio of a
(command, file) pair is the median of CoreAV's rounds over the median of
`ffprobe`'s. Bar: the median of the ratios is at most 1.00 for every
command, for each container and overall, with the bootstrap 95% interval
reported; "faster" only where its upper bound is below 1.00.

**B6 Guard.** The CI benchmark guard (`scripts/bench_guard.py`) gets
`coreav ffprobe` cases: a stream and format listing in JSON and a packet
listing in the default writer, on ISO base media, Matroska and transport
stream fixtures, so a slower `coreav ffprobe` fails CI as any other
command does.

**The record.** `docs/measurements/compat-ffprobe.md` states each
round's numbers, and the round's JSON under
`docs/measurements/compat-ffprobe/` is their evidence: the record may say
nothing the evidence contradicts. `tools/compat-corpus/record.py` writes
every per-key block of the record (each container's counts line and its
table of the keys below 98%) from `b3a-roundN.json`. A rate has two
decimals, or as many more as keep a share below the bar from reading as
98.00% (1028/1049 is 97.998%). `record.py --check` runs in
`tools/compat-corpus/tests`, which the deny workflow runs on every pull
request; that workflow has no path filter, so a change to the record alone
is checked. It fails on a block that differs from its rendering, on a
per-key table outside a block, and on a figure in the prose that the JSON
does not hold:

- a rate, or an agree or files count, tied to a named key. The key is
  named in backticks after its container, and a key without a dot is a
  stream key (stream `bit_rate`). In "X to Y", X is the round before, or
  the round an "against round K" in the paragraph names. A rate with
  decimals must be the share as the tables write it. A whole-number rate
  claims the share to the nearest whole percent and on the same side of
  the bar, so 97.71% may be written "97.71%" or "below 98%" but neither
  "98%" nor "97%": a rounding that crosses the bar would state the
  verdict the evidence denies, and a truncation would be a second rule
  for the reader to know. After "below" or "under" the share must be
  under the rate; after "above", "over", "crossed" or "reaches", at or
  over it;
- a container's count of keys below 98%, overall, for development and
  for held-out files, and as "round K: N", where K must be the round the
  paragraph compares with (the round before, or its "against round K");
- the file counts of each round's corpus paragraphs: the files, the
  held-out files, each container's files and their two parts, and the
  files each tool rejects.

It also checks each JSON's own `rate` and `below_98` against its
counts. Each failure names the line of the record, the round, the key and
the JSON's value. Not checked, because no committed JSON holds them or
they name no key: the fixture tables (B1, B2, B3a on the fixtures), whose
`run.py commands` reports are not committed; B4, which has its own JSON
and method; changes in the count of keys below 98% between rounds written
as "from 84 to 37" or "(84 in round 1)"; statements about a group of keys
that name none of them ("the packet keys rose from 93.33% to 95.56%");
the development and held-out split of the files `ffprobe` rejects; and
the figures this note quotes in "Where the bars stand". `record.py` is a
sibling of `run.py`, not one of its modes, because `run.py` runs both
tools on media and `record.py` reads committed files only, in well under
a second. Rejected: generating the whole record from the JSON, which
would turn each round's account of why numbers moved into a template; and
checking the tables alone, which would have passed round 6 as first
written, when its prose gave `format.duration` as 97.81% and the table
below it 97.71% (coreav-dev/coreav#21).

### How the values are derived

What the black box showed, rule by rule, and what each rule rests on.
None of it reads FFmpeg's source; each was found by running the pinned
`ffprobe` on crafted files and the development files of corpus v1, and
checked by `tools/compat-corpus/run.py keys`.

**Writers.** One state machine per writer, driven by "section starts",
"entry", "section ends", over the section tree `ffprobe -sections` prints
(`ffprobe/model.rs`, `ffprobe/writer.rs`). Rules that are not in the
documentation: `json` leaves out a value it does not know and prints an
empty array or object with a blank line inside; `compact` puts a nested
section's entries on its parent's line, prefixed with the element's name
(`tag:`, `disposition:`, and for side data its type,
`side_datum/display_matrix:`), and a typed section starts with the
separator whether it prints entries or not; a stream or packet that has
side data prints its side data section whenever it is printed itself, with
no entry when none is selected; `default` prints a nested section as
prefixed entries (`TAG:`) unless it is an element of an array
(`[SIDE_DATA]`); `flat` quotes everything but integers and escapes `"`,
`\`, `` ` ``, `$` and line breaks. `-show_entries stream=...` names the
streams of programs and of stream groups too, so their arrays are printed
(empty ones included; in `compact` and `csv` a program's line then ends with
the separator), while `stream_tags` names only the streams'.
Numbers are formatted from the binary value as C's `%f` does (half to
even on the exact value; `writer::fixed`), not by Rust's formatter, which
rounds differently.

**`nb_read_packets`** is the number of packets read when there is one, and
unknown when no packet of the stream was read, with `-count_packets` too.
`nb_read_frames` is the number of frames decoded for the selected interval
with `-count_frames`, even without `-show_frames` ("Frames", below).

**`-read_intervals`.** One interval from the start of the file with an
end (`%END`, `%+DURATION`, `%+#PACKETS`); reading stops at the first packet
at or past the end, of any stream. Times are compared in microseconds: a
packet's time is rounded to the nearest, and the digits of the end past the
sixth are dropped. A
duration counts from the first packet's time, or from the file's start time,
as the format section prints it, when that packet has none, such as a cover picture. A start needs a seek,
which is not emulated (`ffprobe` seeks to it and reads on: to the end of the
file without an end, and from the last packet for a start past the end), and an interval
with no end reads every packet or none depending on the sections asked
for (`%` lists every packet with `-show_entries` and none with
`-show_packets` alone): both are refused by name, so `999999` and `10%20`
exit 4.

**ISO base media.** Stream and format keys share the derivations the
stream oracle checks. The other fields include:

- `pix_fmt`, `has_b_frames`, `chroma_location` (`unspecified` for H.264
  without a VUI, in every container), `field_order`,
  `bits_per_raw_sample`, `coded_width`/`coded_height`, and the codec's own
  sample aspect ratio and frame rate, from the stored configuration
  (`ffprobe/video.rs`: the H.264 and H.265 sequence parameter sets with
  their VUI, `av1C`, `vpcC`, the first ProRes frame header). `yuvj420p` for
  full-range 8-bit 4:2:0 H.264 and H.265, as `ffprobe` names it. Without a
  reordering depth in the H.264 VUI, `has_b_frames` is the depth the first
  packets' presentation order shows.
- `sample_aspect_ratio`: the `pasp` box if neither of its terms is 0, else
  the two scales of the track's matrix times the movie's where they differ
  by more than a hundredth and both are under 256 (`N/A` when their
  lengths are not whole numbers, where FFmpeg gives a ratio near them),
  else the track header's size in whole pixels
  where it differs from the picture, else the stream's VUI. A header width
  or height of exactly 0 leaves out both the scales and the size. FFmpeg
  can also leave out a scale of 1/65,536 or a header size of 32,768 pixels
  or more, where CoreAV states the ratio. Configured AV1 defaults to square
  pixels when none of those signals supplies a ratio; see
  [ISO AV1 aspect ratios](ffprobe-aspect-ratio.md). In Matroska, the display
  size, else the stream's VUI: an unknown display unit (RFC 9559
  5.1.4.1.28.14) states no ratio, and a missing size is the picture's only
  in pixels.
- `r_frame_rate`: an estimate from the decode times of the first 21 packets, as
  for Matroska (`mkv::estimate_rate`): among the standard rates (twelfths of a
  frame per second, whole rates, NTSC rates) whose frames cover at least three
  quarters of the intervals, the one on whose grid the times fall most evenly,
  when the variance of their distance to it is under 0.01 frames squared. In
  MP4, a rate is given up when that variance is above 0.04 over the first 11
  packets, or 21, 31 and so on, however well the later packets fit. Without a
  fitting rate it is the rate every interval is a whole number of frames of.
  Equal intervals give their own rate. The rate the stream's own timing states
  plays no part (taking it where there is one agreed less often on the
  development set), unless no standard rate fits: then it is the rate of an
  H.264 or H.265 stream's own clock, else of the timescale. Where a sound or
  another video starts late or is stored late, more than 21 packets of the
  video come before it, and the estimate takes those of the first 4.75 seconds.
  Encodes keep the estimate from the first 21 without giving up a rate, because
  FFmpeg encodes many of these files at the rate of the video's own clock. In
  MP4, no standard rate below one frame a second is taken, so that a pause of
  minutes does not hide the rate around it: on 500 made clips with a pause of 5
  seconds to 2 hours, 485 rates are those of `ffprobe`. In a fragmented movie
  the estimate takes the first 21 packets, or 40 in a time base coarser than
  1/2,000 s, or all those before the first of the sound where these are more.
  That gives the rate of `ffprobe` for all but 2 of 799 made files whose samples
  are all in fragments. Where the movie box holds samples too, 10 of 97 differ,
  by no rule that is known.
- `avg_frame_rate`: frames over the decode durations of every sample, in
  lowest terms.
- `start_pts`: with an edit list, the end of its leading empty edits in the
  track's ticks, whatever media edits follow (ISO/IEC 14496-12 8.6.6),
  each empty edit rounded to the nearest tick, half up, before they are added;
  for a list of more than leading empty edits and one media edit, `N/A`
  with fragments, without samples, and in a file with an edit duration or a
  track start of 2^63 ticks or more, which `ffprobe` does not open or wraps;
  without an edit list, the first packets' earliest time, and in a movie
  with fragments the first packet's of a video track; for audio, after
  the samples the first packet skips. With an edit list and every sample in
  fragments, see [fragmented files with an edit
  list](ffprobe-iso-format-span.md#fragmented-files-with-an-edit-list).
- Audio priming and padding: the samples the edit list's first media edit
  cuts from the first packet (counted from the first sample listed, which
  for constant-size samples starts a group of 1,024 ticks), or without an edit
  list the iTunes `iTunSMPB` delay, are a "Skip Samples" side data
  element on the first packet and the stream's `initial_padding`. The
  last packet's element names the samples its frame decodes past the end
  of the presentation (ISO/IEC 14496-12 8.6.6): the media edit's end,
  without an edit list the `iTunSMPB` delay plus its samples, else the
  media header's duration, and never past the samples' end. A frame is
  what the codec decodes one packet to, from its configuration or its
  first frame's header (AAC's `AudioSpecificConfig`: 960 or 1,024
  samples, MPEG audio, AC-3, E-AC-3), never from the samples' timing, or
  the sample's duration when that is longer; the sample keeps its stored
  duration. Skip and padding are counted at the decoder's output rate,
  twice the core's with SBR (ISO/IEC 14496-3 4.6.18). On crafted files
  whose output rate is not the track's time scale `ffprobe` counts the
  skip in the track's ticks instead, and with SBR it lists no padding;
  the development files list the same values either way. After a leading
  empty edit `ffprobe` moves the packet later by the empty edit's length
  but not that end
  ([KD-FF9-EMPTY-EDIT-PADDING](../known-divergences-ffprobe9.md#kd-ff9-empty-edit-padding)).
- Stream durations: without an edit list, the shorter of the media
  header's and the samples'; when fragments follow, the latest decode time
  at which the movie box's samples or one of the fragments end, each
  fragment counted from its `tfdt`, so gaps between fragments count (Chrome's
  recordings have them); with an edit list and no fragments, at most the
  durations of all its entries together, whatever their rate and order, empty ones and repeats
  included, each rounded to the nearest tick. A file whose streams last
  zero ticks has no format duration. With an edit list and every sample in
  fragments, see [fragmented files with an edit
  list](ffprobe-iso-format-span.md#fragmented-files-with-an-edit-list). A data or subtitle track without
  an edit list lasts at least as long as the longest track, in its own
  ticks rounded to the nearest; a timecode track keeps its own. In a file
  with fragments, that rule counts each track as the sum of its samples'
  durations, after the first fragment's `tfdt` when the movie box holds no
  samples, so a gap between fragments does not lengthen subtitles.
- The stream `bit_rate`: PCM and IMA ADPCM their constant rate (sample
  rate, channels and bits); AC-3 the rate `dac3`'s `bit_rate_code`
  names; E-AC-3 its first syncframe's, the frame's size over the audio
  blocks it holds at its sample rate, not `dec3`'s `data_rate` (at
  44.1 kHz the frames' sizes differ: `av_eac3.mp4`); otherwise the bytes over a duration,
  truncated, whatever average `esds` or `btrt` declares. Video and audio
  take their whole media, edits aside: the shorter of the media header's
  duration and the samples' (all 176 audio streams of regular samples in
  the development set, with an edit from media time 0, from a later one
  or none; and `edit_multi_audio_average.mp4`, several edits whose
  declared averages were patched). A data or subtitle track takes its
  own span (`fragmented_text.mp4`). A fragmented movie's video and audio
  rate is over its summed encoded sample durations, excluding the decode
  origin (`fragmented_late.mp4`), and is rounded to the nearest. With a
  segment index (`sidx`) it uses the initial movie samples' bytes and encoded
  duration together, or the first sample-bearing fragment's when the movie
  tables are empty, never one window's bytes over another's duration.
  See [fragmented stream bit rates](ffprobe-bit-rate.md).
- Packets of a subtitle track in a movie with fragments have no
  duration, and every one is a key frame whatever the fragment's flags
  say (`fragmented_text.mp4`; the library's rule,
  `docs/design/sample-tables.md`).
- The format's duration ends where the last audio, video or subtitle
  stream ends (a data stream's end does not count: GoPro's `gpmd` a
  millisecond past the video), and starts where the first audio or video
  stream starts.
- `field_order` of an H.264 stream whose sequence parameter set allows
  field coding is the first picture's, in ISO base media, Matroska and
  MPEG-TS. A frame has the picture structure of the last timing message
  before it (table D-1; the reserved values count as none), else the order
  of its two fields' picture order counts (H.264 8.2.1). A field has its
  parity, but `ffprobe` prints `unknown` for it where the samples are in
  the movie box, and where one fragment sample or one Matroska block holds
  both fields. The bitstream does state an order there; CoreAV prints
  `unknown` too, because scripts compare this entry. A `fiel` box or
  Matroska's `FlagInterlaced` and `FieldOrder` come first, even where the
  pictures disagree. In ISO base media the first picture is that of the
  last sync sample in the movie box that is both decoded and shown no later
  than the edit list's first media edit starts, else of the first sample. At
  most 64 KiB of its sample is read: a slice that starts later gives no
  order, and neither does a field in a longer fragment sample.
- `field_order` of H.265, VP9 and AV1, which their configuration records
  do not state, is the QuickTime `fiel` box's: one field is progressive,
  two fields are named by the detail (1 `tt`, 6 `bb`, 9 `tb`, 14 `bt`),
  anything else unknown (entries crafted with each value; the corpus's
  AV1 and H.265 without the box are unknown).
- `has_b_frames` of an H.264 stream that reorders frames and has several
  edits: `ffprobe` feeds the decoder edit after edit, repeated samples
  included ([edit lists](edit-lists.md)), and states the most packets that
  come before one shown earlier than they are, at most 16 and at least what
  the stream itself states. Random lists on four streams agree whenever
  every entry shows a sample; the others are known differences
  ([edit lists](edit-lists.md#known-differences-of-coreav-ffprobe)). H.265
  states the stream's own value.
- H.264 and AAC whose edit list holds only empty edits are never decoded:
  the entries that only decoding tells (`profile`, `pix_fmt`, `field_order`,
  `bits_per_raw_sample` and the like) are unknown, `level` is -99 and
  `has_b_frames` 0. Other codecs lose other entries, which are still stated.
- `width`, `height`, `coded_width` and `coded_height`: the H.264 sequence
  parameter set's cropped size, or the container's when it is no larger and
  falls in the same macroblocks in both directions and the cropping keeps
  the top left corner (entries patched around a 1920×1080 set: 1905×1080
  and 1920×1073 are taken, 1904×1080, 1920×1072 and 1921×1080 are not). An
  H.265 set gives its cropped size and, as the coded one, its uncropped
  size. Both rules hold in MP4 and in Matroska. In MP4 and MOV, the first
  ProRes frame header gives the coded size only. Everything else, ProRes in
  Matroska included, states the container's size, also where `ffprobe` reads
  another one in the stream (VP9 and AV1 files patched to a wrong size). The
  pixel shape that a track header's size or a Matroska display size gives is
  computed over the container's picture size, and `display_aspect_ratio` over
  `width` and `height`.
- FLAC's `channel_layout` is the default of its channel count: 3.0, quad,
  5.0(side), 5.1(side), 6.1 or 7.1 from three channels on. The
  `WAVEFORMATEXTENSIBLE_CHANNEL_MASK` comment (RFC 9639 8.6.2) replaces it
  when it names as many speakers as there are channels, all of them among
  WAV's 18. ALAC's is 3.0, 4.0, 5.0, 5.1, 6.1(back) or 7.1(wide), which
  `ffprobe` takes from the count alone, and Opus's that of its mapping family
  (RFC 7845 5.1.1). Three differences stay: `ffprobe` leaves out the comment
  in MP4
  ([known divergence](../known-divergences-ffprobe9.md#flac-speakers-stated-in-mp4));
  mono and stereo FLAC in Matroska and MP4 print `mono` and `stereo` whatever
  speakers they state; and a mask without the `0x` RFC 9639 asks for, or with
  other characters after it, counts as none, where `ffprobe` reads such
  numbers in part.
- The `channel_layout` of PCM, G.711 and QuickTime IMA ADPCM comes from a `chan` box
  (QuickTime File Format: a Core Audio layout tag, a bitmap, or one description
  for each channel) or a `chnl` box (ISO/IEC 14496-12 12.2.4: a
  `ChannelConfiguration` of ISO/IEC 23091-3 less the channels it leaves out, or
  a position for each channel, in versions 0 and 1).
  - The last box that states as many speakers as there are channels decides, those
    of every `wave` box included, in the order of the file. `ffprobe` passes over
    the others, and over a `chan` box that holds fewer descriptions than it states,
    and prints `unknown` where none is left.
  - The tags from 183 and the labels from 49 on have the speakers that Core Audio
    defines, where `ffprobe` knows none
    ([known divergence](../known-divergences-ffprobe9.md#later-core-audio-layout-tags-and-labels)).
  - Speakers in the order of a WAV mask have the name of that mask. In another
    order they are listed, such as `6 channels (FL+FC+FR+SL+SR+LFE)`.
  - Not passed over by `ffprobe`, and unlike it here: a box that ends in the middle
    of its positions or whose version 1 count of base channels is another than the
    entry's. ADPCM of Microsoft in MOV keeps the default layout of its count.
  - Read by `ffprobe` and not here: a `chan` box in a `wave` box inside another, in
    a later sample entry, in `minf`, or with a size of 0 or 64 bits. `ffprobe` also
    cuts the name of a layout after 127 characters.
- Audio: AAC's `channel_layout` from the `AudioSpecificConfig`'s
  `channelConfiguration` (6 is `5.1`, 7 is `7.1`), and for 0 from its
  program config element, which `ffprobe` names only as a front pair with
  an LFE (`2.1`) or with a back pair (`quad`) among every layout `ffmpeg`
  encodes with one; Opus's `initial_padding` is
  the `dOps` pre-skip; integer PCM of 24 and 32 bits has a
  `bits_per_raw_sample`. FLAC's and ALAC's `sample_rate`, `sample_fmt`
  and `bits_per_raw_sample` are their configuration's: the `STREAMINFO`
  block of `dfLa` (RFC 9639 8.2) and the ALAC magic cookie
  (`ALACSpecificConfig`), never the sample entry's 16.16 rate, which
  cannot hold 65,536 Hz or more (writers store 48 kHz or 0 there for 96
  and 192 kHz). A configuration that is missing or that RFC 9639 or the
  cookie description does not allow is a `MalformedCodecConfig` warning and leaves the sample entry's rate and
  no bit depth (`codec_flac*`, `codec_alac*` at 44.1 to 192 kHz).
- A timecode stream's `avg_frame_rate` is its `tmcd` entry's timescale
  over its frame duration, unreduced.
- ISO `format.nb_stream_groups` counts distinct targets of `tmcd` track
  references whose first sample entry is also `tmcd`, including unsupported
  tracks. Shared targets count once, and stream selection does not change
  this format-level count. Requesting it from an incomplete metadata
  snapshot is refused before output and uses the existing ffprobe fallback
  outside strict-safe mode. This does not add group listing
  (`docs/design/ffprobe-iso-stream-group-count.md`).
- A protected stream of a movie with protection system headers (`pssh`)
  carries an "Encryption initialization data" side data element; its
  other values come from the format `frma` names.
- iTunes cover pictures (`covr`, and the QuickTime `artwork` key) are
  attached-picture video streams after the tracks, one per JPEG or PNG
  `data` box in file order (an item may hold several, as `ffmpeg` writes
  several pictures), each with its one packet at the picture's bytes, or
  without a position when the movie box is compressed (`cmov`, whose
  offsets are not the file's; `ffprobe` prints the inflated box's offset,
  [`known-divergences-ffprobe9.md`](../known-divergences-ffprobe9.md));
  WebVTT tracks are data streams.
- Packets: one listing merged from every track, in file order, except that
  a packet due more than a second before the next one stored is listed
  first (that agreed with every interleaving on the development set), and
  an AC-3 or E-AC-3 packet listed after the packets of other tracks taken
  before its track's next one (`av_ac3.mp4`, `av_eac3.mp4`); the
  keyframe flag of H.264 and AV1 from the coded data, as the packet oracle
  sets it; the last packet shown of an audio track, and the one presented
  last of a video track, lasting to the end of the presentation; a
  QuickTime chapter track listed as a `bin_data` data stream without
  packets.
- Codecs CoreAV does not decode are named from their sample entry type (and
  `objectTypeIndication`), with `ffprobe -codecs`' long names; the
  `listing` allowlist (`Allowlist::listing`, added for this) keeps their
  streams instead of dropping them.

**Matroska and WebM.** `ffprobe/mkv.rs`, whose module documentation lists
each rule found black box: how the metadata dictionary orders and replaces
keys (`DURATION`, `ENCODER` and the other `Tags`), chapters, attachments and
attached covers as streams, the codec details `ffprobe`'s decoders report
(read from `CodecPrivate` and the first frames' headers in `mkv/video.rs`,
`mkv/audio.rs`, `mkv/image.rs`), colour precedence and HDR, stereo,
spherical and rotation side data, decode-time rebuilding for reordered
video, lace timing, and how many packets `ffprobe`'s analysis reads before
it takes a stream's start and duration from the format's. `coreav-mkv`
reads `Tags` and `Chapters` for it, and keeps tracks of codecs it does not
name with `Allowlist::any()` (`docs/design/mkv.md`).

**MPEG-TS.** `ffprobe/ts.rs` and `ffprobe/ts/params.rs`: the programs with
their service names (from the SDT, which `coreav-mpegts` now reads), the
TS-only keys (`ts_id`, `ts_packetsize`, `id` as the PID), the values a
stream states in its first access units (sequence parameter sets, slice
headers and picture timing, MPEG-1/2 sequence headers, audio frame
headers), streams numbered as `ffprobe` numbers them (which removes
`KD-TS-STREAM-ORDER` for this command), and packets in `ffprobe`'s order
with the "MPEGTS Stream ID" side data and its rebuilt decode times
(`docs/design/mpegts.md`). The `bit_rate` of ADTS AAC is a running integer
mean of complete frame rates: `frame_length` bytes over 1024 samples at
the header's sampling rate, truncated toward zero at every frame
(`m += (rate − m) / n`). Analysis counts consumed payload bytes rather
than physical transport offsets and known media periods rather than
timestamp gaps. The initial PES initializes each stream's clock; the
five-second check runs before charging every subsequent fetched packet.
When time expires, complete eligible headers already parsed for that
packet's PES are observed once before the rate freezes. A borrowed view
neither reads nor consumes packets, and only that stream and PES offset
are included: a later PES queued by the same read is not another admitted
observation. The separate five-million-byte payload stop does not admit
an unrelated new PES. Split frames whose headers were already read are
excluded, as is the first complete frame after an initial raw tail;
later frames without physical positions still count. The independent
eight-MiB head limit is unchanged, unknown codec periods are not guessed,
and single-frame clock-initialization exceptions remain outside this
model. These analysis and eligibility rules match observed pinned-probe
behavior, not a transport bit-rate field required by the specification
(`docs/design/ffprobe-ts-aac-rate.md`).

Streams are numbered in two steps, as if `ffprobe` read the file twice:
first the streams of the first Program Map Table completed after the PAT,
in that table's order (after the Event Information Table if its first
section comes earlier); then, reading again from the first packet, every
other stream where the file first shows it -- a Program Map Table section
that names it, even one that comes before the PAT, or a PES packet on its
PID whatever the tables have said so far, padding (`stream_id` 0xBE)
aside; streams one table names at once keep its order
(`Stream::with_first_table`, `Stream::found_at`). A PID that carries only
padding is no stream. Each program lists its streams in its own table's
order, whatever their indexes, so a PID two programs share sits where each
table puts it. Found on files crafted with `ffmpeg -program` and edited
packet by packet (a program's table delayed behind its streams' data, or
placed before the PAT; a PES packet moved before every table; padding on
a declared and on an undeclared PID), and checked on the seven
multi-program captures of the development set, whose numbering (up to 37
streams) and program lists this reproduces exactly, where before all
seven disagreed on both. Rejected: the first
PES packet after the first Program Map Table (the earlier rule), which
misses the data a capture carries before its tables, where `ffprobe`
places most streams of a capture whose PAT comes late; the packet that
completes a stream's first PES packet, which puts behind the video the
audio streams of a capture that `ffprobe` numbers before it; and listing a
program's streams in index order, which put a PID sixteen programs
share first in each where every table, and `ffprobe`, has it last.
Not followed: a file of at most 4 MB (read again from its start for its
tail) whose Program Map Table sent before the PAT names a stream the later
version drops numbers that stream first, where `ffprobe` numbers it last;
the early tables are looked for on at most `max_programs` PIDs, so a file
that opens more never-completed tables than that before its PAT falls back
to the order of the packets. A file without tables whose only PES packets
are padding has no stream and is rejected (`NoPrograms`), as a file without
tables or PES packets is.

Codec-level fields of a transport stream's first access units, each found
on crafted files and the development set:
- LOAS/LATM AAC takes the `AudioSpecificConfig` its `StreamMuxConfig`
  carries, copied to its syntactic end (ISO/IEC 14496-3 1.6.2.1, 4.4.1),
  as `extradata`; explicit SBR (object type 5 or 29) gives `HE-AAC` at the
  extension rate. A configuration this reader cannot end (a program config
  element, `epConfig` 2 or 3) falls back to the two-byte one. AAC-LC at
  24 kHz or less, where SBR is commonly implicit, is read for SBR data as
  ADTS is: the raw data block of each of the first 16 frames whose
  `StreamMuxConfig` (its own or the last before it) has one program, one
  layer, one subframe and `frameLengthType` 0, so that `PayloadLengthInfo`
  gives its length; the stream is `HE-AAC` at twice the rate when at most
  two disagree (a DVB capture of the corpus, all 16 frames with SBR data).
  The scan from a block's end does not read the bits after `ID_END`, which
  that capture's encoder sets to ones, and allows one fill element of
  `EXT_FILL_DATA` (fill bytes `10100101` only, ISO/IEC 14496-3 table
  4.57) between the SBR element and `ID_END`, which 44 of its 114 frames
  carry; on 2,602 frames of plain AAC-LC from twelve captures that raises
  the frames that look like SBR from 1.0% to 1.4%, and none of those
  captures shows more than one in its first 16 frames. Parametric stereo
  signalled implicitly inside SBR data is not found.
- Audio frames before a stream's first stated time take that time minus
  the durations between, and the stream's start moves with them (crafted
  AAC, MPEG audio, AC-3 and Opus files). Rejected: leaving them untimed,
  which put the start a whole PES packet late. At rates whose frames are
  not a whole number of 90 kHz ticks (44.1 kHz) several untimed PES
  packets drift by a few ticks from `ffprobe`'s. Video is not timed back.
- MPEG-4 part 2 video reads the visual object sequence, visual object and
  video object layer headers (ISO/IEC 14496-2 6.2.2, 6.2.3): size, aspect,
  profile (the high nibble of `profile_and_level_indication`) and level
  (the low one, mapped from files crafted with all 256 values),
  `has_b_frames` as not `low_delay`, DivX packed bitstreams from their user
  data, and the first configuration up to the first group or picture as
  `extradata`.
- HEVC `coded_width`/`coded_height` are the uncropped picture size, and a
  display aspect ratio whose terms pass 2^20 is the closest fraction with
  both terms within it. Rejected: reducing by the greatest common divisor
  alone, which printed ratios `ffprobe` does not.
- E-AC-3 reads `bsi()` to its additional information and reports `Dolby
  Digital Plus + Dolby Atmos` when `flag_ec3_extension_type_a` is set
  (ETSI TS 103 420 8.3; clearing it in a capture drops the profile).
- H.264 `extradata` is every SPS and PPS from the first SPS to the first
  slice after it, across access units. Rejected: the first access unit's
  only, which halved it on streams that repeat their sets.
- The `avg_frame_rate` of H.264 comes from the VUI clock of the sequence
  parameter set that each picture names, not from the timestamps. It is half the
  ticks of that clock that the pictures are shown, one a field, over the time
  that those ticks last. A picture's time is in whole 90 kHz ticks, rounded
  down. A set that states no clock keeps the one before.
  - The first two pictures of the stream are left out, whatever their clock, and
    so are those without a clock and those whose clock gives 1,000 frames a
    second or more.
  - The others count until they last five seconds. The picture after those,
    whatever its clock, still counts as the last, and no later one does anything.
  - While no picture has counted, the timestamps show the five seconds. The first
    picture 450,000 ticks or more after the stream's first one, and the one after
    it, are the last that can count. If one of the two does, the five seconds of
    those that count begin with it. (Three clocks at five rates, 504 streams with
    the first such picture around that time, and jumps forward of 1, 2.5 and 10
    seconds. A step back in the timestamps does not fit.)
  - They also end with the picture that takes the payload of all streams past
    5,000,000 bytes, where no later one counts. Neither rate then uses a later
    time, nor the 64 pictures that it needs otherwise.
  - If the stream ends before, its last picture counts as two ticks, however long
    it lasts. That is how repeated pictures and fields change the average of a
    short stream.
  - The rate is the standard one nearest to that average or to the last
    picture's clock, relative to the standard rate, when within 1/100 of it, and
    otherwise the average, with terms of at most 60,000. The standard rates are
    the twelfths up to 30, the whole numbers up to 60, 80, 120, 240, and 12, 15,
    24, 30, 48 and 60 times 1000/1001.
  - Measured on streams crafted with 700 clocks, on 7,000 that switch between
    two or three of them, of which 839 last over five seconds, and on 1,000 with
    clocks around 1,000 frames a second: all agree but one, whose average is
    within a millionth of one standard rate while its last clock is another. So
    do 3,000 that change their clock around the end of the five seconds, and
    1,988 of 2,000 that the bytes end. Of 1,477 that also mix frames, fields and
    repeated pictures, 1,438 do. In the others `ffprobe` counts another number of
    ticks, most often where fields follow frames; that rule was not found.
- Where that leaves no picture, `avg_frame_rate` is the `r_frame_rate` if four
  pictures or more state different times that never go back, and their mean step
  is within one tick of that rate's, so that times rounded to a millisecond keep
  it; and 0/0 otherwise. It is 0/0 for rates of 1,000 a second or more (streams
  crafted with 2,500 patterns of times).
  - The decoding times that `ffprobe` rebuilds must keep to the rate too, if
    there are four or more (`docs/known-divergences-ts.md`, KD-TS-DECODE-TIME).
    They repeat one at each key frame of a recording that states a decoding time
    after the presentation time of every other picture, which so has 0/0 (four
    captures of the corpus). Of 2,700 streams crafted with one picture held back
    or none and no clock, 2,678 agree. In 18 of the others it is 0/0 where
    `ffprobe` states a rate, and in four of up to ten pictures the reverse. Of
    1,000 more of 3 to 12 pictures, 965 agree. Rejected: the stated times alone,
    which gave 246 of the 2,700 a rate that `ffprobe` does not state.
  - It is 0/0 too for a stream that holds back two pictures or more, states a
    decoding time for some, has two less than half a picture apart, and goes on
    after the first picture five seconds in. VideoToolbox makes such streams with
    B-pictures, and there `ffprobe` states the rate or 0/0 by the picture that ends
    its reading. Of 252 such clips, 0/0 is right for 123. Rejected: a reading that
    ends with the picture after the first whose decoding time, rebuilt over one
    picture, is five seconds after the third's. It is wrong for 7 of the clips
    timed in milliseconds, one of them a clip for which 0/0 is right.
- The packets of a picture whose clock gives 1,000 frames a second or more have
  no duration.
- An H.264 picture that the file gives no time, such as the second field of a
  frame in one PES packet, has one only if its timing message states its delays
  (a sequence with an HRD). It decodes its `cpb_removal_delay` after the start
  of the buffering period, counted from the last time the file states, and is
  shown its `dpb_output_delay` later (H.264 C.1.2), each delay rounded to the
  nearest 90 kHz tick. (1,000 streams with one frame to a PES packet, with and
  without an HRD, fields in either order, frames and MBAFF: all times agree.)
  Rejected: a second field one tick after its first, which gave times that
  `ffprobe` does not have.
- Known limit: in a file of several programs, an H.264 stream of field pictures
  can last one or two fields longer than `ffprobe` states. This is so in 115 of
  300 crafted files, and in none of 139 recordings.
- The `r_frame_rate` of H.264 is the common step of the times in those five
  seconds or bytes, those from delays included, when there are at least 17 and
  fewer than 500 of the steps fit in a second. Otherwise it is the standard rate
  that three times or more stray least from, by a variance under 0.01 pictures,
  if their mean step is over 0.8 pictures. Otherwise it is one over the clock's tick, or 90000/1 where there is
  no clock or its ticks are shorter than 1/90000 second. 2^31 units in a tick
  count as no clock. (3,400 patterns of times; in 1 of 100 `ffprobe` states
  another rate, by a rule that was not found.)
- Those rules are not known to hold where a time is before the last one, where one
  comes half a second or more later than the least gap and there is no common
  step, and for three times whose two gaps differ by more than a tick. There the
  `r_frame_rate` is that of the first 64 pictures, as for other codecs. There a
  second field without a time counts one tick after its first, and a picture
  that states its delays when the one before it ends. Of 800
  streams crafted with a step back, that made none worse, where the common step
  of all times made 48 durations worse and 157 right. Rejected: the times that
  the delays give, which can step back or be a tick off after a lost message
  (109 of 4,000 crafted streams worse, where this has 11).
  - Where no picture counts for the average, it is that rate too, if the first
    clock gives a frame of two ticks a duration, or if those times, sorted, step
    by that rate's period, give or take a tick; and 0/0 otherwise. Two clips
    timed in milliseconds and joined keep their average so, where 0/0 was wrong
    for 202 of 216 such files. `ffprobe` states 0/0 for some others: its rule was
    not found.
- Rejected for both rates: the closest common rate to the mean step, which
  gave no rate for uneven times; the clock of the first picture for the whole
  stream, which gave wrong averages and packet durations after a change of
  parameter sets; and an average of frames of two ticks each, which was wrong in
  short streams of repeated pictures or fields, and where those come before
  others.
- Opus channel layouts follow the Vorbis order (RFC 7845 5.1.1.2), and an
  ISO 639 `audio_type` 3 sets the `visual_impaired` and `descriptions`
  dispositions.
- MPEG-1 and MPEG-2 video is listed picture by picture
  (`docs/design/mpegts.md`). A picture no PES packet times decodes one
  picture duration after the picture before it, and a B-picture, which no
  picture refers to (ISO/IEC 13818-2 6.1.1.11), is shown then too; the
  others have no presentation time. A picture lasts its frame period
  rounded down (3,753 ticks at 24000/1001). Decoding times are rebuilt as
  for H.264 reordering one picture (`DecodeTimes`), except a B-picture's,
  which keeps its presentation time. An MPEG-2 stream (not MPEG-1, which
  no measured file needed) ends one picture
  duration after its latest presentation time in the tail, whatever the
  step between its PES packets' times. Evidence: a capture with four
  pictures to a PES packet of 120 KB, one of field pictures each in a PES
  packet of its own, three captures whose first picture is a B-picture
  with a presentation time only, and streams crafted from `ffmpeg`'s at
  29.97 and 23.976 frames a second, regrouped one to three pictures (and
  5,000 bytes) to a PES packet, with every other PES packet's times taken
  out and starting one to five pictures in. Rejected: rebuilding a
  B-picture's decoding time, which gave the B-pictures that start those
  captures none; and ending the stream at the smallest step between its
  times, which ends the field-picture capture half a picture after its
  last field. Not explained, so left: a stream that never states a
  decoding time gives its first reference picture its presentation time
  less one picture (an I-picture) or its presentation time (a P-picture),
  and a reference picture after leading B-pictures the decoding time one
  picture after theirs, which no window over the presentation times
  gives (crafted streams only). For H.264 and HEVC the same exemption
  does not hold: a muxer of the corpus that states decoding times equal to
  the presentation times has `ffprobe` rebuild those of its non-reference
  pictures, while streams that state no decoding time for their
  B-pictures (an HEVC capture and crafted streams starting with a
  B-picture, or jumping forward before one) keep the presentation time.
  What tells the two apart is not found, so H.264 and HEVC keep the
  window for every picture.
- A field picture's `field_order` is its `top_field_first`, as a frame
  picture's is (`bb` for a capture whose first field is a bottom field,
  and for crafted field pictures of either parity with the flag clear;
  `tt` with it set). Rejected: `unknown` for a field picture, the rule
  until that capture.
- An SCTE 35 stream has no `codec_tag` (0, on three captures and crafted
  streams) unless its own descriptors register an identifier, which is
  then the tag, `CUEI` or any other; a stream of type 0x86 whose program
  registers no `CUEI` is not one of these, and keeps its own identifier or
  its stream type as the tag, as any other stream does (crafted streams of
  every layout). An SCTE 35 stream starts at the time of its first section
  that has one (the PCR before it) and, when the head read to the end of
  the file, ends at its last; one with no timed section is timed as a
  stream the file times nowhere. A section in the tail of a longer file
  would give `ffprobe` an end the probe does not read (none of the
  development files has one there).

**Selections.** `-show_streams` also prints the disposition and the tags of
a program's streams, empty unless `-show_entries` names their entries,
whenever the program's streams are printed; a printed program prints its
streams, as empty objects when none of their entries is selected
(`-show_entries program=program_id`).

**Long tags.** Sections are read with 16 MiB for tags over 1 MiB, all together,
as an audio encode reads them ("Source tags over 1 MiB" in
[transcode.md](transcode.md)). Where that does not give the tags `ffprobe`
shows, the file is read again without the long ones, under the reader's normal
limits (`Report::long_tags_differ`). The long tags are used only if:

- They all fit, in the reader and in the report, and the elements in them stay
  within `max_elements`.
- In an MP4 file, each tag is set once, by an item with one value of the kind its
  key has, no two keys differ only in case, and no text is invalid. `ffprobe`
  joins the values of a key, takes keys that differ in case for one, reads `loci`
  and `name` list items, and places the characters that replace invalid bytes
  otherwise.
- In a Matroska file with a long title, no text is invalid.

Two results differ from the pinned `ffprobe`'s:

- **A long Matroska tag that names a track and a second target**, such as a
  chapter, is printed for the track, as a short one is. `ffprobe` prints it only
  for the last target. RFC 9559 section 5.1.8.1.1.3 applies a tag to every track
  it names.
- **A long `comment` beside a `COMMENT` without a value** in an MP4 file is
  printed. `ffprobe` drops it.

Read without them, a Matroska file is printed without its long tags, and an MP4
file is refused where all its tags are printed. A Matroska title over 1 MiB is
refused, since the reader cannot leave it out. Nothing is said of a tag that is
left out. Rejected: a message that names the tags left out. The reader has to
search the tags it skips for their names, which costs a crafted file time.

**Prior art.** None read: every rule above was found by running the
pinned `ffprobe` on the fixtures, the development files and files crafted
with the pinned `ffmpeg`, and from the specifications. The frame-rate
estimate is the fit those crafted tests support (the variance of the times
around each standard rate's grid); a variant that also fits the grid moved
by half a frame is not used, since no measured file needs it.

**Gaps, each printed as unknown or left out, never guessed:** the
`amve` ambient viewing environment of MP4 video, and other values only
decoding shows;
TrueHD's sample format and DTS-HD profiles in Matroska; `r_frame_rate` where
`ffprobe` guesses from irregular timing, except for H.264 in MPEG-TS; and
the packet times of MP4 edit lists `ffprobe` rewrites (`KD-EDIT-*` of
`docs/known-divergences.md` describe the same differences for the packet
oracle). Each key's agreement is measured below.

### Frames

`-show_frames`, `-count_frames` and `-show_entries frame=…` decode the
selected streams with CoreAV's own decoders (`ffprobe/frames.rs`): H.264 in
a build with the `native-h264` feature, MP3, FLAC and PCM. A selected audio
or video stream of another codec, an attached picture, a subtitle stream, a
Matroska track stored compressed or encrypted, and an H.264 stream that may
code fields (`frame_mbs_only_flag` 0: `interlaced_frame`, `top_field_first`
and `repeat_pict` are not derived) are refused before anything is printed,
naming the option, the stream and the codec. Outside strict-safe mode the
command then goes to FFmpeg like any other refusal. Data and attachment
streams have no frames.

What the pinned `ffprobe` showed, on the fixtures and on files made with
the pinned `ffmpeg` (none of it read from FFmpeg's source):

- **When a frame is printed.** An audio frame right after its packet; an
  H.264 picture after as many later packets as the stream reorders
  (`has_b_frames`), the rest when the input ends. With `-show_packets`, both
  go in one array, `packets_and_frames`, in that order: `json` gives each
  element a `"type"`, and `flat` numbers packets and frames apart
  (`packets_and_frames.packet.0`, `packets_and_frames.frame.0`).
- **Times.** `pts` and `duration` are the frame's packet's. `pkt_dts` is the
  decoding time of the packet read when the frame is returned, unknown for
  the frames returned at the end. `best_effort_timestamp` is `pts`, unless
  the frames' `pts` went back more often than their `pkt_dts`; then it is
  `pkt_dts`. Frames of packets an edit list does not present are not listed.
- **Audio trimming.** The samples a packet's Skip Samples side data names,
  Matroska's `CodecDelay` at the start of a track, and the end of an MP4 edit
  list (a packet timed in samples that lasts less than its samples) are cut
  from `nb_samples`; `pts` and `pkt_dts` move past the samples skipped, and
  a frame cut whole is not listed.
- **Pictures.** `key_frame` is an IDR picture or a recovery point SEI
  message with `recovery_frame_cnt` 0; `pict_type` is the first slice's
  `slice_type`. `width` and `height` are the decoded picture's, except
  that a left cropping that is not a multiple of 64 luma samples is not
  applied. `pix_fmt` and the colour entries are what the sequence
  parameter set's video signal type states, the stream's where it states
  none; `sample_aspect_ratio` is the stream's; the `crop_*`, `interlaced_frame`, `top_field_first`,
  `lossless` and `repeat_pict` entries are 0. Side data: the stream's
  display matrix and a user data unregistered SEI message.
- **Where CoreAV's decoder stops.** On a damaged picture, or one outside
  what it decodes (H.264 above 8 bits), CoreAV's decoder stops where
  `ffprobe`'s conceals and goes on. So the listing is held in memory, up to
  64 MiB, and a stop within it is a refusal that hands the whole command
  over; a stop after it is an error (exit status 1). The message names the
  first packet that failed, in the order the packets are read, and the
  listing before it is the same on every run.

`tools/compat-corpus/frames.py` measures this in the fixture workflows: a
fixed set of commands (every writer, frames alone and with packets, one
stream type and all, `-count_frames`, an interval) on every fixture, each
pair either byte for byte what `ffprobe` prints or a refusal of a codec
CoreAV does not decode (H.264 counts as decoded when `ffprobe` gives it
as 8-bit 4:2:0). The pairs that do neither are listed in
`tools/compat-corpus/baseline-frames.json`, and any other fails the run.
An oracle timeout or crash always fails the run and cannot enter the baseline.
Fixture names must be unique across the supplied directories because baseline
keys name fixtures by filename; duplicates are refused before comparisons start.
On the fixtures, with FFmpeg 9.0.2, they come from what the packets
themselves print differently (packet durations, which frames take, and
packet side data), `truncated.mp4` and `nested_10000.mp4`, which
`-show_packets` rejects too, the track reference stream group `ffprobe` 9
lists for the timecode track of `timecode.mov`, and the damaged H.264 streams.
Monochrome H.264, which `ffprobe` gives as 4:2:0, is listed natively: the
decoder gives its pictures as 4:2:0 with neutral chroma
(`docs/design/h264.md`, "Monochrome").

## Fallback to FFmpeg

Implemented in `coreav-cli` (`fallback.rs` redacts and writes the log
line, `fallback_cmd.rs` finds and runs the program) under these rules. A
command that is not native (one refused above with exit status 4,
the commands that ask for no section included) runs the real `ffmpeg` or
`ffprobe` instead, unless strict-safe mode is on. With the fallback, the
compatibility command can stand in for FFmpeg in a pipeline that also runs
commands CoreAV does not implement.

### Strict-safe mode, for services that read untrusted input

`COREAV_STRICT_SAFE=1`, or `coreav --strict-safe COMMAND ...`, never runs an
`ffmpeg` or `ffprobe` program, in any build and for any command (maintainer
decision, 2026-10-30):

- **In place of a command.** A `coreav ffprobe` or `coreav ffmpeg` command
  that is not native is refused by name with exit status 4, as without the
  fallback.
- **As the decoder.** In a build with the `ffmpeg-fallback` backend
  (`decode.md`, "The FFmpeg fallback"), the backend is replaced by a
  stand-in that says which streams it would take and opens none. The
  policy's order is unchanged, so the native, dav1d and libvpx backends
  decode what they decode, `--exact` included, where the fallback comes
  first. When the order reaches the stand-in and no backend after it opens
  the stream, `coreav thumbnail`, `coreav transcode` and the `libx264`
  lines of `coreav ffmpeg` are refused with exit status 4, and the message
  names the codec, the build that decodes it without FFmpeg (`native-h264`,
  `dav1d`, `libvpx`) and turning the mode off. The refusal comes once the
  container is read and before any frame is decoded; the output path is
  never created, and the temporary file next to it is removed.
- **As the encoder** (`transcode.md`, "The encoder program").
  `--encoder ffmpeg` is refused, and `--encoder auto`, the default and what
  the `libx264` lines of `coreav ffmpeg` use, takes an `x264` program only
  and is refused when there is none, with exit status 4 and a message that
  names installing x264 and turning the mode off. An `x264` program the
  launcher would refuse (below), named by `--x264` or `COREAV_X264`, is
  refused the same way. All come before the input is read: a `coreav ffmpeg` line that names `libx264` takes its
  encoder from the command line alone, so in the mode it is refused
  without x264 even when its input turns out to hold no video to encode.
  For MP4/M4A streams with no explicit codec, CoreAV first probes and selects
  the streams, then checks the default encoders before decoding. Default
  libx264 requires x264 in this mode, and default AAC is refused because
  its encoder is the ffmpeg program. Explicit `-c copy` suppresses both defaults.
- **In the hidden entries.** `coreav` runs itself as its decode worker
  (`__coreav_worker`) and as the sandbox launcher of its encoder
  (`__coreav_exec`; `decode.md`, "The sandboxed worker"), before it
  parses any argument. Every launch clears the environment, so the mode
  travels in the arguments: in the mode the command starts them with
  `--strict-safe` right after the entry argument (`StrictSafe::entry`),
  and run directly they also read the variable. In the mode the
  worker refuses to host the FFmpeg backend (it sends an `Unsupported`
  error and exits with status 1), and the launcher refuses a program whose
  file name, or the name of the file it links to, begins with `ffmpeg` or
  `ffprobe` (exit status 126). A copy of FFmpeg under
  another name is not recognised, as an `x264` program that is FFmpeg
  under another name is not: the mode trusts the names the operator gives.
- **Without an enforced memory limit.** Where the sandbox's address-space
  limit cannot be enforced (`coreav_worker::enforces_memory_limit`: macOS,
  and outside Unix; `decode.md`, "Memory"), the mode starts no sandboxed
  process at all, so a stream that decodes to more than it declares cannot
  take the host's memory through one (maintainer decision, 2026-10-30).
  Every encoder is refused before the input is read, with exit status 4.
  The dav1d and libvpx backends are stand-ins like the FFmpeg one: a
  stream only they would decode is refused with exit status 4 when the
  decoder is chosen. That comes after CoreAV's own demuxer has read the
  container's headers and sample index in the `coreav` process, under the
  parse limits that hold in every mode, because the codec decides whether
  a sandboxed decoder is needed at all: the native H.264 decoder needs
  none. No packet is read for decoding and no decoder starts before the
  refusal. Run directly, the worker reads its `Open` message (at most
  2 MiB) and then refuses every backend, exiting with status 1; the
  launcher refuses every program before it starts one, with exit status
  126. The
  message begins `strict-safe: no enforceable memory limit for the sandbox
  on this platform`. The native H.264 decoder runs in the calling process,
  not in the sandbox, and still decodes. Outside the mode the budget stays
  advisory there.

`coreav thumbnail` and `coreav transcode` print the refusal as a
`coreav.error/1` object of kind `unsupported_feature`; `coreav ffmpeg` as
its other refusals, with the log line's `not_run` `strict_safe`.

One type decides all of them, `StrictSafe` (`coreav-cli`, `strict_safe.rs`),
made from the flag and the variable: the fallback asks it, a transcode's
encoder is an `Encoder` only it makes, the FFmpeg backend reaches the
decoder list only through `Decoders::push_ffmpeg`, which takes it, the
dav1d and libvpx backends only through `Decoders::push_sandboxed`, which
asks `StrictSafe::sandbox` (the one place that reads
`coreav_worker::enforces_memory_limit`), and the hidden entries ask it, the worker `StrictSafe::worker` and the
launcher `StrictSafe::program` (`coreav_worker::worker_main` and
`sandbox_exec_main` take the check from their caller), with the mode
carried to them by `StrictSafe::entry`. A new
command that decodes or encodes goes through the same list and the same
type. Rejected: a check in each command, which a new command could leave
out; and leaving the FFmpeg backend out of the list in strict-safe mode,
which would make a stream only FFmpeg decodes a rejected file (exit 1, "no
decoder") instead of a refusal that names the way out.

Under a link named `ffprobe` or `ffmpeg` every argument is the tool's, so
only the variable works there. Any value but empty and `0` turns it on, so
a mistyped value fails closed. This is the mode for a service that reads
files it did not make, and the user documentation and the commands' help
text present it first: only in this mode does no FFmpeg code run on the
service's input, in every build. Every bar of this note is measured in it.
A check that needs FFmpeg as the decoder or the encoder (`transcode.md`, B9;
the instruction counts of `thumbnail` and `transcode` in
`scripts/bench_guard.py`) runs outside it, with `COREAV_FALLBACK` naming no
program so that a refusal still stands.

The tests (`crates/coreav-cli/tests/strict_safe.rs`, in CI with the
fallback alone and with the native H.264 decoder alone) put a stand-in
`ffmpeg` on `PATH` and in `COREAV_FFMPEG` that leaves a file behind when it
runs, and check that none runs in the mode for `coreav thumbnail` (with
and without `--exact`), `coreav transcode` and a `coreav ffmpeg` `libx264`
line, and that it does run outside the mode. They also check that a
`libx264` line is refused without reading a missing input or a pipe no
one writes to, that an `x264` program named `ffmpeg` (by `--x264`, by
`COREAV_X264` or through a link) is refused, that the launcher run
directly refuses the stand-ins and a link to one and still runs `x264`,
also when only the arguments a launch in the mode passes turn the mode on,
and that the worker run directly refuses to open the FFmpeg backend.

### Which program runs

1. `COREAV_FALLBACK=<path>`: a directory names its `ffmpeg` and `ffprobe` (with
   `.exe` on Windows); a file names that program, for the tool its file name
   names. A relative path is taken from the working directory, never looked
   up on `PATH`. When the path names the other tool, does not exist or is not
   executable, nothing runs: the refusal stands (exit 4) with one more line
   that names the variable and the reason. It never falls through to `PATH`,
   which would run a different FFmpeg than the one asked for.
2. Otherwise the first `ffmpeg` or `ffprobe` on `PATH` that this process can
   run (on Unix, `access` with `X_OK`, so an execute bit for others only does
   not count) and is not this program, made absolute before it is logged or
   run (an empty element of `PATH` is the working directory): its file identity is compared with the running
   executable's, so the multicall link and a hard link to `coreav` are
   skipped. Windows has no file identity in Rust's standard library, so
   there the bytes are compared, which skips a copy of `coreav` too.
3. None found: the refusal stands, exit 4, as today.

Only a refusal is handed on. A file in a format CoreAV reads that it rejects
(exit 1), a malformed command (2) and an input that cannot be read (3) keep
their status: the rejection of a file is CoreAV's verdict on that file, and
handing it on would send FFmpeg exactly the files the checks stopped. No refusal writes
output, so no partial output exists. A refusal while the command line is
parsed comes before the input is opened, so FFmpeg gets standard input
unread; one while the job is planned or run comes once the input is read
("Refusal and exit codes"). Rejected: falling
back on exit 1 too, which a drop-in would like but which defeats the
checks; and a per-tool pair of variables, where one directory is how FFmpeg
installs both tools.

An input that no reader of CoreAV recognizes is a refusal, so FFmpeg reads
AVI, FLV, ASF, MPEG-PS, HLS playlists, AIFF, images, subtitle files and the
rest, or gives its own error. The first bytes decide, not the name:

- **Damage.** A damaged MP4, MOV, Matroska, WebM, WAVE or FLAC file still
  starts as one, and keeps exit 1 where CoreAV rejects it. `-f null` is the
  exception: a fault is a refusal there ([null-output.md](null-output.md)). A
  file whose start is lost too, or an empty one, is in no format that CoreAV
  can tell, and FFmpeg gets it.
- **Transport streams.** They have no signature but a sync byte every 188, 192
  or 204 bytes, and may start after other bytes. In a mebibyte of compressed
  data three such bytes stand in a row by chance in one file of six. So a stream
  that starts after 204 bytes or more, longer than the rest of a cut packet,
  and that cannot be read is no transport stream. Neither is one too short for
  three packets: one such byte then makes a stream, and it is the letter `G`,
  which `#EXT-X-TARGETDURATION` puts into every short playlist. A short stream
  that can be read stays native.
- **`-f` before `-i`.** The command names the format, so a file in another one
  keeps exit 1, and a missing one exit 3, whatever its name. An `ffprobe`
  command without sections hands every failure on, this one too.
- **Numbered images.** A name with one `%d` or `%03d` that is no file is a
  refusal too, because FFmpeg looks for the images it stands for, also as an
  entry of a concat list. Two percent signs, with or without decimal digits
  between them (`%%`, `%2%`, `%12%`), stand for one percent sign. FFmpeg finds
  no images for a name with a second number or with a `%` in any other use. Any
  other missing file keeps exit 3.
- **Concat lists.** With an output that is one of the listed files the command
  keeps exit 1 or 3: FFmpeg would write over its own input.
- **Pipes.** Neither tool opens a named pipe or a device as an input: FFmpeg
  gets it unread. Only a concat list is read from one, which
  is why a listed file in an unknown format then keeps exit 1.

### Running it

The program gets `-hide_banner` followed by the original arguments. It inherits
standard output and standard error. It inherits standard input unless CoreAV
supplies a replay file. The environment has one variable added. On Unix CoreAV
replaces itself with it (`exec`), so the process id, signals and exit status
are FFmpeg's; on Windows it starts the program, waits, and exits with its
exit code. It does the same on Unix if a thread still writes to a killed
decoder after one second, because `SIGPIPE` could then end CoreAV just before
the program takes its place (`decode.md`, "Time"). The program then reads the
same standard input. Ctrl-C reaches both, as they share a process group, but
CoreAV can end first. SIGTERM sent to CoreAV alone ends only CoreAV, and the
program runs to its end. A program that a signal ends gives the exit code 128
plus the signal's number. Either way the exit status of a fallback is the program's.

**Recursion guard.** The added variable is `COREAV_FALLBACK_ACTIVE=1`. A
`coreav` started with it set, to any value, empty and `0` included, never
falls back: it refuses (exit 4) with a line
saying the fallback led back to CoreAV. That stops a loop through a wrapper
script, or a copy of `coreav` under another name, that the path comparison
cannot see. The variable reaches FFmpeg's own children too, which is
harmless: it only turns the fallback off, never a native command.

**Notice.** One line on standard error before the program starts, never on
standard output, which carries `ffprobe`'s JSON or a piped
`-f mpegts -` and must stay byte for byte the program's:

    coreav: ran /usr/bin/ffmpeg instead (not native: -vf)

The reason is the option or property the refusal would have named. The
line is printed at every log level, `-v quiet` and `-loglevel quiet` included: a
quiet level silences FFmpeg's own messages, and the notice is CoreAV's
statement that FFmpeg's code ran instead of CoreAV's, which a caller who
asked for quiet output needs as much as any other. It costs one line on
standard error and leaves standard output untouched. A fallback is never
silent; the only way not to see the line is strict-safe mode, which refuses
instead. Rejected: leaving the line out under `-v quiet`, which would make a
service that runs everything quietly unable to tell from its own logs that
FFmpeg read its inputs.

**Log.** `COREAV_FALLBACK_LOG=<path>` appends one JSON line for every command
that was not native, whether it ran FFmpeg or was refused, whatever the log
level:

    {"time": "2026-10-29T08:00:00Z", "coreav": "0.1.0", "tool": "ffmpeg", "args": ["-i", "INPUT", "-vf", "VALUE", "-c:a", "copy", "OUTPUT"], "reason": "-vf", "ran": "/usr/bin/ffmpeg"}

`ran` is null when nothing ran, and `not_run` then says why: `strict_safe`,
`no_program`, `fallback_unusable` (`COREAV_FALLBACK` names nothing that can
run, or the program could not start) or `recursion_guard`. The line is
written before the program starts, since on Unix nothing of CoreAV runs
after it; a program that then cannot start (a script whose interpreter is
missing) adds a second line for the same command, with `ran` null and
`not_run` `fallback_unusable`, and the command exits 4. The file
is opened to append and each line is one write, so processes running at
once do not interleave lines. A log that cannot be written costs one line
on standard error, at every log level, and never stops the command.

`args` is redacted when the line is written, never left for a later step,
by allow-lists of enumerated public names: a part of the command is kept
only when it is one of the names listed for its place, or a time or an
integer where the table says so, and short identifier syntax alone never
qualifies, since a metadata key or a tag value can take that form too.
Every file name, URL and other bare argument becomes a placeholder (`INPUT`,
`OUTPUT`, `FILE`), and every other value becomes `VALUE`.

- **Option names.** An option is written as its base name (`-c`, `-map_metadata`),
  up to any `=` in it, when the pinned binaries' `-h full` lists it, and as
  `-OPTION` otherwise: after an option whose arity is unknown, a value that
  starts with `-` would otherwise be logged as an option name. An option off
  the listing is taken to have a value, which becomes `VALUE`. A stream-specifier suffix is kept only when it is a
  stream type or an index (`-c:v`, `-c:a:0`, `-b:1`); any other suffix becomes
  `:SPEC`, so `-c:m:comment:private_id` is logged as `-c:SPEC`.
- **Values:**

| Options | Value kept when it is |
|---|---|
| `-ss`, `-sseof`, `-t`, `-to`, `-segment_time`, `-hls_time` | a time in FFmpeg's syntax (`classify.is_time`) |
| `-threads`, `-hls_list_size`, `-max_muxing_queue_size`, `-reset_timestamps`, `-safe` | an integer |
| `-map`, `-select_streams`, `-map_metadata`, `-map_chapters` | a stream specifier of file index, type and index only (`0`, `-0:a`, `0:v:1`, `-1`); a metadata selector (`0:m:KEY:VALUE`) becomes `VALUE` |
| the codec options (`-c`, `-c:v` ...) | `copy`, or an encoder name the pinned `ffmpeg -encoders` lists |
| `-f`, `-segment_format` | a format name the pinned `ffmpeg -formats` lists |
| `-v`, `-loglevel` | a level name or number of FFmpeg's documentation, with its `+`/`-` flags |
| `-movflags`, `-fflags`, `-avoid_negative_ts`, `-hls_playlist_type` | flags or values the pinned FFmpeg's documentation names for that option, joined by `+` or `-` |
| `-of`, `-print_format`, `-output_format` | a writer of the vocabulary, with settings only of its documented names (`nokey`, `nk`, `noprint_wrappers`, `nw`, `print_section`, `p`, `item_sep`, `s`, `escape`, `e`, `compact`, `c`, `sep_char`, `hierarchical`, `h`) and a value of `0`, `1`, an `escape` mode, or one character |
| `-show_entries` | section names of the vocabulary, and keys on the list of keys CoreAV's sections print; every key of a tags section (`format_tags`, `stream_tags`, `packet_tags`, `chapter_tags`, `program_tags`) and every key off the list becomes `KEY`, so `format_tags=private_label` is logged as `format_tags=KEY` |

The name lists are taken from the pinned binaries' own listings and from the
documentation, committed with the implementation, never from the command
being logged: `scripts/fallback_names.py` generates
`crates/coreav-cli/src/fallback/names.rs` from FFmpeg 9.0.2's `-h full`,
`-encoders`, `-formats` and `ffprobe -sections`, and the keys from
`coreav ffprobe`'s source. CI checks the generated file with `python3 -I scripts/fallback_names.py --check DIR`, using the pinned oracle already installed in its `check` job. libaom-av1's private options are left out of it. The same redaction applies to `reason`, which names the option
or property the command was refused for, so a refusal of
`-show_entries format_tags=private_label` logs `format_tags=KEY` there too.

Every option outside the table, step 1's or not, keeps its redacted name
(`-OPTION` when it is off the listing) and loses its value. A command line can carry private data in places no list of
dangerous options foresees: `-headers "Authorization: ..."`, a URL with a
token, a proxy password, a metadata selector inside the vocabulary
(`-map 0:m:comment:...`), a metadata key in a stream specifier
(`-c:m:comment:...`) or in `-show_entries`. Keeping only enumerated public
names means the file holds nothing a user could not share, in every mode,
strict-safe included; the user still sees which option was not native, and
the project learns which commands to implement next. Rejected: accepting
any short lower-case identifier, which a metadata key satisfies; keeping
the values of the vocabulary's options, which lets a metadata selector or a
tag value through; logging the arguments as given and redacting on export,
which leaves private data on disk; and `classify.normalize` as the
redaction, which keeps the values of options it does not know.

A native command reads none of this: no lookup, no notice, no log line.

**What the fallback means for claims.** With the fallback, a command that
is not native runs FFmpeg's C code on its input, and in a build with a
decoder backend FFmpeg can decode or encode the video. The statement that no
FFmpeg code runs holds in strict-safe mode only, in every build, and every
place that makes it says so. It is not a statement that no C code runs: the
`dav1d` and `libvpx` backends are C libraries, sandboxed, in the builds that
have them.

**Not in 0.1.0: a shadow mode** that runs both tools and reports their
differences. It waits for what the fallback logs show (0.1.x).

**Tests of the implementation** need no FFmpeg: a stand-in program in a
directory named by `COREAV_FALLBACK` that prints its arguments and exits 7
shows the exit status passed through, standard output untouched, the
notice at every log level (`-v quiet` included), the log line, strict-safe refusing, and a
link to `coreav` in that directory stopped by the guard, and a `coreav
ffmpeg` command refused once its input is read (an output that exists)
handed over with the output untouched. The redaction has
its own regression cases, each a refused command with a private marker
string that must appear nowhere in the log line, `args` and `reason` alike:
`-c:m:comment:MARKER copy`, `-map 0:m:comment:MARKER`,
`-show_entries format_tags=MARKER` and `stream_tags=MARKER`, an inline
`-opt=MARKER`, `-headers "Authorization: Bearer MARKER"`, an input URL with
`MARKER` in its query, a codec value and a writer setting of `MARKER`, and a
command refused for the option that carries the marker.

## What is not here yet

A writer that clips audio alone (C15 and C19).
