//! The decoded sound of what the encoder writes. A mute, a wrong phase or a
//! clipped sample leaves the final range equal, so that check misses them.
#![cfg(feature = "encoder")]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use coreav_opus::{Decoder, Encoder, Rate};

fn encode(frames: &[Vec<f32>]) -> Vec<u8> {
    let mut encoder = Encoder::new(1, 240, Rate::Constant).unwrap();
    let mut out = Vec::new();
    for frame in frames {
        encoder.encode(frame, &mut out).unwrap();
    }
    out
}

fn tone(gain: f32) -> Vec<Vec<f32>> {
    (0..20)
        .map(|f| {
            (0..960)
                .map(|i| gain * ((f * 960 + i) as f32 * 0.0701).sin())
                .collect()
        })
        .collect()
}

#[test]
fn a_sample_that_is_not_finite_is_coded_as_zero() {
    let zero = |bad: f32| {
        let mut frames = tone(0.5);
        frames[7][300] = bad;
        encode(&frames)
    };
    let want = zero(0.0);
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(zero(bad) == want, "{bad}");
    }
}

#[test]
fn samples_are_kept_to_256_times_full_scale() {
    assert!(encode(&vec![vec![1e30; 960]; 3]) == encode(&vec![vec![256.0; 960]; 3]));
}

/// A lossy source decodes to more than full scale, which is no reason to clip it.
#[test]
fn samples_above_full_scale_keep_their_level() {
    let packets = encode(&tone(1.5));
    let mut decoder = Decoder::new(1).unwrap();
    let mut pcm = Vec::new();
    for packet in packets.chunks_exact(240) {
        decoder.decode(packet, &mut pcm).unwrap();
    }
    let level = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
    let level = level(&pcm[9600..]);
    assert!((level - 1.5 / 2f32.sqrt()).abs() < 0.05, "{level}");
}

#[test]
fn digital_silence_stays_silent() {
    let packets = encode(&vec![vec![0.0; 960]; 4]);
    let mut decoder = Decoder::new(1).unwrap();
    let mut pcm = Vec::new();
    for packet in packets.chunks_exact(240) {
        decoder.decode(packet, &mut pcm).unwrap();
    }
    assert!(pcm.iter().all(|v| v.abs() < 1e-6));
}

fn stereo(right: f32) -> Vec<f32> {
    let mut encoder = Encoder::new(2, 160, Rate::Constant).unwrap();
    let mut decoder = Decoder::new(2).unwrap();
    let mut pcm = Vec::new();
    for f in 0..40 {
        let frame: Vec<f32> = (0..960)
            .flat_map(|i| {
                // 7 kHz: in band 14, coded with intensity stereo from band 12 on.
                let v = 0.5 * ((f * 960 + i) as f32 * 0.916_297_9).sin();
                [v, right * v]
            })
            .collect();
        let mut packet = Vec::new();
        encoder.encode(&frame, &mut packet).unwrap();
        decoder.decode(&packet, &mut pcm).unwrap();
    }
    pcm.split_off(9600)
}

/// Intensity stereo keeps the channels' phase, at the least rate.
#[test]
fn channels_in_and_out_of_phase_stay_so() {
    for right in [1.0, -1.0] {
        let pcm = stereo(right);
        let (mut both, mut square) = (0f32, 0f32);
        for pair in pcm.chunks_exact(2) {
            both += pair[0] * pair[1];
            square += (pair[0] * pair[0] + pair[1] * pair[1]) / 2.0;
        }
        let correlation = both / square;
        assert!(correlation * right > 0.9, "{right}: {correlation}");
    }
}

#[test]
fn a_frame_that_starts_with_zeros_is_not_silent() {
    let mut frames = vec![vec![0.0; 960]; 4];
    frames[1][900..].fill(0.5);
    let packets = encode(&frames);
    let mut decoder = Decoder::new(1).unwrap();
    let mut pcm = Vec::new();
    for packet in packets.chunks_exact(240) {
        decoder.decode(packet, &mut pcm).unwrap();
    }
    let energy: f32 = pcm.iter().map(|v| v * v).sum();
    assert!((energy / (60.0 * 0.25) - 1.0).abs() < 0.5, "{energy}");
}
