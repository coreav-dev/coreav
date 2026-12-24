//! The CELT encoder of 20 ms frames (RFC 6716 5.3): the analysis and the
//! decisions before the bitstream, which the decoder's own traversal
//! ([`frame::code`]) writes. `docs/design/opus-encoder.md` names the source
//! of each decision.

use super::alloc::Choices;
use super::analysis::{self, Spectrum};
use super::bands::Folding;
use super::energy::{FLOOR, code_coarse};
use super::frame::{self, Decisions, Signal};
use super::mdct;
use super::prefilter::{self, WINDOW};
use super::{
    BANDS, Bands, Frame, HISTORY, MAX_FRAME, PREEMPHASIS, PostFilter, SHORT, at, edge, set,
};
use crate::coder::Coder as _;
use crate::math::{exp2, log2};
use crate::range_encoder::RangeEncoder;
use crate::tables::celt as t;

/// The samples a channel of a frame.
pub(crate) const FRAME: usize = MAX_FRAME;

/// log2 of the frame's size in 2.5 ms units.
const LM: usize = 3;

/// The samples by which a decoded stream is behind the input: the
/// transform's overlap of 120, and 192 more to the delay of libopus's `audio`
/// application.
pub(crate) const DELAY: usize = 312;

/// The largest sample magnitude, relative to full scale, that is coded as it
/// is: every band's amplitude then stays below the decoder's limit of 2^32.
const LARGEST: f32 = 256.0;

/// Half a step of 16-bit samples. A frame that stays below it is silent: the
/// least energies of the bitstream would play noise above it.
const QUIET: f32 = 0.5 / 32768.0;

/// The state of a CELT encoder between frames.
#[derive(Clone, Debug)]
pub(crate) struct Encoder {
    /// Per channel, the pre-emphasized samples before the next frame's window
    /// and those that it starts with, then room for the frame's own.
    signal: Box<[[f32; HISTORY + DELAY + FRAME]; 2]>,
    /// Per channel, the window's samples after the pre-filter, and the filter
    /// of the last frame.
    filtered: Box<[[f32; WINDOW]; 2]>,
    filter: PostFilter,
    /// The pre-emphasis filter's state: each channel's last sample.
    last: [f32; 2],
    /// The energies as the decoder holds them.
    energy: [[f32; BANDS]; 2],
    /// The bands that had shape bits in the last frame.
    coded_before: usize,
    /// Whether no frame is coded yet, and whether the last frame's samples
    /// were all below [`QUIET`].
    first: bool,
    quiet: bool,
    scratch: Box<Scratch>,
}

/// What a frame's samples say before its size is known.
struct Analysis {
    long: Spectrum,
    short: Spectrum,
    decisions: Decisions,
    /// [`analysis::demand`], or `None` for silence.
    demand: Option<f32>,
}

/// Working buffers; each frame writes what it reads.
#[derive(Clone, Debug, Default)]
struct Scratch {
    mdct: mdct::Scratch,
    folding: Folding,
}

impl Default for Encoder {
    fn default() -> Self {
        Self {
            signal: Box::new([[0.0; HISTORY + DELAY + FRAME]; 2]),
            filtered: Box::new([[0.0; WINDOW]; 2]),
            filter: PostFilter::default(),
            last: [0.0; 2],
            energy: [[0.0; BANDS]; 2],
            coded_before: 0,
            first: true,
            quiet: true,
            scratch: Box::default(),
        }
    }
}

impl Encoder {
    /// Codes a frame of interleaved samples, [`FRAME`] for each of
    /// `channels` (1 or 2), at a rate of `nominal` bytes a frame. `size` gives
    /// the frame's own from its demand, or from `None` for silence.
    pub(crate) fn encode(
        &mut self,
        channels: usize,
        pcm: &[f32],
        nominal: usize,
        size: impl FnOnce(Option<f32>) -> usize,
    ) -> RangeEncoder {
        let analysis = self.analyse(channels, pcm, nominal);
        let mut coder = RangeEncoder::new(size(analysis.demand));
        self.code(&mut coder, channels, analysis);
        coder
    }

    /// Takes the samples in, and decides all but the energies' prediction.
    fn analyse(&mut self, channels: usize, pcm: &[f32], nominal: usize) -> Analysis {
        let stereo = channels == 2;
        let quiet = !pcm.iter().any(|v| v.abs() >= QUIET);
        let silence = quiet && self.quiet;
        self.quiet = quiet;
        for c in 0..channels.min(2) {
            let samples = pcm.iter().skip(c).step_by(channels);
            self.push(c, samples.copied());
        }
        let filter = self.filter_window(channels, silence);
        let mut long = Spectrum::default();
        let mut short = Spectrum::default();
        for (c, window) in self.filtered.iter().enumerate().take(channels) {
            for (spectrum, size) in [(&mut long, FRAME), (&mut short, SHORT)] {
                let Spectrum { rows, signal } = spectrum;
                if let (Some(row), Some(energy), Some(amplitude)) = (
                    rows.get_mut(c),
                    signal.energy.get_mut(c),
                    signal.amplitude.get_mut(c),
                ) {
                    transform(window, size, row, &mut self.scratch.mdct);
                    normalize(row, energy, amplitude);
                }
            }
        }

        let resolution = analysis::resolution(&long, &short, channels);
        let chosen = if resolution.transient { &short } else { &long };
        let decisions = Decisions {
            silence,
            filter,
            transient: resolution.transient,
            intra: self.first,
            tf_change: resolution.tf_change,
            tf_select: resolution.tf_select,
            spread: analysis::spreading(chosen, channels),
            boosts: analysis::boosts(chosen, channels),
            trim: analysis::trim(chosen, channels),
            allocation: Choices {
                coded_before: self.coded_before,
                intensity: if stereo {
                    intensity_band(8 * nominal as u32)
                } else {
                    0
                },
                dual_stereo: stereo && analysis::dual_stereo(chosen),
            },
            anti_collapse: resolution.transient,
        };
        Analysis {
            decisions,
            demand: (!silence).then(|| analysis::demand(chosen, channels) + self.echo(channels)),
            long,
            short,
        }
    }

    /// Writes a frame as it was decided.
    fn code(&mut self, coder: &mut RangeEncoder, channels: usize, analysis: Analysis) {
        let Analysis {
            mut decisions,
            mut long,
            mut short,
            ..
        } = analysis;
        let Spectrum {
            rows: [x0, x1],
            signal,
        } = if decisions.transient {
            &mut short
        } else {
            &mut long
        };
        decisions.intra |= self.intra(coder, channels, signal);
        let mut rows: [&mut [f32]; 2] = [x0, x1];
        let coded = frame::code(
            coder,
            Frame {
                lm: LM,
                stereo: channels == 2,
                bands: Bands {
                    start: 0,
                    end: BANDS,
                },
            },
            &decisions,
            signal,
            &mut self.energy,
            rows.get_mut(..channels).unwrap_or(&mut []),
            &mut 0,
            &mut self.scratch.folding,
        );
        self.coded_before = coded.allocation.coded;
        self.first = false;
    }

    /// Codes a frame with `change` applied to the decisions.
    #[cfg(test)]
    fn encode_as(
        &mut self,
        coder: &mut RangeEncoder,
        channels: usize,
        pcm: &[f32],
        change: impl FnOnce(&mut Decisions),
    ) {
        let mut analysis = self.analyse(channels, pcm, coder.storage_bits() as usize / 8);
        change(&mut analysis.decisions);
        self.code(coder, channels, analysis);
    }

    /// Chooses the frame's pre-filter, none for silence, and filters its
    /// window.
    fn filter_window(&mut self, channels: usize, silence: bool) -> PostFilter {
        let [left, right] = &*self.signal;
        let (Some(left), Some(right)) = (left.first_chunk(), right.first_chunk()) else {
            return self.filter;
        };
        let signals = [left, right];
        let signals = signals.get(..channels).unwrap_or(&signals);
        let filter = if silence {
            PostFilter::default()
        } else {
            prefilter::choose(signals, self.filter)
        };
        for (signal, out) in signals.iter().zip(self.filtered.iter_mut()) {
            out.copy_within(FRAME.., 0);
            prefilter::apply(signal, self.filter, filter, out);
        }
        self.filter = filter;
        filter
    }

    /// The bits a coefficient that the pre-filter saves in the frame: half the
    /// binary logarithm of the energy's ratio.
    fn echo(&self, channels: usize) -> f32 {
        let (mut before, mut after) = (0.0, 0.0);
        for (signal, filtered) in self.signal.iter().zip(self.filtered.iter()).take(channels) {
            let window = signal.iter().skip(HISTORY).take(WINDOW);
            before += window.map(|v| v * v).sum::<f32>();
            after += filtered.iter().map(|v| v * v).sum::<f32>();
        }
        if self.filter.gain > 0.0 && after > 0.0 {
            0.5 * log2((before / after).max(1.0))
        } else {
            0.0
        }
    }

    /// Takes channel `c`'s next samples through the pre-emphasis (the inverse
    /// of 4.3.7.2), after those that the frame starts with.
    fn push(&mut self, c: usize, samples: impl Iterator<Item = f32>) {
        let (Some(signal), Some(last)) = (self.signal.get_mut(c), self.last.get_mut(c)) else {
            return;
        };
        signal.copy_within(FRAME.., 0);
        let new = signal.get_mut(HISTORY + DELAY..).unwrap_or(&mut []);
        for (out, sample) in new.iter_mut().zip(samples) {
            let sample = if sample.is_finite() {
                32768.0 * sample.clamp(-LARGEST, LARGEST)
            } else {
                0.0
            };
            *out = sample - PREEMPHASIS * *last;
            *last = sample;
        }
    }

    /// Whether the coarse energies take fewer bits without the prediction from
    /// the last frame (5.3.3).
    fn intra(&self, coder: &RangeEncoder, channels: usize, signal: &Signal) -> bool {
        let bands = Bands {
            start: 0,
            end: BANDS,
        };
        let [predicted, alone] = [false, true].map(|intra| {
            let mut coder = coder.clone();
            let mut energy = self.energy;
            let coded = energy.get_mut(..channels).unwrap_or(&mut []);
            code_coarse(&mut coder, bands, LM, intra, &signal.energy, coded);
            coder.tell_frac()
        });
        alone < predicted
    }
}

/// The first band of intensity stereo for a frame of `bits` (Table 66, by
/// the bit rate that 80 bits less a frame give; its row "84-84" read as 68 to
/// 84 kbit/s); [`BANDS`] for none.
fn intensity_band(bits: u32) -> usize {
    // Kilobits a second of 20 ms frames, in bits a frame.
    let below = |rate: u32| bits.saturating_sub(80) < 20 * rate;
    [(35, 8), (50, 12), (68, 16), (84, 18), (102, 19), (130, 20)]
        .into_iter()
        .find_map(|(rate, band)| below(rate).then_some(band))
        .unwrap_or(BANDS)
}

/// The coefficients of a frame's `window` by transforms of `size` samples,
/// interleaved, as the decoder reads them (4.3.7).
fn transform(window: &[f32], size: usize, row: &mut [f32; FRAME], scratch: &mut mdct::Scratch) {
    let blocks = FRAME / size;
    let mut block = [0f32; FRAME];
    for b in 0..blocks {
        let (Some(window), Some(block)) = (window.get(b * size..), block.get_mut(..size)) else {
            return;
        };
        mdct::forward(window, block, scratch);
        for (out, &v) in row.iter_mut().skip(b).step_by(blocks).zip(block.iter()) {
            *out = v;
        }
    }
}

/// Measures each band of the coefficients `x` and brings it to unit norm
/// (5.3.2). A band below the least energy is left as it is.
fn normalize(x: &mut [f32], energy: &mut [f32; BANDS], amplitude: &mut [f32; BANDS]) {
    for band in 0..BANDS {
        let bins = x
            .get_mut(edge(band) << LM..edge(band + 1) << LM)
            .unwrap_or(&mut []);
        let mean = f32::from(at(&t::ENERGY_MEANS, band)) / 16.0;
        let least = exp2(FLOOR + mean);
        let norm = bins.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > least {
            set(energy, band, log2(norm) - mean);
            for v in bins {
                *v /= norm;
            }
        }
        set(amplitude, band, norm.max(least));
    }
}

#[cfg(test)]
mod tests {
    use super::super::Celt;
    use super::*;
    use crate::range::RangeDecoder;

    /// A small deterministic generator (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32 % n
        }

        fn sample(&mut self) -> f32 {
            self.below(65536) as f32 / 32768.0 - 1.0
        }
    }

    /// Frame `i` of a stream that changes its kind every few frames.
    fn frame(rng: &mut Rng, i: usize, channels: usize) -> Vec<f32> {
        let kind = i / 3 % 12;
        (0..FRAME * channels)
            .map(|j| {
                let (n, c) = ((i * FRAME + j / channels) as f32, j % channels);
                let tone = |step: f32| (n * step + c as f32).sin();
                match kind {
                    0 => 0.5 * tone(0.05),
                    1 => 0.3 * tone(0.02) + 0.2 * tone(0.31) + 0.1 * tone(1.7),
                    2 => 0.3 * rng.sample(),
                    3 => 0.0,
                    4 => f32::from(u8::from(j == 700)),
                    5 => 1e-5 * rng.sample(),
                    6 => 40.0 * rng.sample(),
                    // One channel only, then opposite ones.
                    7 => [0.0, 0.7 * tone(0.11)][(c + 1) % 2],
                    8 => [0.4, -0.4][c] * (n * 0.07).sin(),
                    9 => 0.4 * tone(2.9),
                    10 => 1e30 * rng.sample(),
                    _ => [f32::NAN, f32::INFINITY, -1.0, 1e-42][rng.below(4) as usize],
                }
            })
            .collect()
    }

    fn any_decisions(rng: &mut Rng, d: &mut Decisions) {
        *d = Decisions {
            silence: rng.below(20) == 0,
            filter: PostFilter {
                period: 15 + rng.below(1008) as usize,
                gain: 0.093_75 * rng.below(9) as f32,
                tapset: rng.below(3) as usize,
            },
            transient: rng.below(2) == 0,
            intra: rng.below(2) == 0,
            tf_change: core::array::from_fn(|_| rng.below(3) == 0),
            tf_select: rng.below(2) == 0,
            spread: rng.below(4) as usize,
            boosts: core::array::from_fn(|_| {
                if rng.below(4) == 0 {
                    rng.below(6) as u8
                } else {
                    0
                }
            }),
            trim: rng.below(11) as usize,
            allocation: Choices {
                coded_before: rng.below(22) as usize,
                intensity: rng.below(22) as usize,
                dual_stereo: rng.below(2) == 0,
            },
            anti_collapse: rng.below(2) == 0,
        };
    }

    /// Every frame fits its size, and leaves the decoder in the encoder's
    /// range state with the encoder's energies. The packets go to the directory
    /// `COREAV_OPUS_STREAMS` names, for `scripts/opus_final_range.py`.
    fn agree(any: bool) {
        let streams = std::env::var_os("COREAV_OPUS_STREAMS").map(std::path::PathBuf::from);
        for channels in [1, 2] {
            for size in [79, 159, 200, 239, 319, 640, 1275] {
                let mut rng = Rng(size as u64);
                let mut encoder = Encoder::default();
                let mut decoder = Celt::default();
                let mut out = [[0f32; MAX_FRAME]; 2];
                let mut records = Vec::new();
                for i in 0..120 {
                    let pcm = frame(&mut rng, i, channels);
                    let mut coder = RangeEncoder::new(size);
                    encoder.encode_as(&mut coder, channels, &pcm, |decisions| {
                        if any {
                            any_decisions(&mut rng, decisions);
                        }
                    });
                    let range = coder.range();
                    let mut bytes = Vec::new();
                    let name = format!("{channels} channels, {size} bytes, frame {i}");
                    assert_eq!(coder.finish(&mut bytes), Ok(()), "{name}");
                    assert_eq!(bytes.len(), size);
                    records.extend((size as u32 + 1).to_be_bytes());
                    records.extend(range.to_be_bytes());
                    records.push(31 << 3 | (channels as u8 - 1) << 2);
                    records.extend(&bytes);
                    let mut rd = RangeDecoder::new(&bytes);
                    let bands = Bands {
                        start: 0,
                        end: BANDS,
                    };
                    let stereo = channels == 2;
                    let header = Frame {
                        lm: LM,
                        stereo,
                        bands,
                    };
                    decoder.decode(&mut rd, header, channels, &mut out);
                    assert!(!rd.corrupt(), "{name}");
                    assert_eq!(rd.range(), range, "{name}");
                    assert_eq!(decoder.energy, encoder.energy, "{name}");
                }
                if let Some(streams) = &streams {
                    let decisions = if any { "any" } else { "fixed" };
                    let name = format!("{decisions}-{channels}-{size}.opus-packets");
                    std::fs::write(streams.join(name), records).unwrap();
                }
            }
        }
    }

    #[test]
    fn the_decoder_ends_every_frame_as_the_encoder() {
        agree(false);
    }

    #[test]
    fn the_decoder_follows_any_decision() {
        agree(true);
    }

    /// The decoded signal is the input, `DELAY` samples later.
    #[test]
    fn a_tone_comes_back_in_place() {
        for (channels, size, least) in [(1, 159, 20.0), (2, 239, 15.0), (2, 1275, 45.0)] {
            let mut encoder = Encoder::default();
            let mut decoder = Celt::default();
            let input = |i: usize, c: usize| {
                let gain = [0.5, 0.2][c];
                gain * (i as f32 * 0.0701).sin() + 0.1 * (i as f32 * 0.313 + c as f32).sin()
            };
            let (mut signal, mut noise) = (0f64, 0f64);
            for f in 0..25 {
                let pcm: Vec<f32> = (0..FRAME * channels)
                    .map(|j| input(f * FRAME + j / channels, j % channels))
                    .collect();
                let coder = encoder.encode(channels, &pcm, size, |demand| {
                    assert!(demand.is_some_and(|bits| bits > 0.0));
                    size
                });
                let mut bytes = Vec::new();
                coder.finish(&mut bytes).unwrap();
                let mut out = [[0f32; MAX_FRAME]; 2];
                let header = Frame {
                    lm: LM,
                    stereo: channels == 2,
                    bands: Bands {
                        start: 0,
                        end: BANDS,
                    },
                };
                decoder.decode(&mut RangeDecoder::new(&bytes), header, channels, &mut out);
                for (c, row) in out.iter().enumerate().take(channels) {
                    for (j, &got) in row.iter().enumerate() {
                        let Some(i) = (f * FRAME + j).checked_sub(DELAY + FRAME) else {
                            continue;
                        };
                        let want = input(i + FRAME, c);
                        signal += f64::from(want).powi(2);
                        noise += f64::from(got - want).powi(2);
                    }
                }
            }
            let snr = 10.0 * (signal / noise).log10();
            println!("{channels} channels, {size} bytes: {snr:.1} dB");
            assert!(
                snr > least,
                "{channels} channels, {size} bytes: {snr:.1} dB"
            );
        }
    }

    /// What a decoder makes of `input` (a sample's index and channel to its
    /// value) over `frames` frames, and what it should be, the first two
    /// frames left out.
    fn decoded(
        channels: usize,
        size: usize,
        frames: usize,
        input: impl Fn(usize, usize) -> f32,
        change: impl Fn(&mut Decisions),
    ) -> Vec<(f32, f32)> {
        let mut encoder = Encoder::default();
        let mut decoder = Celt::default();
        let mut pairs = Vec::new();
        for f in 0..frames {
            let pcm: Vec<f32> = (0..FRAME * channels)
                .map(|j| input(f * FRAME + j / channels, j % channels))
                .collect();
            let mut coder = RangeEncoder::new(size);
            encoder.encode_as(&mut coder, channels, &pcm, &change);
            let mut bytes = Vec::new();
            coder.finish(&mut bytes).unwrap();
            let mut out = [[0f32; MAX_FRAME]; 2];
            let header = Frame {
                lm: LM,
                stereo: channels == 2,
                bands: Bands {
                    start: 0,
                    end: BANDS,
                },
            };
            decoder.decode(&mut RangeDecoder::new(&bytes), header, channels, &mut out);
            if f > 1 {
                for j in 0..FRAME {
                    for (c, row) in out.iter().enumerate().take(channels) {
                        pairs.push((row[j], input(f * FRAME + j - DELAY, c)));
                    }
                }
            }
        }
        pairs
    }

    fn snr(pairs: &[(f32, f32)]) -> f64 {
        let square = |v: f32| f64::from(v) * f64::from(v);
        let signal: f64 = pairs.iter().map(|&(_, want)| square(want)).sum();
        let noise: f64 = pairs.iter().map(|&(got, want)| square(got - want)).sum();
        10.0 * (signal / noise).log10()
    }

    /// The analysis undoes what the decoder does at every resolution: the
    /// final range would agree without that.
    #[test]
    fn every_resolution_gives_the_signal_back() {
        let input = |i: usize, c: usize| {
            let gain = [0.5, 0.2][c];
            gain * (i as f32 * 0.0701).sin() + 0.1 * (i as f32 * 0.313 + c as f32).sin()
        };
        for channels in [1, 2] {
            for i in 0..8 {
                let (transient, changed, select) = (i & 1 != 0, i & 2 != 0, i & 4 != 0);
                let pairs = decoded(channels, 1275, 12, input, |d| {
                    d.transient = transient;
                    d.anti_collapse = transient;
                    d.tf_change = [changed; BANDS];
                    d.tf_select = select;
                });
                let snr = snr(&pairs);
                println!("{channels} channels, {transient} {changed} {select}: {snr:.1} dB");
                assert!(
                    snr > 30.0,
                    "{channels} {transient} {changed} {select}: {snr:.1} dB"
                );
            }
        }
    }

    /// How many of the frames after the first two take short transforms.
    fn transients(input: impl Fn(usize) -> f32) -> usize {
        let mut encoder = Encoder::default();
        let mut found = 0;
        for f in 0..22 {
            let pcm: Vec<f32> = (0..FRAME).map(|i| input(f * FRAME + i)).collect();
            encoder.encode_as(&mut RangeEncoder::new(160), 1, &pcm, |d| {
                found += usize::from(d.transient && f > 1);
            });
        }
        found
    }

    /// The decisions for the fifth frame of a stereo `input`.
    fn decided(input: impl Fn(usize, usize) -> f32) -> Decisions {
        let mut encoder = Encoder::default();
        let mut last = Decisions::default();
        for f in 0..5 {
            let pcm: Vec<f32> = (0..2 * FRAME)
                .map(|j| input(f * FRAME + j / 2, j % 2))
                .collect();
            encoder.encode_as(&mut RangeEncoder::new(320), 2, &pcm, |d| last = *d);
        }
        last
    }

    #[test]
    fn spreading_trim_and_boosts_follow_the_signal() {
        let mut rng = Rng(9);
        let noise: Vec<[f32; 2]> = (0..5 * FRAME)
            .map(|_| core::array::from_fn(|_| 0.0002 * (rng.below(2001) as f32 - 1000.0)))
            .collect();
        let tones = |i: usize| {
            let tone = |hertz: f32| (i as f32 * hertz * 0.000_130_9).sin();
            0.1 * [300.0, 1100.0, 2900.0, 5100.0, 9000.0]
                .map(tone)
                .iter()
                .sum::<f32>()
        };
        let white = decided(|i, c| noise[i][c]);
        assert_eq!(white.spread, 3);
        assert_eq!(decided(|i, _| tones(i)).spread, 1);

        // A sum of 32 samples falls with frequency, and a difference rises.
        let low = |i: usize, c: usize| {
            let from = i.saturating_sub(31);
            noise[from..=i].iter().map(|v| v[c]).sum::<f32>() / 8.0
        };
        let high = |i: usize, c: usize| noise[i][c] - noise[i.saturating_sub(1)][c];
        assert!(decided(low).trim > decided(high).trim);
        assert!(decided(|i, _| noise[i][0]).trim < white.trim);

        assert_eq!(white.boosts, [0; BANDS]);
        let hum = decided(|i, c| 0.1 * noise[i][c] + 0.5 * tones(i));
        assert!(hum.boosts.iter().any(|&b| b > 0));
    }

    #[test]
    fn short_transforms_are_for_attacks() {
        let chord = |i: usize| {
            let tone = |step: f32| (i as f32 * step).sin();
            0.2 * (tone(0.0288) + tone(0.0363) + tone(0.0432))
        };
        let sixteen_bits = |v: f32| (v * 32768.0).round() / 32768.0;
        assert_eq!(transients(chord), 0);
        assert_eq!(transients(|i| sixteen_bits(chord(i))), 0);
        // A click that only one of two frames holds.
        assert_eq!(transients(|i| if i % 1920 == 300 { 0.8 } else { 0.0 }), 10);
    }

    #[test]
    fn intensity_follows_the_table() {
        let band = |kbps: u32| intensity_band(20 * kbps + 80);
        let table = [
            (34, 8),
            (35, 12),
            (50, 16),
            (68, 18),
            (84, 19),
            (102, 20),
            (130, BANDS),
        ];
        for (rate, want) in table {
            assert_eq!(band(rate), want, "{rate} kbit/s");
        }
    }
}
