# Native Opus encoder

This note defines CoreAV's own Opus encoder: what it codes, how it shares code with the decoder, which points the specification leaves open, and which commands reach it. It codes CELT-only packets at a constant, constrained or variable bit rate. libopus stays the default encoder of every build.

## Sources

The encoder is written from the text of RFC 6716 and RFC 8251 and from CoreAV's own decoder in `coreav-opus`. The decoder was written from the RFC and its reference code, so the encoder keeps that crate's BSD notice (`NOTICE`) and is not a clean-room work. The RFC's code (Appendix A), RFC 8251's patches, libopus and other encoders were not read for it. libopus and FFmpeg run as black boxes: samples and options in, packets out.

Every decision below names its source: a clause, the decoder, a black-box observation, a derivation given here, or a measurement on the tuning set of [`opus-quality.md`](opus-quality.md). Where the text only says that an encoder decides something, the method here is derived from what the bitstream does with the decision, and is not a reconstruction of another encoder's.

## Scope

| | Coded | Left to libopus |
|---|---|---|
| Mode | CELT-only, full band | SILK, Hybrid, narrower bands |
| Channels | 1 and 2 | Surround |
| Packets | One frame of 20 ms | Other durations |
| Rate | Constant, constrained and variable, 64 kbit/s and up, at most 1,276 bytes a packet | Lower rates |
| Input | 48 kHz | Other encoder rates |

The size limit is RFC 6716 3.4 R2: a frame of at most 1,275 bytes, after the byte that describes the packet.

## One traversal, two coders

The encoder has to take every integer decision the decoder takes, in the same order: which symbols the budget still allows, how the bits divide between the bands, how a band splits. Two copies of that code would drift, so there is one. The part of a frame between the range coder and the synthesis is generic over a coder:

- Each call takes the value to code and returns the value coded. The range decoder ignores the argument and returns what it read. The range encoder writes the argument and returns it.
- A symbol with a model of its own (a Laplace residual, a split's angle) passes two functions: from a position in the range to the symbol, for the decoder, and from a value to its place in the range, for the encoder.
- A constant of the coder says which side runs. The decoder's folding, noise and reconstruction, and the encoder's measurements, compile only into their own side.

Energies are quantized and reconstructed by the same lines, so the encoder predicts from exactly the `f32` values the decoder holds. The encoder does not reconstruct the shapes: no symbol depends on them.

Rejected: a separate encoder traversal checked by differential tests. It leaves the decoder untouched but doubles about 1,300 lines that must stay identical.

The shared code must not change the decoder. Every sample of the twelve RFC 8251 vectors keeps its pinned hash, and the instruction count of decoding them stays within 0.5%.

## Points the text leaves open

### Settled by the decoder

These rules of the bitstream are missing from the RFC's prose, or the prose contradicts itself. The decoder already implements them, and the RFC 8251 vectors check it.

- The tables the prose only names: the coarse energy's model, the pulse cache and its caps, the reservation for the intensity band.
- The coarse energy's inter-frame coefficients, and the order and budget test of every symbol of the frame.
- The probability models of a split's angle, and how the bits divide between the halves.
- The range update of a first symbol. 5.1.1 prints `rng - rng/ft * (fh - fl)`; the decoder's update in 4.1.2, which the encoder must mirror, is `rng - rng/ft * (ft - fh)`.
- The direction of the allocation trim. 4.3.3 says that values above 5 favour the higher bands, 5.3.4.2 the lower ones. The allocation's arithmetic agrees with 5.3.4.2.

### Settled here

The text does not decide these. Each affects quality only; any choice gives a valid stream.

| Point | What the text says | Choice |
|---|---|---|
| Intensity stereo, 68 to 84 kbit/s | Table 66 prints the row as "84-84" | 68 to 84, the only reading that leaves no gap between its neighbours |
| Band skipping | 5.3.4.3 compares with 1/2 "bit/sample", without saying whether a stereo band's samples are those of one channel or both | Both: the bits compared are both channels' |
| Which signal an intensity band codes | 4.3: "the mean of the left and right channels" | The least-squares mean below |
| A band without energy | Nothing | A floor of -9, below |
| Input outside full scale | Nothing | Kept to ±256; a sample that is not finite reads as 0 |
| When a frame is transient | 4.3: short transforms and time-frequency changes are for transients | The cheaper of the two, by the estimate below |
| The weight of a time-frequency change | 5.3.6: the L1 norm against the bits of the change | The estimate below, which gives both in bits |
| How tonal a signal is | 5.3.7: a histogram of four bins, without their edges | The lowest bin alone, up to the lowest quartile of a normal distribution |
| How far the trim moves | 5.3.4.2: up to 2 for the tilt, up to 4 for the correlation | Linear, with one scale each |
| Unit of the boost's thresholds | 5.3.4.1: "log-energy" | The bitstream's, 6 dB (4.3.2.1) |
| Pitch search | 5.3.1: continuity, and no multiples of the period | Below |
| How a variable rate varies | 2: by "varying the target on a per-frame basis"; 2.1.8: constrained is a bit reservoir | Below |

**Intensity signal.** The decoder plays one unit vector `m` in both channels, scaled by each channel's own amplitude, `L` and `R`, and with an optional sign `s` for the right. With unit shapes `l` and `r`, the squared error `|L l - L m|² + |R r - s R m|²` is least for `m` along `L² l + s R² r`, with `s` the sign of `l · r`.

**Energy floor.** The decoder's prediction raises an energy below -9 to -9 (4.3.2.1's clamp, in the decoder), so a lower value costs bits again in every frame. At -9 the loudest band's amplitude is below a fifth of a 16-bit step, but de-emphasis raises it: a frame with every band at the floor plays noise of 1.25 steps RMS, or -88 dBFS. A frame whose samples all stay below half a step, which 16 bits would round to 0, is therefore coded as silence. Louder input that is quieter than that noise keeps it.

**Input range.** 256 times full scale keeps every band's amplitude below 2^32, where the decoder limits it.

## The encoder

For each packet of 960 samples a channel:

1. **Pre-emphasis**, the inverse of 4.3.7.2's filter, on samples scaled to 16 bits.
2. **Pitch pre-filter** (5.3.1), below.
3. **MDCT** with the low-overlap window of 4.3.7, once as 960 coefficients and once as eight transforms of 120. Each is the transpose of the decoder's inverse transform, scaled by 2 over its size, and runs on the same FFT.
4. **Bands** (5.3.2): each band's amplitude, and its shape divided by it.
5. **Decisions**: one plain value, below, and the packet's size.
6. **Coding**: the shared traversal. Coarse, fine and final energies take the nearest value (5.3.3). An angle is the arc tangent of the two halves' norms, rounded to its resolution. Pulses are searched as 5.3.8.1 describes: a projection onto the pyramid of K - 1 pulses, then one pulse at a time where it raises the correlation most. The index is 5.3.8.2's.
7. **Finalization** (5.1.5) into a packet of the exact size.

The size is fixed before the first symbol, because every budget test of the bitstream uses it.

### Estimating bits

Three decisions compare ways to code the same coefficients, and all use one estimate. 5.3.6 takes the L1 norm as the entropy of a Laplacian source. The differential entropy of `N` such values with mean magnitude `a` is `N log2(2e a)`. Two representations of a band are compared as shapes, whose L2 norm is 1 in both, so at equal relative noise their costs differ by

    N log2(L1 of one / L1 of the other)

bits. The estimate needs no weight between distortion and rate. It assumes that every coefficient is coded finely, which is less true the fewer bits a band has, so one factor from 0 to 1 scales it. The factor is measured.

A band more than 60 dB below the frame's loudest does not count, here or in the spreading, trim and boosts. Such a band can hold nothing but the rounding noise of 16-bit input, whose shape says nothing about the sound. On generated audio at 64 kbit/s mono, counting every band gave a steady chord short transforms and a PEAQ grade of -3.19, against -2.49 without those bands.

### Decisions

| Decision | Value | Source |
|---|---|---|
| Silence flag | Set when every sample the frame covers is below half a 16-bit step | 4.3, Table 56; the energy floor above |
| Pitch pre-filter | Below | 5.3.1, 4.3.7.1 |
| Time-frequency changes | The least total of the estimate and the symbols' own bits over all bands, for each `tf_select`, by the Viterbi algorithm | 5.3.6; probabilities of 4.3.4.5, levels of Tables 60 to 63 |
| Transient | Short transforms where their total, time-frequency changes included, is below the long one's by a measured margin | The estimate |
| Anti-collapse | On in a transient frame | 4.3.5: the noise takes the least energy of the last two frames, so it stays quiet before an attack |
| Coarse energy | Coded with and without prediction, and the shorter kept | 5.3.3 |
| Spreading | By tonality, below | 5.3.7 |
| Band boosts | One where `2 E_j - E_j-1 - E_j+1` is above 2, two where it is above 4; none in the first and last band, which have one neighbour | 5.3.4.1 |
| Allocation trim | 5; up to 2 more where the energies fall with frequency, up to 2 less where they rise, and up to 4 less for correlated channels | 5.3.4.2 |
| Band skipping | 1/2 bit a sample, 7/16 for a band coded in the last frame, 9/16 for one that was not | 5.3.4.3 |
| Dual stereo | Unless the L1 norm of mid and side over `bins + 13` is below that of left and right over `bins`, both over the `bins` coefficients of the first 13 bands | 5.3.5 |
| Intensity stereo | From the requested bit rate, not the packet's, less 80 bits a frame | Table 66 |

- **Tonality.** In a band of more than 8 coefficients (5.3.7), each magnitude is scaled so that their mean square is 1 and compared with 0.319, the lowest quartile of a normal distribution's magnitude. Noise leaves a quarter of the coefficients below it, and a tone most of them. The tonality is that share less a quarter, averaged over the bands by width. Two measured thresholds separate spreading 3, 2 and 1. Spreading 0 is used only if it wins on the tuning set.
- **Width at low rates.** Bands that get no bits are folded from one mid channel. At 64 kbit/s stereo, sound of opposite phase in the two channels therefore comes back in phase above 12 kHz, where libopus keeps it up to 15.6 kHz. From 128 kbit/s it keeps its phase up to 20 kHz.
- **Trim.** The tilt is the least-squares slope of the bands' energies. The correlation is the mean of `l · r` over the first 8 bands, or 0 if that is negative. Each is multiplied by a measured scale and cut to its range.

### Pitch pre-filter

The decoder's post-filter adds to each output sample a multiple of its own output one period earlier. The pre-filter subtracts the same multiple of its input: it has the same coefficients and reads the unfiltered signal, so without quantization the two cancel. It runs over the 1,080 samples of the frame's window, and changes parameters where the decoder does, over the 120 samples from the 120th with the window's square. RFC 6716 4.3.7.1 prints both outer taps on the same sample; the decoder has them on either side of the period.

- **Period.** The normalized correlation of the window with the signal one period earlier, over the periods 15 to 1,022. It is searched at a quarter of the sample rate and refined at the full rate. Only a peak counts, because a slow signal also resembles itself a few samples later.
- **No multiples.** A half, third, or further whole fraction of the best period replaces it if its correlation is at least a measured share of the best.
- **Continuity.** A period near the last frame's wins against one within a measured share of its correlation.
- **Gain and taps.** The pair of gain, in steps of 3/32, and tap set that leaves the least energy, for that period and with the correlation of the filtered samples reduced by a measured power of itself. Without that, the gain would suit a decoder that has the signal, while the real one feeds back its own noise. On generated speech at 64 kbit/s mono, a power of 2 gives a PEAQ grade of -1.39 against -1.58 without it.
- **On or off.** On where the correlation is above a measured threshold. The filter's symbols cost 11 to 17 bits.

### Rate

A constant rate gives every packet the same size. The other two move bits between frames.

- **Demand.** A frame's demand is how predictable it is, in bits a coefficient: the estimate above between its chosen transform's shapes and evenly spread ones, plus half the binary logarithm of the energy that the pre-filter takes away. The filter turns a tone's sparse shapes into flatter ones, so without its share a filtered tone would count as noise.
- **Variable.** A packet's size is the nominal size plus a slope times the demand's distance from a fixed reference, and times the root of the nominal size. Relative to the nominal size, the change so falls with the root of the rate, as libopus's does: on a generated chord it adds 101% at 64 kbit/s stereo, 83% at 96, 70% at 128 and 50% at 192. A packet has at least half and at most twice the nominal size, and at most 1,276 bytes. The reference is the demand at which the tuning set's median rate is libopus's. The slope's sign is measured too: the estimate says that a sparse frame costs fewer bits at equal noise, but noise beside a tone may be easier to hear.
- **Constrained.** The same, with a reservoir (2.1.8): packets run at most 640 bytes ahead of the nominal rate, and bytes that a small packet saves only refill it. On generated audio at 64 kbit/s, libopus's constrained packets run at most 4.1 packets of 160 bytes ahead, and more bytes at higher rates.
- **Silence.** A silent frame needs one symbol of 15 bits, and takes 3 bytes in the variable modes, the least that libopus writes too. Its unused bits are not given to later frames.

The slope is the one that scores best at equal measured rates on the tuning set, among those that keep the rate limits under "Verification".

### Packets and delay

At a constant rate a packet holds the bit rate times 20 ms, rounded to the nearest byte, its first byte included. The pinned FFmpeg's `-c:a libopus -vbr off` gives the same sizes at nine rates from 64,000 to 255,999 bits a second, and rounds a half up. libopus 1.4 rounds down instead, so against such a build only whole bytes a packet agree.

The transform needs 120 samples of look-ahead. The encoder delays its input by 192 more, which its decisions do not use, so that its pre-skip is the 312 samples of libopus's `audio` application (`docs/design/transcode.md`, "Opus audio"). A file then keeps the packet count, timestamps and trimming that libopus gives it.

## Selection

`coreav --native-opus-encoder ffmpeg -i in.mka -c:a libopus out.opus` prefers the native encoder. The flag stands before the subcommand for the reasons `docs/design/cli-native-h264.md` gives for its own, and cannot be combined with that one: the two would need a common retry. The `native-opus-encoder` Cargo feature enables it, and is absent from the default, `release-default` and `release-full` builds. It includes `libopus`, which takes what the native encoder does not.

The command line is parsed and planned as before. When its settings are known, the native encoder takes the encode if all of these hold, and libopus runs as before otherwise:

- a 48 kHz encoder rate, and mono or stereo;
- 64,000 bits a second or more, given or by default, in packets of at most 1,276 bytes;
- the `audio` application, 20 ms packets, and a compression level of 10, each given or by default;
- no `-cutoff` bandwidth, `-fec` or `-packet_loss`;
- not in strict-safe mode, which keeps its existing encoder and policy.

The native encoder runs in the calling process. It is safe Rust, and what it reads is decoded samples, never a file or a packet. It checks the encode's deadline before each packet and before it succeeds. Its packets pass the reader that checks the libopus process's output, and the same count, spool and container code. The summary and the Ogg `encoder` tag name `coreav-opus` instead of libopus.

## Verification

- **Final range.** For mono and stereo at rates from 64 kbit/s to the largest packet, on tones, noise, clicks, silence and samples beyond full scale, the encoder's final range equals CoreAV's decoder's and libopus's on every packet. RFC 6716 5.1 calls this comparison "a powerful tool". libopus answers through its public `OPUS_GET_FINAL_RANGE` request, which `scripts/opus_final_range.py` calls in the system's library.
- **Any decision.** The same check runs with random legal decisions in place of the encoder's own, which covers paths of the shared code that those leave out.
- **Any input.** Random samples, NaN and infinities included, never panic or give an invalid packet.
- **Parts.** Every Laplace value, pulse vectors and angles are coded and decoded back. The MDCT is compared with its definition.
- **Decoder.** The pinned hashes and the instruction count above.
- **Selection.** Without the flag, a build with the feature writes the bytes it wrote before. With it, every excluded option gives libopus's bytes.
- **Sizes.** The final range agrees at every packet size from the least the variable modes give to the largest.
- **Pre-filter.** Without quantization, the decoder's post-filter gives the signal back, across changes of period, gain and taps.
- **Rate.** The reservoir is never exceeded. For each tuning source, the native rate is 0.85 to 1.15 of libopus's at the same `-b:a`, and the median is 0.95 to 1.05: the limits of bar O3 (`docs/design/transcode.md`).

### Quality

The bar is the one of [`opus-quality.md`](opus-quality.md), "Judging the native encoder": PEAQ above FFmpeg's `opus`, with the whole interval above zero on both sets.

Decisions are added one at a time, at a constant rate, in the order below. Each is compared with the encoder before it on the tuning set, at equal packet sizes, so the two differ in nothing else.

1. Time-frequency changes, transients and anti-collapse
2. Spreading, trim and boosts
3. Coarse energy and dual stereo
4. Pitch pre-filter
5. Variable and constrained rates

A measured value is picked from at most five candidates, fixed before they are scored. A decision that adds less than 0.01 to the mean, about the error that the choice of offsets leaves, keeps its fixed value: no transient, time-frequency change, boost, dual stereo or pre-filter, spreading 2 and trim 5. This note then records the value and the scores behind it.

The instruction count beside libopus is reported and is not a bar here.
