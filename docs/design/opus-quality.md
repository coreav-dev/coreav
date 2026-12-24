# Measuring Opus encoder quality

A native Opus encoder needs a score to steer by before it exists. This note defines how `scripts/opus_quality.py` measures the quality and cost of an Opus encoder, the test each metric has to pass before it may judge one, and how the metric that passed judges the [native encoder](opus-encoder.md).

## Encoders

Each encoder is a black box: PCM and options in, packets out, decoded by the same FFmpeg (`scripts/oracle-ffmpeg.env`).

| Arm | FFmpeg options | Role |
|---|---|---|
| `c10` | `-c:a libopus -compression_level 10` | Reference |
| `c5` | `-c:a libopus -compression_level 5` | A step between the reference and the anchor |
| `c0` | `-c:a libopus -compression_level 0` | Anchor, expected to be worse |
| `cbr` | `c10` with `-vbr off` | What constant rate costs |
| `ffmpeg` | `-c:a opus -strict experimental` | Anchor, FFmpeg's own encoder, expected to be worse |

Stereo is requested at 48, 64, 96, 128, 160 and 192 kbit/s, mono at 48, 64, 80, 96 and 128.

## Sources

There are 21 recordings, 11 for tuning and 10 for checking, plus two generated ones that are reported but judge nothing. No recording is in both sets. Each source gives up to three excerpts of 10 seconds, taken near its quarter points and never from a fade or silence.

| Kind | Tuning | Check |
|---|---|---|
| Music | 5 | 5 |
| Speech | 2 | 2 |
| Mixed | 2 | 1 |
| Ambient and effects | 2 | 2 |

Every source carries a recorded open licence and is stored losslessly at 44.1 kHz or more. A file was left out if it is shorter than 10 seconds, heavily clipped, limited to a narrow band, or if its spectrum falls by more than 20 dB between neighbouring 1 kHz bands from 14 to 20 kHz, the mark of an earlier lossy encoding. That test cannot prove a file never was one. Media and excerpts never leave the runner; the reports hold scores under neutral labels, and the file names behind the labels are kept in private storage beside the recordings. A storage error is logged as its kind alone, and the bucket's name reaches the job as a secret, so that the logs mask it.

The set has no applause and no castanets. The generated clicks and bells stand in for them as a diagnostic. Its kinds come from the sources' descriptions and spectra, not from listening.

## Metrics

| Metric | Tool | Use |
|---|---|---|
| `visqol` | ViSQOL's JAX port, audio mode, 48 kHz (Apache-2.0) | Candidate score |
| `peaq` | GstPEAQ, basic version (LGPL-2.0-or-later) | Candidate score |
| `peaq_advanced`, `vnsim` | GstPEAQ's advanced version; ViSQOL's similarity before it is mapped to a score | Reported only |
| `band_error_db`, `noise_to_mask_db`, `pre_echo_db`, `width_error_db` | `scripts/opus_quality.py` | Finding the cause of a bad source |

The tools run in continuous integration only, from fixed commits, and nothing of them is linked or shipped.

- **ViSQOL hears mono.** It mixes stereo down before it compares, which distorts its stereo scores. On ten other stereo clips the mix scored 16 kbit/s above 64 on eight, and scoring left and right apart did so on none. Damage to the stereo image shows only in `width_error_db` and, in part, in PEAQ.
- **GstPEAQ is not a conforming PEAQ.** Its authors state that it misses the tolerances of ITU-R BS.1387.
- **The basic version judges.** On the generated clicks the advanced version returns a grade near +0.2 for every encoder at every rate, although the grade ends at 0.
- **GstPEAQ sometimes stalls.** A rare call never ends. It is stopped after a minute and repeated, and the count of repeats is kept.

Waveform signal-to-noise ratio is not used: Opus replaces some bands by folding and noise on purpose.

## Comparison

A requested rate says little about the size of the output, so scores are compared at the packets' measured rate.

1. For each excerpt, every arm gives a curve of score over the logarithm of the measured rate, straight between points.
2. The difference between an arm and `c10` is the mean gap between the two curves over the rates both cover.
3. A source's difference is the mean over its excerpts.
4. The interval is the 95% percentile interval of the mean over sources, from 10,000 resamples of the sources.

**A metric is usable when both anchors' intervals lie below zero on the tuning set and again on the check set.** A metric that fails is not used to judge an encoder. This rule, the split of the sources and the choice of PEAQ's basic version were fixed before any recording was scored.

Results are summarized only when they hold every score and cost of the prepared excerpts, each once.

## Cost

The cost is the extra cost of an FFmpeg command that encodes Opus over the same command transcoding to PCM, at FFmpeg's default rate (64 kbit/s mono, 96 kbit/s stereo). It is not the encoder's cost alone: the baseline has a PCM encoder of its own, and the difference holds whatever else FFmpeg does only for Opus. FFmpeg's `opus` takes floating-point samples, for example, so its command converts the 16-bit input and the baseline does not. Callgrind counts the instructions of one 10-second excerpt per source. User CPU time is the median of seven shuffled rounds over 300 seconds of audio; hosted runners differ from each other, so only ratios within a run mean anything.

## Result

ViSQOL fails the test and PEAQ passes it. The numbers are in [`bench/opus-quality/results.json`](../../bench/opus-quality/results.json). Below, negative is worse than `c10` at the same rate, on each metric's own scale.

| Metric | Anchor | Tuning, mean and interval | Check, mean and interval |
|---|---|---|---|
| `visqol` | `ffmpeg` | +0.022 (-0.017 to +0.059) | +0.016 (-0.018 to +0.058) |
| `visqol` | `c0` | +0.009 (-0.003 to +0.020) | -0.011 (-0.031 to +0.006) |
| `peaq` | `ffmpeg` | -0.290 (-0.438 to -0.154) | -0.295 (-0.511 to -0.130) |
| `peaq` | `c0` | -0.145 (-0.331 to -0.006) | -0.217 (-0.447 to -0.038) |

- **ViSQOL is not used to judge an Opus encoder.** It does rise with rate, from 4.18 at 48 kbit/s to 4.69 at 192 for stereo `c10`, but it does not tell the encoders apart at one rate. Mixing down to mono distorts the stereo scores in the anchors' favour, but ViSQOL also fails without it: on the mono sources alone both anchors lie within 0.005 of `c10`, and on the ten other clips it ranks neither anchor below `c10` when left and right are scored apart or the clips are encoded as mono. The port is not the reason either, since it gives the nine published conformance scores that were tried within 0.002.
- **PEAQ puts `ffmpeg` below `c10` on all 21 sources and `c0` on 18.** The `c0` result is the narrower one: its tuning interval ends just below zero, and three sources with gaps of 0.8 to 1.0 carry most of the mean, while the median gap is about 0.09 on both sets. The tuning result depends on one recording: without `music-4` the interval reaches +0.015 and `c0` fails. The pass does not come from the lowest rates: over measured rates of 64 kbit/s and up, all four intervals still lie below zero. PEAQ does not separate `c5` from `c10` on either set, so it cannot show that an encoder has reached one rather than the other. It has little room left from 96 kbit/s mono and 160 kbit/s stereo.
- **Nobody listened.** That the anchors sound worse is an assumption about the encoders. A metric that agrees with it has passed a necessary test, not a sufficient one.

At FFmpeg's default rates `libopus` codes these sources in CELT alone. The extra cost of the FFmpeg command over a PCM transcode there, per second of audio:

| Arm | Mono, million instructions | Stereo, million instructions | Stereo against `c10` |
|---|---|---|---|
| `c10` | 39.3 | 63.7 | 1.00 |
| `c5` | 28.5 | 43.8 | 0.66 |
| `c0` | 15.3 | 26.6 | 0.41 |
| `ffmpeg` | 15.7 | 259.5 | 3.99 |

These are medians over the sources, the two generated ones included in stereo. With `c10` the command takes about 5 ms of CPU time more per second of mono audio, and 8 ms more for stereo, on a hosted runner.

## Judging the native encoder

PEAQ judges the native encoder against FFmpeg's own, `ffmpeg` in the table above.

**The bar.** At equal measured rates, the native encoder's mean PEAQ gain over `ffmpeg` has its whole 95% interval above zero on the tuning set and again on the check set, for one commit in one rate mode, with its rates on both sets within the limits below.

It uses the comparison above with `ffmpeg` as the reference and three changes:

- **Frame offsets.** Every excerpt is scored four times, starting 0, 270, 540 and 810 samples into it, each time over the same length, 499 frames. A source's difference is the mean over its excerpts and offsets. The interval still resamples sources alone, since offsets of one recording are not independent evidence.
- **Rates.** The native encoder starts at 64 kbit/s, so it is requested at 64, 80, 96 and 128 kbit/s mono and at 64, 96, 128, 160 and 192 stereo. `ffmpeg` is also requested at 32 and 48 kbit/s, and at 192 mono and 256 stereo, so that its curve holds the variable rates of easy and hard excerpts. A recording whose two curves share less than half an octave ends the run. A generated clip may be left out instead: `ffmpeg` writes no packets in the silence between the clicks, so its curve there lies far below the others.
- **Metrics.** Only basic PEAQ is computed, with the four diagnostics. `c10` and `cbr` are scored beside it for scale and judge nothing.

**Why offsets.** Where the 20 ms frames fall on an attack changes the score. On ten other music clips at six offsets, the gap between `ffmpeg` and `c10` varied within a clip with a standard deviation of 0.095 (root mean square), and 0.27 on the worst. Four offsets halve that error for a clip. They hardly narrow the interval, because the clips differ from each other far more, by 0.58. The offsets are evenly spread over a short transform's 120 samples and nearly so over a frame.

**What the bar asks.** The first measurement's scores, compared in the same way from 64 kbit/s up but at one offset and without `ffmpeg`'s added rates, place libopus's settings against it. This was computed after those scores were known, and it chose nothing about the bar.

| Arm | Tuning, mean and interval | Check, mean and interval | Above zero on both |
|---|---|---|---|
| `c10` | +0.261 (+0.144 to +0.393) | +0.281 (+0.128 to +0.484) | yes |
| `c5` | +0.256 (+0.151 to +0.376) | +0.284 (+0.132 to +0.481) | yes |
| `cbr` | +0.255 (+0.106 to +0.419) | +0.273 (+0.110 to +0.493) | yes |
| `c0` | +0.117 (+0.031 to +0.214) | +0.054 (-0.037 to +0.140) | no |

Complexity 0 misses on the check set, so the bar asks for more than libopus's least effort. A constant rate is enough to meet it.

**Tuning and check.** Choices are made on the tuning set alone, which may be scored as often as needed. The check set is scored once, when the encoder is finished, for that encoder alone at its default variable rate, the one FFmpeg's default command asks for. If it misses there, the result stands as measured, and a later change is not judged on that set as if it were new.

**Mono.** The tuning set has one mono source and the check set four. While tuning, the stereo tuning sources are also mixed to mono and scored against `ffmpeg`. Those scores are reported apart and are not part of the bar, and a mix whose curves share too few rates is left out.

**Candidates.** A tuning run scores one encoder and at most five that change it. A candidate is kept if its mean gain over the first is at least 0.01, about the error that the choice of offsets leaves.

**Rates against libopus.** For each source and requested rate, the native encoder's rate is 0.85 to 1.15 of libopus's at complexity 10, and the median of those ratios is 0.95 to 1.05. These are the limits of bar O3 (`docs/design/transcode.md`). A constant rate is held against `cbr`, a variable one against `c10`, and so is a constrained one, whose libopus counterpart is not scored. Every native file also has to lie within the rates of `ffmpeg`'s curve. Gains count only at rates that both curves cover, so an encoder that spends more on the requests it codes badly would otherwise have them left out.

**The verdict.** Each report says whether an encoder passes its own set. The `bar` command reads both reports and gives the verdict. It refuses a tuning report that did not score the check set's commit in the same mode.

**What an encoder can reach.** On recordings, an encoder is built only from a commit on a branch of this repository, and its build is never saved to a cache. It runs as an unprivileged user with an empty environment and no network, and reads one excerpt at a time. The originals are deleted before any encoder starts, and the run ends if that user can read the prepared excerpts. One step of the same job fetches the recordings with the storage credentials, because passing excerpts between jobs would publish them. The logs are public, so a failure names the step and never shows what a program printed or a file's tag held.

**What a run refuses.** A native file whose encoder tag is not that of `coreav-opus`, since a command the native encoder does not take goes to libopus without a message; a native file of another length or number of channels; a score that is not a number; results that are not exactly the set's; and on the check set, any other choice of encoders.

**What a person has to check.** The tag is only what the program wrote. A commit that puts libopus's packets under `coreav-opus`'s tag would pass every check above, so a person has to read the judged commit before a verdict counts.

The report also gives each source's gain, and the mean score and measured rate at each request. A pass says that PEAQ prefers the encoder to FFmpeg's. It does not say that listeners do.

## Running it

A manual run of the `opus-encode` workflow with `measure: quality` runs all of it. A pull request that changes the tool runs it on the generated sources alone.

With `measure: native` the run judges the native encoder with `scripts/opus_native_quality.py`, which holds the bar and its thresholds as constants. `set` is `tuning` or `check`, and `arms` names the encoders as `NAME=VBR@COMMIT`, for example `base=off@<commit> short=off@<commit>`. Each is built from its commit in a job without credentials. After both sets, `python3 -I scripts/opus_native_quality.py bar TUNING CHECK` reads the two runs' `opus-native.json` reports and prints the verdict.
