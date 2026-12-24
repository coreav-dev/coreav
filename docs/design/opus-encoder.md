# Native Opus encoder

This note defines CoreAV's own Opus encoder: what it codes, how it shares code with the decoder, which points the specification leaves open, and which commands reach it. It codes CELT-only packets at a constant bit rate. libopus stays the default encoder of every build.

## Sources

The encoder is written from the text of RFC 6716 and RFC 8251 and from CoreAV's own decoder in `coreav-opus`. The decoder was written from the RFC and its reference code, so the encoder keeps that crate's BSD notice (`NOTICE`) and is not a clean-room work. The RFC's code (Appendix A), RFC 8251's patches, libopus and other encoders were not read for it. libopus and FFmpeg run as black boxes: samples and options in, packets out.

Every decision below names its source: a clause, the decoder, a black-box observation, or a derivation given here.

## Scope

| | Coded | Left to libopus |
|---|---|---|
| Mode | CELT-only, full band | SILK, Hybrid, narrower bands |
| Channels | 1 and 2 | Surround |
| Packets | One frame of 20 ms | Other durations |
| Rate | Constant, 64 kbit/s and up, at most 1,276 bytes a packet | Variable, constrained, lower rates |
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

**Intensity signal.** The decoder plays one unit vector `m` in both channels, scaled by each channel's own amplitude, `L` and `R`, and with an optional sign `s` for the right. With unit shapes `l` and `r`, the squared error `|L l - L m|² + |R r - s R m|²` is least for `m` along `L² l + s R² r`, with `s` the sign of `l · r`.

**Energy floor.** The decoder's prediction raises an energy below -9 to -9 (4.3.2.1's clamp, in the decoder), so a lower value costs bits again in every frame. At -9 the loudest band's amplitude is below a fifth of a 16-bit step.

**Input range.** 256 times full scale keeps every band's amplitude below 2^32, where the decoder limits it.

## The encoder

For each packet of 960 samples a channel:

1. **Pre-emphasis**, the inverse of 4.3.7.2's filter, on samples scaled to 16 bits.
2. **MDCT** of 960 coefficients with the low-overlap window of 4.3.7. It is the transpose of the decoder's inverse transform, scaled by 2/960, and runs on the same FFT.
3. **Bands** (5.3.2): each band's amplitude, and its shape divided by it.
4. **Decisions**: one plain value, below.
5. **Coding**: the shared traversal. Coarse, fine and final energies take the nearest value (5.3.3). An angle is the arc tangent of the two halves' norms, rounded to its resolution. Pulses are searched as 5.3.8.1 describes: a projection onto the pyramid of K - 1 pulses, then one pulse at a time where it raises the correlation most. The index is 5.3.8.2's.
6. **Finalization** (5.1.5) into a packet of the exact size.

### Decisions

They are fixed, or follow from the bit rate or the allocation alone. Nothing here analyses the signal.

| Decision | Value | Source |
|---|---|---|
| Silence flag | Set when every sample the frame covers is 0 | 4.3, Table 56 |
| Pitch pre-filter | Off | 4.3.7.1: one bit switches it off |
| Transient, time-frequency changes | None: one long transform | 4.3.1 |
| Coarse energy | Predicted from the last frame, except in the first | 5.3.3: the choice matters at low rates and under loss |
| Spreading | 2 | Table 56: its most probable value, and the one assumed when it is not coded |
| Band boosts | None | 4.3.3: unused, they cost about half a bit a frame |
| Allocation trim | 5 | 5.3.4.2: the "safe default" |
| Band skipping | 1/2 bit a sample, 7/16 for a band coded in the last frame, 9/16 for one that was not | 5.3.4.3 |
| Dual stereo | Off | 5.3.5: coupling "is always safe to use" |
| Intensity stereo | From the bit rate, less 80 bits a frame | Table 66 |

### Packets and delay

A packet holds the bit rate times 20 ms, rounded to the nearest byte, its first byte included. The pinned FFmpeg's `-c:a libopus -vbr off` gives the same sizes at nine rates from 64,000 to 255,999 bits a second, and rounds a half up. libopus 1.4 rounds down instead, so against such a build only whole bytes a packet agree.

The transform needs 120 samples of look-ahead. The encoder delays its input by 192 more, so that its pre-skip is the 312 samples of libopus's `audio` application (`docs/design/transcode.md`, "Opus audio"). A file then keeps the packet count, timestamps and trimming that libopus gives it.

## Selection

`coreav --native-opus-encoder ffmpeg -i in.mka -c:a libopus -vbr off out.opus` prefers the native encoder. The flag stands before the subcommand for the reasons `docs/design/cli-native-h264.md` gives for its own, and cannot be combined with that one: the two would need a common retry. The `native-opus-encoder` Cargo feature enables it, and is absent from the default, `release-default` and `release-full` builds. It includes `libopus`, which takes what the native encoder does not.

The command line is parsed and planned as before. When its settings are known, the native encoder takes the encode if all of these hold, and libopus runs as before otherwise:

- `-vbr off`, a 48 kHz encoder rate, and mono or stereo;
- 64,000 bits a second or more, given or by default, in packets of at most 1,276 bytes;
- the `audio` application, 20 ms packets, and a compression level of 10, each given or by default;
- no `-cutoff` bandwidth, `-fec` or `-packet_loss`;
- not in strict-safe mode, which keeps its existing encoder and policy.

The native encoder runs in the calling process. It is safe Rust, and what it reads is decoded samples, never a file or a packet. It checks the encode's deadline before each packet and before it succeeds. Its packets pass the reader that checks the libopus process's output, and the same count, spool and container code. The summary and the Ogg `encoder` tag name `coreav-opus` instead of libopus.

## Verification

- **Final range.** For mono and stereo at rates from 64 kbit/s to the largest packet, on tones, noise, clicks, silence and samples beyond full scale, the encoder's final range equals CoreAV's decoder's and libopus's on every packet. RFC 6716 5.1 calls this comparison "a powerful tool". libopus answers through its public `OPUS_GET_FINAL_RANGE` request, which `scripts/opus_final_range.py` calls in the system's library.
- **Any decision.** The same check runs with random legal decisions in place of the fixed ones, which covers paths of the shared code that the fixed ones leave out.
- **Any input.** Random samples, NaN and infinities included, never panic or give an invalid packet.
- **Parts.** Every Laplace value, pulse vectors and angles are coded and decoded back. The MDCT is compared with its definition.
- **Decoder.** The pinned hashes and the instruction count above.
- **Selection.** Without the flag, a build with the feature writes the bytes it wrote before. With it, every excluded option gives libopus's bytes.

PEAQ scores against the encoders of `docs/design/opus-quality.md` are reported beside the change. They judge nothing here.
